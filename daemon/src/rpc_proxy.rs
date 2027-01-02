//! The Solana JSON-RPC in front of the validator. It passes each request on
//! as it came, and it answers the token account scans that Agave 5 dropped.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use tokio::net::TcpListener;

use crate::{
    token_index::{IndexError, Indexer, Shared},
    token_rpc::{self, Lookup},
    upstream::{Forwarded, RpcErrorObject, Upstream},
};

/// The body limit of the Agave RPC.
const MAX_REQUEST_BODY: usize = 50 * 1024;

#[derive(Clone)]
pub struct Proxy {
    pub upstream: Upstream,
    pub shared: Arc<Shared>,
}

/// A call that the proxy answers, and not the validator.
struct LocalCall {
    lookup: Lookup,
    id: Option<Value>,
    params: Value,
}

fn local_call(request: &Value) -> Option<LocalCall> {
    let object = request.as_object()?;
    if object.get("jsonrpc")? != "2.0" {
        return None;
    }
    let lookup = Lookup::from_method(object.get("method")?.as_str()?)?;
    let id = match object.get("id") {
        None => None,
        Some(id @ (Value::Null | Value::Number(_) | Value::String(_))) => Some(id.clone()),
        Some(_) => return None,
    };
    Some(LocalCall {
        lookup,
        id,
        params: object.get("params").cloned().unwrap_or(Value::Null),
    })
}

/// True when the validator sends no answer for the request.
fn is_notification(request: &Value) -> bool {
    request
        .as_object()
        .is_some_and(|object| object.contains_key("method") && !object.contains_key("id"))
}

/// The CORS check of the Agave RPC: it takes any origin but `null`.
fn origin_passes(headers: &HeaderMap) -> bool {
    headers
        .get(header::ORIGIN)
        .is_none_or(|origin| origin.as_bytes() != b"null")
}

fn json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

/// The headers that the Agave RPC puts on a JSON-RPC answer.
fn local_headers(request: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(origin) = request.get(header::ORIGIN) {
        headers.insert(header::VARY, HeaderValue::from_static("origin"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("OPTIONS, POST"),
        );
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("86400"),
        );
        if let Some(asked) = request.get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, asked.clone());
        }
    }
    headers
}

fn reply(id: Value, result: Result<Value, RpcErrorObject>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "result": result, "id": id}),
        Err(error) => json!({"jsonrpc": "2.0", "error": error, "id": id}),
    }
}

fn respond(status: StatusCode, headers: HeaderMap, body: impl Into<Body>) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn passed_on(forwarded: Forwarded) -> Response {
    respond(forwarded.status, forwarded.headers, forwarded.body)
}

fn bad_gateway(error: impl std::fmt::Display) -> Response {
    (StatusCode::BAD_GATEWAY, error.to_string()).into_response()
}

impl Proxy {
    async fn answer(&self, call: LocalCall) -> Option<Value> {
        let id = call.id?;
        let result =
            token_rpc::token_accounts(&self.upstream, &self.shared, call.lookup, call.params).await;
        Some(reply(id, result))
    }

    async fn handle(&self, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let path_and_query = parts
            .uri
            .path_and_query()
            .map_or("/", |path| path.as_str())
            .to_owned();
        let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BODY).await else {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            return respond(
                StatusCode::PAYLOAD_TOO_LARGE,
                headers,
                "request body size exceeds allowed maximum",
            );
        };
        let plain = parts.method == Method::POST
            && json_content_type(&parts.headers)
            && origin_passes(&parts.headers);
        if let Some(request) = plain
            .then(|| serde_json::from_slice::<Value>(&body).ok())
            .flatten()
        {
            if let Some(call) = local_call(&request) {
                tracing::debug!(method = ?call.lookup, "local call");
                let body = match self.answer(call).await {
                    Some(answer) => answer.to_string(),
                    None => String::new(),
                };
                return respond(StatusCode::OK, local_headers(&parts.headers), body);
            }
            if let Value::Array(batch) = request {
                if batch.iter().any(|item| local_call(item).is_some()) {
                    return self.batch(parts.headers, &path_and_query, batch).await;
                }
            }
        }
        match self
            .upstream
            .forward(parts.method, &path_and_query, &parts.headers, body)
            .await
        {
            Ok(forwarded) => passed_on(forwarded),
            Err(error) => bad_gateway(error),
        }
    }

    /// A batch with local calls: the validator answers the rest as one batch,
    /// and the answers keep the order of the requests.
    async fn batch(&self, headers: HeaderMap, path_and_query: &str, batch: Vec<Value>) -> Response {
        let forward: Vec<&Value> = batch
            .iter()
            .filter(|item| local_call(item).is_none())
            .collect();
        let (headers, mut passed) = if forward.is_empty() {
            (local_headers(&headers), Vec::new().into_iter())
        } else {
            let body = Bytes::from(Value::from_iter(forward.iter().copied().cloned()).to_string());
            let forwarded = match self
                .upstream
                .forward(Method::POST, path_and_query, &headers, body)
                .await
            {
                Ok(forwarded) => forwarded,
                Err(error) => return bad_gateway(error),
            };
            let want = forward.iter().filter(|item| !is_notification(item)).count();
            let answers = if forwarded.body.is_empty() {
                Some(Vec::new())
            } else {
                serde_json::from_slice::<Vec<Value>>(&forwarded.body).ok()
            };
            match answers {
                Some(answers) if forwarded.status == StatusCode::OK && answers.len() == want => {
                    (forwarded.headers, answers.into_iter())
                }
                _ => return passed_on(forwarded),
            }
        };
        let local = futures::future::join_all(
            batch
                .iter()
                .filter_map(local_call)
                .map(|call| self.answer(call)),
        )
        .await;
        let mut local = local.into_iter();
        let mut answers = Vec::new();
        for item in &batch {
            let answer = if local_call(item).is_some() {
                local.next().flatten()
            } else if is_notification(item) {
                None
            } else {
                passed.next()
            };
            answers.extend(answer);
        }
        tracing::debug!(
            requests = batch.len(),
            answers = answers.len(),
            "batch with local calls"
        );
        let body = if answers.is_empty() {
            String::new()
        } else {
            Value::Array(answers).to_string()
        };
        respond(StatusCode::OK, headers, body)
    }
}

async fn handle(State(proxy): State<Proxy>, request: Request) -> Response {
    proxy.handle(request).await
}

/// Serves the proxy on `listener`, on every path and method.
pub async fn serve(listener: TcpListener, proxy: Proxy) -> std::io::Result<()> {
    let app = Router::new().fallback(handle).with_state(proxy);
    axum::serve(listener, app).await
}

pub struct Settings {
    pub listen: SocketAddr,
    pub solana_rpc_url: String,
    pub index_file: PathBuf,
    pub interval: Duration,
    pub genesis_token_accounts: Vec<Pubkey>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("the RPC proxy cannot make its HTTP client")]
    Client(#[source] reqwest::Error),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error("the RPC proxy cannot listen on {addr}")]
    Listen {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("the RPC proxy stopped")]
    Serve(#[source] std::io::Error),
}

/// Opens the token index, then serves the proxy while the index reads new blocks.
pub async fn run(settings: Settings) -> Result<(), ProxyError> {
    let upstream = Upstream::new(&settings.solana_rpc_url).map_err(ProxyError::Client)?;
    let (indexer, index) = Indexer::open(
        upstream.clone(),
        settings.index_file,
        settings.interval,
        &settings.genesis_token_accounts,
    )
    .await?;
    tracing::info!(
        accounts = index.len(),
        next_slot = index.next_slot(),
        "the token index is open"
    );
    let shared = Arc::new(Shared::new(index));
    let addr = settings.listen;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|source| ProxyError::Listen { addr, source })?;
    tracing::info!(%addr, "the RPC proxy listens");
    let proxy = Proxy {
        upstream,
        shared: shared.clone(),
    };
    tokio::select! {
        result = indexer.run(&shared) => result.map_err(ProxyError::from),
        result = serve(listener, proxy) => result.map_err(ProxyError::Serve),
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::any;

    use super::*;
    use crate::token_index::{Indexer, TOKEN_PROGRAM};

    fn fake_result(request: &Value) -> Option<Value> {
        request.get("id")?;
        let result = match request["method"].as_str()? {
            "getSlot" => json!(5),
            "getGenesisHash" => json!("genesis"),
            "getFirstAvailableBlock" => json!(0),
            "getBlocks" => json!([]),
            "getMultipleAccounts" => json!({
                "context": {"slot": 5, "apiVersion": "5.1.0-alpha.0"},
                "value": request["params"][0].as_array()?.iter().map(|_| Value::Null).collect::<Vec<_>>(),
            }),
            _ => {
                return Some(
                    json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "Method not found"}, "id": request["id"]}),
                )
            }
        };
        Some(json!({"jsonrpc": "2.0", "result": result, "id": request["id"]}))
    }

    async fn fake(method: Method, body: Bytes) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert("x-upstream", HeaderValue::from_static("yes"));
        if method == Method::OPTIONS {
            return respond(StatusCode::OK, headers, "");
        }
        let body = match serde_json::from_slice::<Value>(&body).unwrap() {
            Value::Array(batch) => {
                Value::Array(batch.iter().filter_map(fake_result).collect()).to_string()
            }
            request => fake_result(&request).unwrap().to_string(),
        };
        respond(StatusCode::OK, headers, body)
    }

    async fn start() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().fallback(any(fake))).await });
        let upstream = Upstream::new(&upstream_url).unwrap();
        let path = std::env::temp_dir().join(format!("rpc-proxy-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut indexer, index) =
            Indexer::open(upstream.clone(), path.clone(), Duration::ZERO, &[])
                .await
                .unwrap();
        let shared = Arc::new(Shared::new(index));
        indexer.round(&shared).await.unwrap();
        std::fs::remove_file(path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, Proxy { upstream, shared }));
        url
    }

    fn scan(id: Option<Value>) -> Value {
        let mut call = json!({
            "jsonrpc": "2.0",
            "method": "getTokenAccountsByOwner",
            "params": [Pubkey::new_unique().to_string(), {"programId": TOKEN_PROGRAM.to_string()}],
        });
        if let Some(id) = id {
            call["id"] = id;
        }
        call
    }

    async fn post(url: &str, body: &Value) -> reqwest::Response {
        reqwest::Client::new()
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_batch_keeps_its_order_and_the_validator_answers_the_rest() {
        let url = start().await;
        let batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "getSlot"},
            scan(Some(json!(2))),
            {"jsonrpc": "2.0", "method": "getSlot"},
            scan(None),
            {"jsonrpc": "2.0", "id": "x", "method": "getGenesisHash"},
        ]);
        let response = post(&url, &batch).await;
        assert_eq!(response.headers()["x-upstream"], "yes");
        let answers: Value = response.json().await.unwrap();
        let empty = json!({"context": {"slot": 5, "apiVersion": "5.1.0-alpha.0"}, "value": []});
        assert_eq!(
            answers,
            json!([
                {"jsonrpc": "2.0", "result": 5, "id": 1},
                {"jsonrpc": "2.0", "result": empty, "id": 2},
                {"jsonrpc": "2.0", "result": "genesis", "id": "x"},
            ])
        );

        let response = post(&url, &scan(Some(json!(3)))).await;
        assert!(response.headers().get("x-upstream").is_none());
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json; charset=utf-8"
        );
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer, json!({"jsonrpc": "2.0", "result": empty, "id": 3}));
        let response = post(&url, &json!([scan(None)])).await;
        assert!(response.text().await.unwrap().is_empty());

        let response = reqwest::Client::new()
            .request(Method::OPTIONS, &url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["x-upstream"], "yes");
        let answer: Value = post(
            &url,
            &json!({"jsonrpc": "2.0", "id": 4, "method": "getBalance"}),
        )
        .await
        .json()
        .await
        .unwrap();
        assert_eq!(answer["error"]["code"], -32601);
    }
}
