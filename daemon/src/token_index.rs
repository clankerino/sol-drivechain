//! The index of SPL Token and Token-2022 accounts by owner and by delegate.
//! It reads the confirmed blocks of the validator, and it reads each token
//! account again after a block writes it.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    str::FromStr as _,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        RwLock,
    },
    time::{Duration, Instant},
};

use base64::{prelude::BASE64_STANDARD, Engine as _};
use futures::{StreamExt as _, TryStreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use solana_pubkey::Pubkey;

use crate::upstream::{Upstream, UpstreamError};

pub const TOKEN_PROGRAM: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_2022_PROGRAM: Pubkey =
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub const NATIVE_MINT: Pubkey =
    Pubkey::from_str_const("So11111111111111111111111111111111111111112");

pub const ACCOUNT_LEN: usize = 165;
const MINT_LEN: usize = 82;
const MULTISIG_LEN: usize = 355;
const ACCOUNT_STATE_INDEX: usize = 108;
const ACCOUNT_TYPE_MINT: u8 = 1;
const ACCOUNT_TYPE_ACCOUNT: u8 = 2;
const GENESIS_SLOT: u64 = 0;
/// The validator reads at most this many keys in one `getMultipleAccounts`.
pub const MAX_KEYS_PER_READ: usize = 100;
const SLOTS_PER_STEP: u64 = 2_000;
const BLOCK_READS_AT_ONCE: usize = 16;
const SAVE_INTERVAL: Duration = Duration::from_secs(60);
/// Agave 5 has version 1 transactions, and a block read fails on a version above this.
const MAX_TRANSACTION_VERSION: u8 = u8::MAX;

pub fn is_token_program(program: &Pubkey) -> bool {
    *program == TOKEN_PROGRAM || *program == TOKEN_2022_PROGRAM
}

/// The fields of a token account that the index and the filters read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenAccount {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub delegate: Option<Pubkey>,
}

fn key_at(data: &[u8], start: usize) -> Pubkey {
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&data[start..start + 32]);
    Pubkey::new_from_array(bytes)
}

impl TokenAccount {
    /// The account when the data holds an initialized token account, with the
    /// same test as the `TokenAccountState` filter of the validator.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let shape = data.len() == ACCOUNT_LEN
            || (data.len() > ACCOUNT_LEN
                && data.len() != MULTISIG_LEN
                && data[ACCOUNT_LEN] == ACCOUNT_TYPE_ACCOUNT);
        if !shape || data[ACCOUNT_STATE_INDEX] == 0 {
            return None;
        }
        Some(Self {
            mint: key_at(data, 0),
            owner: key_at(data, 32),
            delegate: (data[72..76] == [1, 0, 0, 0]).then(|| key_at(data, 76)),
        })
    }
}

/// True when the data unpacks as an initialized SPL Token or Token-2022 mint.
pub fn mint_unpacks(data: &[u8]) -> bool {
    if data.len() < MINT_LEN || data.len() == MULTISIG_LEN {
        return false;
    }
    let option_tag = |start: usize| matches!(data[start..start + 4], [0, 0, 0, 0] | [1, 0, 0, 0]);
    if !option_tag(0) || data[45] != 1 || !option_tag(46) {
        return false;
    }
    let rest = &data[MINT_LEN..];
    if rest.is_empty() {
        return true;
    }
    let type_index = ACCOUNT_LEN - MINT_LEN;
    rest.len() > type_index
        && rest[..type_index].iter().all(|byte| *byte == 0)
        && rest[type_index] == ACCOUNT_TYPE_MINT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Holder {
    owner: Pubkey,
    delegate: Option<Pubkey>,
}

impl From<TokenAccount> for Holder {
    fn from(token: TokenAccount) -> Self {
        Self {
            owner: token.owner,
            delegate: token.delegate,
        }
    }
}

/// The token accounts of each owner and each delegate, and the next slot to read.
#[derive(Debug, Default)]
pub struct Index {
    genesis_hash: String,
    next_slot: u64,
    accounts: HashMap<Pubkey, Holder>,
    by_owner: HashMap<Pubkey, BTreeSet<Pubkey>>,
    by_delegate: HashMap<Pubkey, BTreeSet<Pubkey>>,
}

fn unlink(map: &mut HashMap<Pubkey, BTreeSet<Pubkey>>, holder: &Pubkey, account: &Pubkey) {
    if let Some(accounts) = map.get_mut(holder) {
        accounts.remove(account);
        if accounts.is_empty() {
            map.remove(holder);
        }
    }
}

impl Index {
    pub fn new(genesis_hash: String) -> Self {
        Self {
            genesis_hash,
            ..Self::default()
        }
    }

    pub fn next_slot(&self) -> u64 {
        self.next_slot
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn owners(&self) -> usize {
        self.by_owner.len()
    }

    /// Puts the current state of one account in the index. `None` removes it.
    /// True when the index changed.
    pub fn set(&mut self, account: Pubkey, token: Option<TokenAccount>) -> bool {
        self.put(account, token.map(Holder::from))
    }

    fn put(&mut self, account: Pubkey, holder: Option<Holder>) -> bool {
        let old = self.accounts.get(&account).copied();
        if old == holder {
            return false;
        }
        if let Some(old) = old {
            unlink(&mut self.by_owner, &old.owner, &account);
            if let Some(delegate) = old.delegate {
                unlink(&mut self.by_delegate, &delegate, &account);
            }
            self.accounts.remove(&account);
        }
        if let Some(holder) = holder {
            self.by_owner
                .entry(holder.owner)
                .or_default()
                .insert(account);
            if let Some(delegate) = holder.delegate {
                self.by_delegate
                    .entry(delegate)
                    .or_default()
                    .insert(account);
            }
            self.accounts.insert(account, holder);
        }
        true
    }

    /// The token accounts of `owner`, in pubkey order.
    pub fn by_owner(&self, owner: &Pubkey) -> Vec<Pubkey> {
        self.by_owner
            .get(owner)
            .map(|accounts| accounts.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The token accounts that name `delegate`, in pubkey order.
    pub fn by_delegate(&self, delegate: &Pubkey) -> Vec<Pubkey> {
        self.by_delegate
            .get(delegate)
            .map(|accounts| accounts.iter().copied().collect())
            .unwrap_or_default()
    }

    fn snapshot(&self) -> Snapshot {
        let mut accounts: Vec<_> = self
            .accounts
            .iter()
            .map(|(account, holder)| {
                (
                    account.to_string(),
                    holder.owner.to_string(),
                    holder.delegate.map(|delegate| delegate.to_string()),
                )
            })
            .collect();
        accounts.sort();
        Snapshot {
            genesis_hash: self.genesis_hash.clone(),
            next_slot: self.next_slot,
            accounts,
        }
    }

    fn from_snapshot(snapshot: Snapshot) -> Option<Self> {
        let mut index = Self::new(snapshot.genesis_hash);
        index.next_slot = snapshot.next_slot;
        for (account, owner, delegate) in snapshot.accounts {
            let delegate = match delegate {
                Some(delegate) => Some(Pubkey::from_str(&delegate).ok()?),
                None => None,
            };
            let holder = Holder {
                owner: Pubkey::from_str(&owner).ok()?,
                delegate,
            };
            index.put(Pubkey::from_str(&account).ok()?, Some(holder));
        }
        Some(index)
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    genesis_hash: String,
    next_slot: u64,
    /// Account, owner, delegate.
    accounts: Vec<(String, String, Option<String>)>,
}

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    #[error(
        "the validator holds blocks from slot {first} only, and the index needs slot {next}, so \
         the index would miss token accounts"
    )]
    PrunedLedger { first: u64, next: u64 },
    #[error("the index file `{path}` is for the genesis {found}, and the validator runs {want}")]
    WrongGenesis {
        path: PathBuf,
        found: String,
        want: String,
    },
    #[error("the proxy cannot read the index file `{path}`")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the index file `{path}` is not an index")]
    BadFile { path: PathBuf },
    #[error("the proxy cannot write the index file `{path}`")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the validator sent account data for a read of `{method}` that is not base64")]
    NotBase64 { method: &'static str },
}

impl IndexError {
    /// True when a later round can succeed, because the validator did not
    /// answer or was not ready.
    pub fn passes(&self) -> bool {
        matches!(
            self,
            Self::Upstream(
                UpstreamError::Http { .. }
                    | UpstreamError::Status { .. }
                    | UpstreamError::Rpc { .. }
            )
        )
    }
}

async fn load(path: &Path) -> Result<Option<Index>, IndexError> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(IndexError::Read {
                path: path.to_owned(),
                source,
            })
        }
    };
    let bad = || IndexError::BadFile {
        path: path.to_owned(),
    };
    let snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    Index::from_snapshot(snapshot).map(Some).ok_or_else(bad)
}

async fn save(path: &Path, bytes: Vec<u8>) -> Result<(), IndexError> {
    let write = |source| IndexError::Write {
        path: path.to_owned(),
        source,
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut file = tokio::fs::File::create(&temporary).await.map_err(write)?;
    tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
        .await
        .map_err(write)?;
    file.sync_all().await.map_err(write)?;
    tokio::fs::rename(&temporary, path).await.map_err(write)
}

#[derive(Deserialize)]
struct Keyed<T> {
    value: T,
}

#[derive(Deserialize)]
struct RawAccount {
    data: (String, String),
    owner: String,
}

/// The token account state of `account`, from a base64 read.
fn token_state(account: Option<RawAccount>) -> Result<Option<TokenAccount>, IndexError> {
    let Some(account) = account else {
        return Ok(None);
    };
    let not_base64 = || IndexError::NotBase64 {
        method: "getMultipleAccounts",
    };
    if account.data.1 != "base64" {
        return Err(not_base64());
    }
    let program = Pubkey::from_str(&account.owner).map_err(|_| not_base64())?;
    if !is_token_program(&program) {
        return Ok(None);
    }
    let data = BASE64_STANDARD
        .decode(&account.data.0)
        .map_err(|_| not_base64())?;
    Ok(TokenAccount::parse(&data))
}

async fn read_chunk(
    upstream: &Upstream,
    chunk: Vec<Pubkey>,
    min_slot: u64,
) -> Result<Vec<(Pubkey, Option<TokenAccount>)>, IndexError> {
    let keys: Vec<String> = chunk.iter().map(Pubkey::to_string).collect();
    let read: Keyed<Vec<Option<RawAccount>>> = upstream
        .call(
            "getMultipleAccounts",
            json!([keys, {
                "encoding": "base64",
                "commitment": "confirmed",
                "minContextSlot": min_slot,
            }]),
        )
        .await?;
    if read.value.len() != chunk.len() {
        return Err(IndexError::Upstream(UpstreamError::Answer {
            method: "getMultipleAccounts",
        }));
    }
    chunk
        .into_iter()
        .zip(read.value)
        .map(|(key, account)| Ok((key, token_state(account)?)))
        .collect()
}

/// Reads the current token account state of `accounts` at `min_slot` or later.
async fn read_states(
    upstream: &Upstream,
    accounts: &[Pubkey],
    min_slot: u64,
) -> Result<Vec<(Pubkey, Option<TokenAccount>)>, IndexError> {
    let chunks: Vec<Vec<Pubkey>> = accounts
        .chunks(MAX_KEYS_PER_READ)
        .map(<[Pubkey]>::to_vec)
        .collect();
    let states: Vec<Vec<_>> = futures::stream::iter(chunks)
        .map(|chunk| read_chunk(upstream, chunk, min_slot))
        .buffered(BLOCK_READS_AT_ONCE)
        .try_collect()
        .await?;
    Ok(states.into_iter().flatten().collect())
}

#[derive(Deserialize)]
struct Block {
    #[serde(default)]
    transactions: Vec<BlockTransaction>,
}

#[derive(Deserialize)]
struct BlockTransaction {
    transaction: TransactionAccounts,
    meta: Option<TransactionMeta>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransactionAccounts {
    account_keys: Vec<AccountKey>,
}

#[derive(Deserialize)]
struct AccountKey {
    pubkey: String,
    writable: bool,
}

#[derive(Deserialize)]
struct TransactionMeta {
    err: Option<Value>,
}

/// The accounts that the successful token transactions of `slot` write.
async fn written_token_accounts(upstream: &Upstream, slot: u64) -> Result<Vec<Pubkey>, IndexError> {
    let block: Option<Block> = upstream
        .call(
            "getBlock",
            json!([slot, {
                "encoding": "json",
                "transactionDetails": "accounts",
                "rewards": false,
                "maxSupportedTransactionVersion": MAX_TRANSACTION_VERSION,
                "commitment": "confirmed",
            }]),
        )
        .await?;
    let block = block.ok_or(UpstreamError::Answer { method: "getBlock" })?;
    let mut written = Vec::new();
    for transaction in block.transactions {
        if transaction.meta.is_some_and(|meta| meta.err.is_some()) {
            continue;
        }
        let keys = transaction
            .transaction
            .account_keys
            .into_iter()
            .map(|key| {
                Pubkey::from_str(&key.pubkey)
                    .map(|pubkey| (pubkey, key.writable))
                    .map_err(|_| UpstreamError::Answer { method: "getBlock" })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if keys.iter().any(|(key, _)| is_token_program(key)) {
            written.extend(
                keys.into_iter()
                    .filter(|(_, writable)| *writable)
                    .map(|(key, _)| key),
            );
        }
    }
    Ok(written)
}

/// The index as the RPC answers read it.
#[derive(Debug, Default)]
pub struct Shared {
    index: RwLock<Index>,
    caught_up: AtomicBool,
    tip: AtomicU64,
}

/// How far the index is behind the confirmed tip, before the first catch-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Behind(pub u64);

impl Shared {
    pub fn new(index: Index) -> Self {
        Self {
            index: RwLock::new(index),
            ..Self::default()
        }
    }

    pub fn read<T>(&self, f: impl FnOnce(&Index) -> T) -> T {
        f(&self
            .index
            .read()
            .unwrap_or_else(|poison| poison.into_inner()))
    }

    fn write<T>(&self, f: impl FnOnce(&mut Index) -> T) -> T {
        f(&mut self
            .index
            .write()
            .unwrap_or_else(|poison| poison.into_inner()))
    }

    /// `Err` until the index reached the confirmed tip one time.
    pub fn ready(&self) -> Result<(), Behind> {
        if self.caught_up.load(Ordering::Acquire) {
            return Ok(());
        }
        let tip = self.tip.load(Ordering::Acquire);
        Err(Behind(tip.saturating_sub(self.read(Index::next_slot))))
    }
}

pub struct Indexer {
    upstream: Upstream,
    path: PathBuf,
    interval: Duration,
    last_save: Instant,
}

impl Indexer {
    /// Loads the index file, or starts an empty index at the genesis. It
    /// fails when the validator no longer holds the next block to read.
    pub async fn open(
        upstream: Upstream,
        path: PathBuf,
        interval: Duration,
        genesis_accounts: &[Pubkey],
    ) -> Result<(Self, Index), IndexError> {
        let genesis_hash: String = upstream.call("getGenesisHash", json!([])).await?;
        let index = match load(&path).await? {
            Some(index) if index.genesis_hash != genesis_hash => {
                return Err(IndexError::WrongGenesis {
                    path,
                    found: index.genesis_hash,
                    want: genesis_hash,
                })
            }
            Some(index) => index,
            None => {
                let mut index = Index::new(genesis_hash);
                index.next_slot = GENESIS_SLOT;
                for (account, state) in read_states(&upstream, genesis_accounts, 0).await? {
                    index.set(account, state);
                }
                index
            }
        };
        let first: u64 = upstream.call("getFirstAvailableBlock", json!([])).await?;
        if first > index.next_slot {
            return Err(IndexError::PrunedLedger {
                first,
                next: index.next_slot,
            });
        }
        let indexer = Self {
            upstream,
            path,
            interval,
            last_save: Instant::now(),
        };
        indexer.save(&index.snapshot()).await?;
        Ok((indexer, index))
    }

    async fn save(&self, snapshot: &Snapshot) -> Result<(), IndexError> {
        let bytes = serde_json::to_vec(snapshot).map_err(|error| IndexError::Write {
            path: self.path.clone(),
            source: error.into(),
        })?;
        save(&self.path, bytes).await
    }

    /// Reads new blocks until a round fails in a way that the next round
    /// cannot repair.
    pub async fn run(mut self, shared: &Shared) -> Result<(), IndexError> {
        loop {
            match self.round(shared).await {
                Ok(()) => {}
                Err(error) if error.passes() => {
                    tracing::warn!(%error, "the index round failed, the next round tries again");
                }
                Err(error) => return Err(error),
            }
            tokio::time::sleep(self.interval).await;
        }
    }

    /// Reads the blocks up to the confirmed tip, and the accounts they write.
    pub async fn round(&mut self, shared: &Shared) -> Result<(), IndexError> {
        let tip: u64 = self
            .upstream
            .call("getSlot", json!([{"commitment": "confirmed"}]))
            .await?;
        shared.tip.store(tip, Ordering::Release);
        let mut changed = false;
        loop {
            let next = shared.read(Index::next_slot);
            if next > tip {
                break;
            }
            let end = tip.min(next + SLOTS_PER_STEP - 1);
            let slots: Vec<u64> = self
                .upstream
                .call("getBlocks", json!([next, end, {"commitment": "confirmed"}]))
                .await?;
            let upstream = &self.upstream;
            let written: Vec<Vec<Pubkey>> = futures::stream::iter(slots.iter().copied())
                .map(|slot| written_token_accounts(upstream, slot))
                .buffered(BLOCK_READS_AT_ONCE)
                .try_collect()
                .await?;
            let mut seen = HashSet::new();
            let accounts: Vec<Pubkey> = written
                .into_iter()
                .flatten()
                .filter(|account| seen.insert(*account))
                .collect();
            let states = read_states(upstream, &accounts, end).await?;
            let step_changed = shared.write(|index| {
                let mut step_changed = false;
                for (account, state) in states {
                    step_changed |= index.set(account, state);
                }
                index.next_slot = end + 1;
                step_changed
            });
            changed |= step_changed;
            tracing::debug!(
                blocks = slots.len(),
                accounts = accounts.len(),
                next_slot = end + 1,
                "index step"
            );
            if changed || self.last_save.elapsed() >= SAVE_INTERVAL {
                self.save(&shared.read(Index::snapshot)).await?;
                self.last_save = Instant::now();
                changed = false;
            }
        }
        if !shared.caught_up.swap(true, Ordering::AcqRel) {
            let (accounts, owners) = shared.read(|index| (index.len(), index.owners()));
            tracing::info!(
                slot = tip,
                accounts,
                owners,
                "the token index reached the tip"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{body::Bytes, extract::State, Router};

    use super::*;

    fn token_data(mint: Pubkey, owner: Pubkey, delegate: Option<Pubkey>) -> Vec<u8> {
        let mut data = vec![0u8; ACCOUNT_LEN];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(owner.as_ref());
        if let Some(delegate) = delegate {
            data[72] = 1;
            data[76..108].copy_from_slice(delegate.as_ref());
        }
        data[ACCOUNT_STATE_INDEX] = 1;
        data
    }

    #[test]
    fn token_accounts_parse_like_the_state_filter() {
        let (mint, owner, delegate) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let data = token_data(mint, owner, Some(delegate));
        assert_eq!(
            TokenAccount::parse(&data),
            Some(TokenAccount {
                mint,
                owner,
                delegate: Some(delegate)
            })
        );
        let mut uninitialized = data.clone();
        uninitialized[ACCOUNT_STATE_INDEX] = 0;
        assert_eq!(TokenAccount::parse(&uninitialized), None);
        let mut extended = data.clone();
        extended.extend([ACCOUNT_TYPE_ACCOUNT, 7, 0, 0, 0]);
        assert_eq!(TokenAccount::parse(&extended).unwrap().owner, owner);
        extended[ACCOUNT_LEN] = ACCOUNT_TYPE_MINT;
        assert_eq!(TokenAccount::parse(&extended), None);
        let mut multisig = data.clone();
        multisig.resize(MULTISIG_LEN, 0);
        multisig[ACCOUNT_LEN] = ACCOUNT_TYPE_ACCOUNT;
        assert_eq!(TokenAccount::parse(&multisig), None);
        assert_eq!(TokenAccount::parse(&data[..164]), None);
        let mut no_delegate = data;
        no_delegate[72] = 2;
        assert_eq!(TokenAccount::parse(&no_delegate).unwrap().delegate, None);
    }

    #[test]
    fn mints_unpack_like_token_2022() {
        let mut mint = vec![0u8; MINT_LEN];
        mint[45] = 1;
        assert!(mint_unpacks(&mint));
        let mut extended = mint.clone();
        extended.resize(ACCOUNT_LEN + 1, 0);
        extended[ACCOUNT_LEN] = ACCOUNT_TYPE_MINT;
        assert!(mint_unpacks(&extended));
        extended[ACCOUNT_LEN] = ACCOUNT_TYPE_ACCOUNT;
        assert!(!mint_unpacks(&extended));
        let mut padded = mint.clone();
        padded.resize(ACCOUNT_LEN, 0);
        assert!(!mint_unpacks(&padded));
        let mut uninitialized = mint.clone();
        uninitialized[45] = 0;
        assert!(!mint_unpacks(&uninitialized));
        let mut bad_tag = mint;
        bad_tag[0] = 2;
        assert!(!mint_unpacks(&bad_tag));
        assert!(!mint_unpacks(&[0u8; ACCOUNT_LEN]));
    }

    #[test]
    fn the_index_follows_owner_and_delegate_changes() {
        let mut index = Index::new("genesis".to_owned());
        let (account, owner, other, delegate) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let state = |owner, delegate| {
            Some(TokenAccount {
                mint: Pubkey::new_unique(),
                owner,
                delegate,
            })
        };
        assert!(index.set(account, state(owner, Some(delegate))));
        assert!(!index.set(account, state(owner, Some(delegate))));
        assert_eq!(index.by_owner(&owner), vec![account]);
        assert_eq!(index.by_delegate(&delegate), vec![account]);
        assert!(index.set(account, state(other, None)));
        assert!(index.by_owner(&owner).is_empty());
        assert!(index.by_delegate(&delegate).is_empty());
        assert_eq!(index.by_owner(&other), vec![account]);
        assert!(index.set(account, None));
        assert!(index.is_empty());
        assert_eq!(index.owners(), 0);

        let mut keys: Vec<Pubkey> = (0..5).map(|_| Pubkey::new_unique()).collect();
        for key in keys.iter().rev() {
            index.set(*key, state(owner, None));
        }
        keys.sort();
        assert_eq!(index.by_owner(&owner), keys);
        let copy = Index::from_snapshot(index.snapshot()).unwrap();
        assert_eq!(copy.by_owner(&owner), keys);
        assert_eq!(copy.next_slot(), index.next_slot());
    }

    /// A validator that knows a genesis hash and its first block, and holds
    /// one token block at slot 3.
    struct Fake {
        genesis_hash: &'static str,
        first_block: u64,
        tip: u64,
        accounts: std::sync::Mutex<HashMap<String, Vec<u8>>>,
        written: String,
    }

    async fn answer(State(fake): State<Arc<Fake>>, body: Bytes) -> String {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let params = &request["params"];
        let result = match request["method"].as_str().unwrap() {
            "getGenesisHash" => json!(fake.genesis_hash),
            "getFirstAvailableBlock" => json!(fake.first_block),
            "getSlot" => json!(fake.tip),
            "getBlocks" => json!((params[0].as_u64().unwrap()..=params[1].as_u64().unwrap())
                .filter(|slot| slot % 2 == 1)
                .collect::<Vec<_>>()),
            "getBlock" if params[0] == 3 => json!({"transactions": [{
                "transaction": {"accountKeys": [
                    {"pubkey": fake.written, "writable": true},
                    {"pubkey": TOKEN_PROGRAM.to_string(), "writable": false},
                ]},
                "meta": {"err": null},
            }]}),
            "getBlock" => json!({"transactions": []}),
            "getMultipleAccounts" => {
                let accounts = fake.accounts.lock().unwrap();
                let value: Vec<Value> = params[0]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| match accounts.get(key.as_str().unwrap()) {
                        Some(data) => json!({
                            "data": [BASE64_STANDARD.encode(data), "base64"],
                            "owner": TOKEN_PROGRAM.to_string(),
                        }),
                        None => Value::Null,
                    })
                    .collect();
                json!({"context": {"slot": fake.tip}, "value": value})
            }
            method => panic!("the fake has no `{method}`"),
        };
        json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string()
    }

    async fn fake_upstream(fake: Fake) -> (Upstream, Arc<Fake>) {
        let fake = Arc::new(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(answer).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (Upstream::new(&format!("http://{addr}")).unwrap(), fake)
    }

    fn scratch_file(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("token-index-{}-{name}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[tokio::test]
    async fn the_indexer_reads_blocks_and_keeps_its_place() {
        let (account, owner, genesis_account, genesis_owner) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let accounts = HashMap::from([
            (
                account.to_string(),
                token_data(Pubkey::new_unique(), owner, None),
            ),
            (
                genesis_account.to_string(),
                token_data(Pubkey::new_unique(), genesis_owner, None),
            ),
        ]);
        let (upstream, fake) = fake_upstream(Fake {
            genesis_hash: "genesis-a",
            first_block: 0,
            tip: 9,
            accounts: std::sync::Mutex::new(accounts),
            written: account.to_string(),
        })
        .await;
        let path = scratch_file("reads");
        let (mut indexer, index) = Indexer::open(
            upstream.clone(),
            path.clone(),
            Duration::from_millis(10),
            &[genesis_account],
        )
        .await
        .unwrap();
        assert_eq!(index.by_owner(&genesis_owner), vec![genesis_account]);
        let shared = Shared::new(index);
        assert_eq!(shared.ready(), Err(Behind(0)));
        indexer.round(&shared).await.unwrap();
        assert_eq!(shared.ready(), Ok(()));
        assert_eq!(shared.read(|index| index.by_owner(&owner)), vec![account]);
        assert_eq!(shared.read(Index::next_slot), 10);

        fake.accounts.lock().unwrap().remove(&account.to_string());
        let (_, index) = Indexer::open(upstream.clone(), path.clone(), Duration::ZERO, &[])
            .await
            .unwrap();
        assert_eq!(index.next_slot(), 10);
        assert_eq!(index.by_owner(&owner), vec![account]);
        let shared = Shared::new(index);
        indexer.round(&shared).await.unwrap();
        assert_eq!(shared.read(|index| index.by_owner(&owner)), vec![account]);
        let (mut indexer, index) = Indexer::open(upstream, path.clone(), Duration::ZERO, &[])
            .await
            .unwrap();
        let shared = Shared::new(index);
        let mut index = Index::new("genesis-a".to_owned());
        index.set(
            account,
            Some(TokenAccount {
                mint: Pubkey::new_unique(),
                owner,
                delegate: None,
            }),
        );
        *shared.index.write().unwrap() = index;
        indexer.round(&shared).await.unwrap();
        assert!(shared.read(|index| index.by_owner(&owner)).is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn the_indexer_refuses_a_gap_or_another_chain() {
        let fake = |genesis_hash, first_block| Fake {
            genesis_hash,
            first_block,
            tip: 9,
            accounts: std::sync::Mutex::default(),
            written: Pubkey::new_unique().to_string(),
        };
        let (pruned, _) = fake_upstream(fake("genesis-a", 5)).await;
        let path = scratch_file("refuses");
        let error = Indexer::open(pruned, path.clone(), Duration::ZERO, &[])
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(
            error,
            IndexError::PrunedLedger { first: 5, next: 0 }
        ));
        let (chain_a, _) = fake_upstream(fake("genesis-a", 0)).await;
        Indexer::open(chain_a, path.clone(), Duration::ZERO, &[])
            .await
            .unwrap();
        let (chain_b, _) = fake_upstream(fake("genesis-b", 0)).await;
        let error = Indexer::open(chain_b, path.clone(), Duration::ZERO, &[])
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(error, IndexError::WrongGenesis { .. }));
        std::fs::remove_file(path).unwrap();
    }
}
