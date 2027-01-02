//! The JSON-RPC client of the validator behind the RPC proxy.

use axum::{
    body::Bytes,
    http::{header, HeaderMap, HeaderName, Method, StatusCode},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

/// A JSON-RPC error object, as the validator sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcErrorObject {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("the validator RPC did not answer `{method}`")]
    Http {
        method: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("the validator RPC answered `{method}` with HTTP status {status}")]
    Status {
        method: &'static str,
        status: StatusCode,
    },
    #[error("the validator RPC answered `{method}` with error code {}", .error.code)]
    Rpc {
        method: &'static str,
        error: RpcErrorObject,
    },
    #[error("the validator RPC sent an answer to `{method}` that the proxy cannot read")]
    Answer { method: &'static str },
    #[error("the validator RPC did not answer the forwarded request")]
    Forward(#[source] reqwest::Error),
}

/// One answer that the validator sent back to a forwarded request.
pub struct Forwarded {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Deserialize)]
struct Answer {
    result: Option<Value>,
    error: Option<RpcErrorObject>,
}

#[derive(Clone)]
pub struct Upstream {
    http: reqwest::Client,
    url: String,
}

/// The headers that name one hop, not the request.
fn hop_header(name: &HeaderName) -> bool {
    [
        header::CONNECTION,
        header::HOST,
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::TE,
        header::TRAILER,
        header::UPGRADE,
        header::PROXY_AUTHORIZATION,
        header::PROXY_AUTHENTICATE,
    ]
    .contains(name)
        || name.as_str() == "keep-alive"
}

pub fn copy_headers(from: &HeaderMap) -> HeaderMap {
    let mut to = HeaderMap::new();
    for (name, value) in from {
        if !hop_header(name) {
            to.append(name.clone(), value.clone());
        }
    }
    to
}

impl Upstream {
    pub fn new(url: &str) -> Result<Self, reqwest::Error> {
        // The proxy passes the body bytes as they are, so it must not decode them.
        let http = reqwest::Client::builder()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .build()?;
        Ok(Self {
            http,
            url: url.trim_end_matches('/').to_owned(),
        })
    }

    /// The result of one call, or the error object of the validator.
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<T, UpstreamError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let response = self
            .http
            .post(&self.url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|source| UpstreamError::Http { method, source })?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(UpstreamError::Status { method, status });
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|source| UpstreamError::Http { method, source })?;
        let answer: Answer =
            serde_json::from_slice(&bytes).map_err(|_| UpstreamError::Answer { method })?;
        match (answer.result, answer.error) {
            (_, Some(error)) => Err(UpstreamError::Rpc { method, error }),
            (Some(result), None) => {
                serde_json::from_value(result).map_err(|_| UpstreamError::Answer { method })
            }
            (None, None) => Err(UpstreamError::Answer { method }),
        }
    }

    /// Sends the request to the validator as it came, and gives back its answer.
    pub async fn forward(
        &self,
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Forwarded, UpstreamError> {
        let response = self
            .http
            .request(method, format!("{}{path_and_query}", self.url))
            .headers(copy_headers(headers))
            .body(body)
            .send()
            .await
            .map_err(UpstreamError::Forward)?;
        let status = response.status();
        let headers = copy_headers(response.headers());
        let body = response.bytes().await.map_err(UpstreamError::Forward)?;
        Ok(Forwarded {
            status,
            headers,
            body,
        })
    }
}
