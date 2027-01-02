//! `getTokenAccountsByOwner` and `getTokenAccountsByDelegate`, with the
//! contract of the Agave 4 RPC. The index names the accounts, and the
//! validator gives their current data.

use std::{io::Write as _, str::FromStr as _};

use base64::{prelude::BASE64_STANDARD, Engine as _};
use serde_json::{json, Value};
use solana_account_decoder_client_types::{UiAccountEncoding, UiDataSliceConfig};
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::{RpcAccountInfoConfig, RpcTokenAccountsFilter};

use crate::{
    token_index::{
        is_token_program, mint_unpacks, Shared, TokenAccount, MAX_KEYS_PER_READ, NATIVE_MINT,
        TOKEN_PROGRAM,
    },
    upstream::{RpcErrorObject, Upstream, UpstreamError},
};

const INVALID_REQUEST: i64 = -32600;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const NODE_UNHEALTHY: i64 = -32005;
const MAX_BASE58_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Owner,
    Delegate,
}

impl Lookup {
    pub fn from_method(method: &str) -> Option<Self> {
        match method {
            "getTokenAccountsByOwner" => Some(Self::Owner),
            "getTokenAccountsByDelegate" => Some(Self::Delegate),
            _ => None,
        }
    }
}

fn invalid_params(message: impl Into<String>) -> RpcErrorObject {
    RpcErrorObject::new(INVALID_PARAMS, message)
}

fn verify_pubkey(input: &str) -> Result<Pubkey, RpcErrorObject> {
    Pubkey::from_str(input).map_err(|error| invalid_params(format!("Invalid param: {error:?}")))
}

/// The params as the jsonrpc-derive code of Agave reads them.
fn parse_params(
    params: Value,
) -> Result<(String, RpcTokenAccountsFilter, RpcAccountInfoConfig), RpcErrorObject> {
    let len = match &params {
        Value::Null => 0,
        Value::Array(items) => items.len(),
        _ => return Err(invalid_params("`params` should be an array")),
    };
    let parse_error =
        |error: serde_json::Error| invalid_params(format!("Invalid params: {error}."));
    match len {
        0 | 1 => Err(invalid_params(
            "`params` should have at least 2 argument(s)",
        )),
        2 => {
            let (key, filter): (String, RpcTokenAccountsFilter) =
                serde_json::from_value(params).map_err(parse_error)?;
            Ok((key, filter, RpcAccountInfoConfig::default()))
        }
        3 => {
            let (key, filter, config): (
                String,
                RpcTokenAccountsFilter,
                Option<RpcAccountInfoConfig>,
            ) = serde_json::from_value(params).map_err(parse_error)?;
            Ok((key, filter, config.unwrap_or_default()))
        }
        _ => Err(RpcErrorObject {
            code: INVALID_PARAMS,
            message: "Invalid parameters: Expected from 2 to 3 parameters.".to_owned(),
            data: Some(Value::String(format!("{:?}", format!("Got: {len}")))),
        }),
    }
}

enum Filter {
    Mint(Pubkey),
    Program(Pubkey),
}

fn upstream_error(error: UpstreamError) -> RpcErrorObject {
    match error {
        UpstreamError::Rpc { error, .. } => error,
        error => RpcErrorObject::new(INTERNAL_ERROR, error.to_string()),
    }
}

fn slice(data: &[u8], config: Option<UiDataSliceConfig>) -> &[u8] {
    match config {
        None => data,
        Some(UiDataSliceConfig { offset, .. }) if offset >= data.len() => &[],
        Some(UiDataSliceConfig { offset, length }) if length > data.len() - offset => {
            &data[offset..]
        }
        Some(UiDataSliceConfig { offset, length }) => &data[offset..offset + length],
    }
}

/// The `data` field of a UI account, as the validator encodes it.
fn encode_data(
    data: &[u8],
    encoding: UiAccountEncoding,
    data_slice: Option<UiDataSliceConfig>,
) -> Result<Value, RpcErrorObject> {
    let data = slice(data, data_slice);
    if matches!(
        encoding,
        UiAccountEncoding::Binary | UiAccountEncoding::Base58
    ) && data.len() > MAX_BASE58_BYTES
    {
        return Err(RpcErrorObject::new(
            INVALID_REQUEST,
            format!(
                "Encoded binary (base 58) data should be less than {MAX_BASE58_BYTES} bytes, \
                 please use Base64 encoding."
            ),
        ));
    }
    Ok(match encoding {
        UiAccountEncoding::Binary => json!(bs58::encode(data).into_string()),
        UiAccountEncoding::Base58 => json!([bs58::encode(data).into_string(), "base58"]),
        UiAccountEncoding::Base64 | UiAccountEncoding::JsonParsed => {
            json!([BASE64_STANDARD.encode(data), "base64"])
        }
        UiAccountEncoding::Base64Zstd => {
            let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 0)
                .map_err(|error| RpcErrorObject::new(INTERNAL_ERROR, error.to_string()))?;
            match encoder.write_all(data).and_then(|()| encoder.finish()) {
                Ok(compressed) => json!([BASE64_STANDARD.encode(compressed), "base64+zstd"]),
                Err(_) => json!([BASE64_STANDARD.encode(data), "base64"]),
            }
        }
    })
}

/// One account of a `getMultipleAccounts` answer.
struct Read<'a> {
    account: &'a Value,
    program: Pubkey,
}

fn bad_answer() -> RpcErrorObject {
    upstream_error(UpstreamError::Answer {
        method: "getMultipleAccounts",
    })
}

impl<'a> Read<'a> {
    fn new(account: &'a Value) -> Result<Option<Self>, RpcErrorObject> {
        if account.is_null() {
            return Ok(None);
        }
        let program = account["owner"]
            .as_str()
            .and_then(|owner| Pubkey::from_str(owner).ok())
            .ok_or_else(bad_answer)?;
        Ok(Some(Self { account, program }))
    }

    fn bytes(&self) -> Result<Vec<u8>, RpcErrorObject> {
        match &self.account["data"] {
            Value::Array(pair) if pair.len() == 2 && pair[1] == "base64" => pair[0]
                .as_str()
                .and_then(|text| BASE64_STANDARD.decode(text).ok())
                .ok_or_else(bad_answer),
            _ => Err(bad_answer()),
        }
    }

    /// The token account in a `jsonParsed` read. `None` when the validator
    /// could not parse it as a token account.
    fn parsed(&self) -> Result<Option<TokenAccount>, RpcErrorObject> {
        let data = &self.account["data"];
        if !data.is_object() || data["parsed"]["type"] != "account" {
            return Ok(None);
        }
        let info = &data["parsed"]["info"];
        let key = |field: &str| -> Result<Option<Pubkey>, RpcErrorObject> {
            match &info[field] {
                Value::Null => Ok(None),
                Value::String(text) => Pubkey::from_str(text).map(Some).map_err(|_| bad_answer()),
                _ => Err(bad_answer()),
            }
        };
        Ok(Some(TokenAccount {
            mint: key("mint")?.ok_or_else(bad_answer)?,
            owner: key("owner")?.ok_or_else(bad_answer)?,
            delegate: key("delegate")?,
        }))
    }
}

/// The answer to one `getTokenAccountsByOwner` or `getTokenAccountsByDelegate` call.
pub async fn token_accounts(
    upstream: &Upstream,
    shared: &Shared,
    lookup: Lookup,
    params: Value,
) -> Result<Value, RpcErrorObject> {
    let (key, filter, config) = parse_params(params)?;
    let key = verify_pubkey(&key)?;
    let filter = match filter {
        RpcTokenAccountsFilter::Mint(mint) => Filter::Mint(verify_pubkey(&mint)?),
        RpcTokenAccountsFilter::ProgramId(program) => Filter::Program(verify_pubkey(&program)?),
    };
    if let Err(behind) = shared.ready() {
        return Err(RpcErrorObject {
            code: NODE_UNHEALTHY,
            message: format!("Node is behind by {} slots", behind.0),
            data: Some(json!({"numSlotsBehind": behind.0})),
        });
    }
    let RpcAccountInfoConfig {
        encoding,
        data_slice,
        commitment,
        min_context_slot,
    } = config;
    let encoding = encoding.unwrap_or(UiAccountEncoding::Binary);
    let read_encoding = if encoding == UiAccountEncoding::JsonParsed {
        UiAccountEncoding::JsonParsed
    } else {
        UiAccountEncoding::Base64
    };

    let candidates = match &filter {
        Filter::Program(program) if !is_token_program(program) => Vec::new(),
        _ => shared.read(|index| match lookup {
            Lookup::Owner => index.by_owner(&key),
            Lookup::Delegate => index.by_delegate(&key),
        }),
    };
    let mint_read = match &filter {
        Filter::Mint(mint) if *mint != NATIVE_MINT => Some(*mint),
        _ => None,
    };
    let mut reads: Vec<(Vec<Pubkey>, UiAccountEncoding)> = Vec::new();
    if let Some(mint) = mint_read {
        reads.push((vec![mint], UiAccountEncoding::Base64));
    }
    reads.extend(
        candidates
            .chunks(MAX_KEYS_PER_READ)
            .map(|chunk| (chunk.to_vec(), read_encoding)),
    );
    if reads.is_empty() {
        reads.push((Vec::new(), read_encoding));
    }
    let answers = futures::future::join_all(reads.iter().map(|(keys, read_encoding)| {
        let keys: Vec<String> = keys.iter().map(Pubkey::to_string).collect();
        let config = RpcAccountInfoConfig {
            encoding: Some(*read_encoding),
            data_slice: None,
            commitment,
            min_context_slot,
        };
        upstream.call::<Value>("getMultipleAccounts", json!([keys, config]))
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()
    .map_err(upstream_error)?;

    let mut context: Option<&Value> = None;
    for answer in &answers {
        let slot = answer["context"]["slot"].as_u64().ok_or_else(bad_answer)?;
        if context.is_none_or(|lowest| lowest["slot"].as_u64() > Some(slot)) {
            context = Some(&answer["context"]);
        }
    }
    let context = context.cloned().ok_or_else(bad_answer)?;
    let mut answers = answers.iter().zip(&reads);

    let program = match filter {
        Filter::Mint(mint) if mint == NATIVE_MINT => TOKEN_PROGRAM,
        Filter::Mint(_) => {
            let (answer, _) = answers.next().ok_or_else(bad_answer)?;
            let read = answer["value"]
                .get(0)
                .map(Read::new)
                .transpose()?
                .flatten()
                .ok_or_else(|| invalid_params("Invalid param: could not find mint"))?;
            if !mint_unpacks(&read.bytes()?) {
                return Err(invalid_params(
                    "Invalid param: Token mint could not be unpacked",
                ));
            }
            if !is_token_program(&read.program) {
                return Err(invalid_params("Invalid param: not a Token mint"));
            }
            read.program
        }
        Filter::Program(program) if is_token_program(&program) => program,
        Filter::Program(_) => {
            return Err(invalid_params(
                "Invalid param: unrecognized Token program id",
            ))
        }
    };
    let mint = match filter {
        Filter::Mint(mint) => Some(mint),
        Filter::Program(_) => None,
    };

    let mut value = Vec::new();
    for (answer, (keys, _)) in answers {
        let accounts = answer["value"].as_array().ok_or_else(bad_answer)?;
        if accounts.len() != keys.len() {
            return Err(bad_answer());
        }
        for (pubkey, account) in keys.iter().zip(accounts) {
            let Some(read) = Read::new(account)? else {
                continue;
            };
            if read.program != program {
                continue;
            }
            let (token, bytes) = if encoding == UiAccountEncoding::JsonParsed {
                (read.parsed()?, None)
            } else {
                let bytes = read.bytes()?;
                (TokenAccount::parse(&bytes), Some(bytes))
            };
            let Some(token) = token else {
                continue;
            };
            let holder = match lookup {
                Lookup::Owner => Some(token.owner),
                Lookup::Delegate => token.delegate,
            };
            if holder != Some(key) || mint.is_some_and(|mint| mint != token.mint) {
                continue;
            }
            let mut account = account.clone();
            if let Some(bytes) = bytes {
                account["data"] = encode_data(&bytes, encoding, data_slice)?;
            }
            value.push(json!({"pubkey": pubkey.to_string(), "account": account}));
        }
    }
    Ok(json!({"context": context, "value": value}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_obey_the_agave_rules() {
        let owner = Pubkey::new_unique().to_string();
        let error = |params: Value| parse_params(params).unwrap_err();
        assert_eq!(
            error(Value::Null).message,
            "`params` should have at least 2 argument(s)"
        );
        assert_eq!(
            error(json!({"a": 1})).message,
            "`params` should be an array"
        );
        let four = error(json!([owner, {"mint": owner}, {}, 4]));
        assert_eq!(
            four.message,
            "Invalid parameters: Expected from 2 to 3 parameters."
        );
        assert_eq!(four.data, Some(json!("\"Got: 4\"")));
        assert_eq!(
            error(json!([owner, {"foo": "x"}])).message,
            "Invalid params: unknown variant `foo`, expected `mint` or `programId`."
        );
        assert_eq!(
            error(json!([owner, {"mint": owner}, {"encoding": "foo"}])).message,
            "Invalid params: unknown variant `foo`, expected one of `binary`, `base58`, \
             `base64`, `jsonParsed`, `base64+zstd`."
        );
        let (_, _, config) = parse_params(json!([owner, {"mint": owner}, null])).unwrap();
        assert_eq!(config, RpcAccountInfoConfig::default());
        assert_eq!(
            verify_pubkey("x").unwrap_err().message,
            "Invalid param: WrongSize"
        );
    }

    #[test]
    fn data_slices_like_the_validator() {
        let data: Vec<u8> = (0..165).map(|byte| byte as u8).collect();
        let sliced = |offset, length| {
            encode_data(
                &data,
                UiAccountEncoding::Base64,
                Some(UiDataSliceConfig { offset, length }),
            )
            .unwrap()
        };
        assert_eq!(sliced(200, 4), json!(["", "base64"]));
        assert_eq!(
            sliced(160, 100),
            json!([BASE64_STANDARD.encode(&data[160..]), "base64"])
        );
        assert_eq!(
            sliced(32, 32),
            json!([BASE64_STANDARD.encode(&data[32..64]), "base64"])
        );
        let error = encode_data(&data, UiAccountEncoding::Binary, None).unwrap_err();
        assert_eq!(error.code, INVALID_REQUEST);
        assert_eq!(
            encode_data(
                &data,
                UiAccountEncoding::Base58,
                Some(UiDataSliceConfig {
                    offset: 0,
                    length: 32
                })
            )
            .unwrap(),
            json!([bs58::encode(&data[..32]).into_string(), "base58"])
        );
    }
}
