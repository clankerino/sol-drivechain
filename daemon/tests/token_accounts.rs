//! Compares the proxy answers with the answers of a real Agave 4 validator,
//! which still serves the token account scans itself.

use std::{
    net::SocketAddr,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use axum::{body::Bytes, extract::Request, http::StatusCode, response::Response};

use serde_json::{json, Value};
use sol_drivechain_daemon::{
    rpc_proxy,
    token_index::{NATIVE_MINT, TOKEN_2022_PROGRAM, TOKEN_PROGRAM},
};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer as _;
use solana_transaction::Transaction;

const RPC_PORT: u16 = 28899;
const PROXY_PORT: u16 = 28898;
const AGAVE_5_PORT: u16 = 28897;
static SCANS_AT_UPSTREAM: AtomicUsize = AtomicUsize::new(0);
const SYSTEM_PROGRAM: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");

struct Validator(Child);

impl Drop for Validator {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_validator(ledger: &PathBuf) -> Validator {
    let binary = std::env::var("SOLANA_TEST_VALIDATOR")
        .expect("SOLANA_TEST_VALIDATOR names a solana-test-validator of Agave 4");
    let child = Command::new(binary)
        .arg("--ledger")
        .arg(ledger)
        .args(["--reset", "--quiet"])
        .args(["--rpc-port", &RPC_PORT.to_string()])
        .args(["--faucet-port", "29900"])
        .args(["--gossip-port", "28000"])
        .args(["--dynamic-port-range", "28001-28030"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the test validator starts");
    Validator(child)
}

fn is_scan(request: &Value) -> bool {
    match request {
        Value::Array(batch) => batch.iter().any(is_scan),
        request => request["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("getTokenAccountsBy")),
    }
}

/// Passes requests to the 4.x validator, but refuses the scans as Agave 5 does.
async fn agave_5(request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body: Bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    if serde_json::from_slice(&body).is_ok_and(|request: Value| is_scan(&request)) {
        SCANS_AT_UPSTREAM.fetch_add(1, Ordering::SeqCst);
        let error = json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "Method not found"}, "id": 1});
        return Response::new(error.to_string().into());
    }
    let upstream = reqwest::Client::new()
        .request(
            parts.method,
            format!("http://127.0.0.1:{RPC_PORT}{}", parts.uri),
        )
        .headers(parts.headers)
        .body(body)
        .send()
        .await
        .unwrap();
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::from_u16(upstream.status().as_u16()).unwrap();
    *response.headers_mut() = upstream.headers().clone();
    *response.body_mut() = upstream.bytes().await.unwrap().into();
    response
}

async fn try_post(port: u16, body: &Value) -> reqwest::Result<Value> {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await?;
    Ok(serde_json::from_slice(&response.bytes().await?).unwrap())
}

async fn post(port: u16, body: &Value) -> Value {
    try_post(port, body).await.unwrap()
}

fn call(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})
}

async fn send(
    rpc: &RpcClient,
    payer: &Keypair,
    signers: &[&Keypair],
    instructions: &[Instruction],
) {
    let blockhash = rpc.get_latest_blockhash().await.unwrap();
    let mut all = vec![payer];
    all.extend_from_slice(signers);
    let transaction =
        Transaction::new_signed_with_payer(instructions, Some(&payer.pubkey()), &all, blockhash);
    rpc.send_and_confirm_transaction(&transaction)
        .await
        .unwrap();
}

fn create_account(
    payer: &Pubkey,
    new: &Pubkey,
    lamports: u64,
    space: u64,
    owner: &Pubkey,
) -> Instruction {
    let mut data = 0u32.to_le_bytes().to_vec();
    data.extend(lamports.to_le_bytes());
    data.extend(space.to_le_bytes());
    data.extend(owner.to_bytes());
    Instruction::new_with_bytes(
        SYSTEM_PROGRAM,
        &data,
        vec![AccountMeta::new(*payer, true), AccountMeta::new(*new, true)],
    )
}

fn initialize_mint(
    program: &Pubkey,
    mint: &Pubkey,
    authority: &Pubkey,
    decimals: u8,
) -> Instruction {
    let mut data = vec![20, decimals];
    data.extend(authority.to_bytes());
    data.push(0);
    Instruction::new_with_bytes(*program, &data, vec![AccountMeta::new(*mint, false)])
}

fn initialize_account(
    program: &Pubkey,
    account: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Instruction {
    let mut data = vec![18];
    data.extend(owner.to_bytes());
    Instruction::new_with_bytes(
        *program,
        &data,
        vec![
            AccountMeta::new(*account, false),
            AccountMeta::new_readonly(*mint, false),
        ],
    )
}

fn mint_to(
    program: &Pubkey,
    mint: &Pubkey,
    account: &Pubkey,
    authority: &Pubkey,
    amount: u64,
) -> Instruction {
    let mut data = vec![7];
    data.extend(amount.to_le_bytes());
    Instruction::new_with_bytes(
        *program,
        &data,
        vec![
            AccountMeta::new(*mint, false),
            AccountMeta::new(*account, false),
            AccountMeta::new_readonly(*authority, true),
        ],
    )
}

fn approve(account: &Pubkey, delegate: &Pubkey, owner: &Pubkey, amount: u64) -> Instruction {
    let mut data = vec![4];
    data.extend(amount.to_le_bytes());
    Instruction::new_with_bytes(
        TOKEN_PROGRAM,
        &data,
        vec![
            AccountMeta::new(*account, false),
            AccountMeta::new_readonly(*delegate, false),
            AccountMeta::new_readonly(*owner, true),
        ],
    )
}

fn set_owner(account: &Pubkey, owner: &Pubkey, new_owner: &Pubkey) -> Instruction {
    let mut data = vec![6, 2, 1];
    data.extend(new_owner.to_bytes());
    Instruction::new_with_bytes(
        TOKEN_PROGRAM,
        &data,
        vec![
            AccountMeta::new(*account, false),
            AccountMeta::new_readonly(*owner, true),
        ],
    )
}

fn close(account: &Pubkey, destination: &Pubkey, owner: &Pubkey) -> Instruction {
    Instruction::new_with_bytes(
        TOKEN_PROGRAM,
        &[9],
        vec![
            AccountMeta::new(*account, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(*owner, true),
        ],
    )
}

struct Chain {
    rpc: RpcClient,
    payer: Keypair,
}

impl Chain {
    async fn rent(&self, space: usize) -> u64 {
        self.rpc
            .get_minimum_balance_for_rent_exemption(space)
            .await
            .unwrap()
    }

    async fn mint(&self, program: &Pubkey, decimals: u8) -> Keypair {
        let mint = Keypair::new();
        let rent = self.rent(82).await;
        send(
            &self.rpc,
            &self.payer,
            &[&mint],
            &[
                create_account(&self.payer.pubkey(), &mint.pubkey(), rent, 82, program),
                initialize_mint(program, &mint.pubkey(), &self.payer.pubkey(), decimals),
            ],
        )
        .await;
        mint
    }

    /// A token account with `amount` tokens. A Token-2022 account gets the
    /// immutable owner extension, so its data is longer than 165 bytes.
    async fn account(
        &self,
        program: &Pubkey,
        mint: &Pubkey,
        owner: &Pubkey,
        amount: u64,
    ) -> Pubkey {
        let account = Keypair::new();
        let space = if *program == TOKEN_2022_PROGRAM {
            170
        } else {
            165
        };
        let rent = self.rent(space).await;
        let mut instructions = vec![create_account(
            &self.payer.pubkey(),
            &account.pubkey(),
            rent,
            space as u64,
            program,
        )];
        if *program == TOKEN_2022_PROGRAM {
            instructions.push(Instruction::new_with_bytes(
                *program,
                &[22],
                vec![AccountMeta::new(account.pubkey(), false)],
            ));
        }
        instructions.push(initialize_account(program, &account.pubkey(), mint, owner));
        if amount > 0 {
            instructions.push(mint_to(
                program,
                mint,
                &account.pubkey(),
                &self.payer.pubkey(),
                amount,
            ));
        }
        send(&self.rpc, &self.payer, &[&account], &instructions).await;
        account.pubkey()
    }
}

fn without_slot(mut answer: Value) -> Value {
    if let Some(context) = answer["result"].get_mut("context") {
        context.as_object_mut().unwrap().remove("slot");
    }
    if let Some(data) = answer["error"].get_mut("data") {
        if data.get("contextSlot").is_some() {
            *data = Value::Null;
        }
    }
    answer
}

async fn same_answer(request: &Value) -> Value {
    let direct = without_slot(post(RPC_PORT, request).await);
    let proxied = without_slot(post(PROXY_PORT, request).await);
    assert_eq!(proxied, direct, "the answers differ for {request}");
    direct
}

async fn wait_for_tip(rpc: &RpcClient) {
    let slot = rpc.get_slot().await.unwrap();
    for _ in 0..200 {
        let answer = try_post(
            PROXY_PORT,
            &call("getTokenAccountsByOwner", json!([Pubkey::new_unique().to_string(), {"programId": TOKEN_PROGRAM.to_string()}, {"commitment": "confirmed"}])),
        )
        .await
        .unwrap_or_default();
        if answer.get("result").is_some()
            && answer["result"]["context"]["slot"].as_u64() > Some(slot + 2)
        {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("the proxy index did not reach slot {slot}");
}

fn start_proxy(index_file: PathBuf) -> tokio::task::JoinHandle<Result<(), rpc_proxy::ProxyError>> {
    tokio::spawn(rpc_proxy::run(rpc_proxy::Settings {
        listen: SocketAddr::from(([127, 0, 0, 1], PROXY_PORT)),
        solana_rpc_url: format!("http://127.0.0.1:{AGAVE_5_PORT}"),
        index_file,
        interval: Duration::from_millis(200),
        genesis_token_accounts: Vec::new(),
    }))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the solana-test-validator in SOLANA_TEST_VALIDATOR"]
async fn the_proxy_answers_like_agave_4() {
    let directory = std::env::temp_dir().join(format!("rpc-proxy-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let _validator = start_validator(&directory.join("ledger"));
    let rpc = RpcClient::new_with_commitment(
        format!("http://127.0.0.1:{RPC_PORT}"),
        solana_commitment_config::CommitmentConfig::confirmed(),
    );
    for _ in 0..120 {
        if rpc.get_slot().await.is_ok_and(|slot| slot > 2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let payer = Keypair::new();
    let airdrop = rpc
        .request_airdrop(&payer.pubkey(), 100_000_000_000)
        .await
        .unwrap();
    while !rpc.confirm_transaction(&airdrop).await.unwrap() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let chain = Chain { rpc, payer };
    let owner = Keypair::new();
    let other = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();
    let mint = chain.mint(&TOKEN_PROGRAM, 6).await.pubkey();
    let mint_2022 = chain.mint(&TOKEN_2022_PROGRAM, 9).await.pubkey();
    let mut held = Vec::new();
    for amount in [1_000, 0, 7] {
        held.push(
            chain
                .account(&TOKEN_PROGRAM, &mint, &owner.pubkey(), amount)
                .await,
        );
    }
    let moved = chain
        .account(&TOKEN_PROGRAM, &mint, &owner.pubkey(), 3)
        .await;
    let closed = chain
        .account(&TOKEN_PROGRAM, &mint, &owner.pubkey(), 0)
        .await;
    let extended = chain
        .account(&TOKEN_2022_PROGRAM, &mint_2022, &owner.pubkey(), 5)
        .await;
    send(
        &chain.rpc,
        &chain.payer,
        &[&owner],
        &[approve(&held[0], &delegate, &owner.pubkey(), 10)],
    )
    .await;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", AGAVE_5_PORT))
        .await
        .unwrap();
    tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(agave_5)).await });

    let index_file = directory.join("index.json");
    let proxy = start_proxy(index_file.clone());
    wait_for_tip(&chain.rpc).await;

    send(
        &chain.rpc,
        &chain.payer,
        &[&owner],
        &[set_owner(&moved, &owner.pubkey(), &other)],
    )
    .await;
    send(
        &chain.rpc,
        &chain.payer,
        &[&owner],
        &[close(&closed, &chain.payer.pubkey(), &owner.pubkey())],
    )
    .await;
    let late = chain
        .account(&TOKEN_2022_PROGRAM, &mint_2022, &owner.pubkey(), 1)
        .await;
    wait_for_tip(&chain.rpc).await;

    let owner_key = owner.pubkey().to_string();
    let filters = [
        json!({"programId": TOKEN_PROGRAM.to_string()}),
        json!({"programId": TOKEN_2022_PROGRAM.to_string()}),
        json!({"mint": mint.to_string()}),
        json!({"mint": mint_2022.to_string()}),
        json!({"mint": NATIVE_MINT.to_string()}),
    ];
    let configs = [
        json!({"commitment": "confirmed"}),
        json!({"commitment": "confirmed", "encoding": "base58"}),
        json!({"commitment": "confirmed", "encoding": "base64"}),
        json!({"commitment": "confirmed", "encoding": "base64+zstd"}),
        json!({"commitment": "confirmed", "encoding": "jsonParsed"}),
        json!({"commitment": "confirmed", "encoding": "base64", "dataSlice": {"offset": 32, "length": 32}}),
        json!({"commitment": "confirmed", "encoding": "base58", "dataSlice": {"offset": 0, "length": 64}}),
        json!({"commitment": "confirmed", "dataSlice": {"offset": 160, "length": 100}}),
        json!({"commitment": "confirmed", "encoding": "jsonParsed", "dataSlice": {"offset": 0, "length": 8}}),
    ];
    for key in [&owner_key, &other.to_string()] {
        for filter in &filters {
            for config in &configs {
                same_answer(&call(
                    "getTokenAccountsByOwner",
                    json!([key, filter, config]),
                ))
                .await;
            }
        }
    }
    for filter in &filters {
        same_answer(&call(
            "getTokenAccountsByDelegate",
            json!([delegate.to_string(), filter, {"commitment": "confirmed", "encoding": "jsonParsed"}]),
        ))
        .await;
    }

    let parsed = same_answer(&call(
        "getTokenAccountsByOwner",
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {"commitment": "confirmed", "encoding": "jsonParsed"}]),
    ))
    .await;
    let mut want: Vec<String> = held.iter().map(Pubkey::to_string).collect();
    want.sort_by_key(|key| key.parse::<Pubkey>().unwrap());
    let found: Vec<&str> = parsed["result"]["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["pubkey"].as_str().unwrap())
        .collect();
    assert_eq!(found, want);
    let parsed_2022 = same_answer(&call(
        "getTokenAccountsByOwner",
        json!([owner_key, {"programId": TOKEN_2022_PROGRAM.to_string()}, {"commitment": "confirmed", "encoding": "base64"}]),
    ))
    .await;
    assert_eq!(parsed_2022["result"]["value"].as_array().unwrap().len(), 2);
    assert!([extended, late]
        .iter()
        .all(|key| parsed_2022.to_string().contains(&key.to_string())));
    let moved_answer = same_answer(&call(
        "getTokenAccountsByOwner",
        json!([other.to_string(), {"mint": mint.to_string()}, {"commitment": "confirmed", "encoding": "base64"}]),
    ))
    .await;
    assert_eq!(
        moved_answer["result"]["value"][0]["pubkey"],
        moved.to_string()
    );

    for params in [
        json!([]),
        json!(["x", {"mint": mint.to_string()}]),
        json!([owner_key]),
        json!({"a": 1}),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {}, 4]),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {"encoding": "foo"}]),
        json!([owner_key, {"programId": SYSTEM_PROGRAM.to_string()}]),
        json!([owner_key, {"mint": SYSTEM_PROGRAM.to_string()}]),
        json!([owner_key, {"mint": Pubkey::new_unique().to_string()}]),
        json!([owner_key, {"mint": held[0].to_string()}]),
        json!([owner_key, {"foo": "x"}]),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {"minContextSlot": 99_999_999}]),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {"commitment": "confirmed", "encoding": "binary"}]),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, null]),
        json!([owner_key, {"programId": TOKEN_PROGRAM.to_string()}, {"commitment": "bogus"}]),
        json!([owner_key, {"programId": "x"}]),
    ] {
        same_answer(&call("getTokenAccountsByOwner", params)).await;
    }
    same_answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "getTokenAccountsByOwner"})).await;

    let batch = json!([
        call("getGenesisHash", json!([])),
        call("getTokenAccountsByOwner", json!([owner_key, {"mint": mint.to_string()}, {"commitment": "confirmed", "encoding": "jsonParsed"}])),
        {"jsonrpc": "2.0", "method": "getSlot"},
        call("getTokenAccountsByDelegate", json!(["x", {"mint": mint.to_string()}])),
        call("getBalance", json!([owner_key, {"commitment": "confirmed"}])),
    ]);
    let answers = post(PROXY_PORT, &batch).await;
    let answers = answers.as_array().unwrap();
    assert_eq!(answers.len(), 4);
    let single = |index: usize| batch[index].clone();
    for (answer, index) in answers.iter().zip([0, 1, 3, 4]) {
        assert_eq!(
            without_slot(answer.clone()),
            without_slot(post(RPC_PORT, &single(index)).await)
        );
    }

    let headers = |port: u16, method: reqwest::Method, body: &'static str| async move {
        let response = reqwest::Client::new()
            .request(method, format!("http://127.0.0.1:{port}"))
            .header("origin", "https://wallet.example")
            .header("content-type", "application/json")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type")
            .body(body)
            .send()
            .await
            .unwrap();
        let mut headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter(|(name, _)| !["date", "content-length"].contains(&name.as_str()))
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        (response.status(), headers)
    };
    let scan = r#"{"jsonrpc":"2.0","id":1,"method":"getTokenAccountsByOwner","params":["6cRiszKEXaCkR3jkkdxzzvLkB8jG3sxc4amhhi7KBye7",{"programId":"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"}]}"#;
    assert_eq!(
        headers(PROXY_PORT, reqwest::Method::OPTIONS, "").await,
        headers(RPC_PORT, reqwest::Method::OPTIONS, "").await
    );
    assert_eq!(
        headers(PROXY_PORT, reqwest::Method::POST, scan).await,
        headers(RPC_PORT, reqwest::Method::POST, scan).await
    );

    proxy.abort();
    let _ = proxy.await;
    let saved: Value = serde_json::from_slice(&std::fs::read(&index_file).unwrap()).unwrap();
    let saved_slot = saved["next_slot"].as_u64().unwrap();
    assert!(saved_slot > 0);
    assert_eq!(saved["accounts"].as_array().unwrap().len(), 6);
    let proxy = start_proxy(index_file.clone());
    wait_for_tip(&chain.rpc).await;
    same_answer(&call(
        "getTokenAccountsByOwner",
        json!([owner_key, {"programId": TOKEN_2022_PROGRAM.to_string()}, {"commitment": "confirmed", "encoding": "jsonParsed"}]),
    ))
    .await;
    proxy.abort();
    let _ = proxy.await;
    assert_eq!(SCANS_AT_UPSTREAM.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(&directory).unwrap();
}
