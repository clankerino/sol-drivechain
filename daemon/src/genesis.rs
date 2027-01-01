//! The primordial accounts of a new chain: the vault, the treasury, the
//! bridge config, the block record, the oracle, and the DEX accounts.

use std::collections::BTreeMap;

use base64::Engine as _;
use solana_sdk::pubkey::Pubkey;

use crate::bridge::{self, Config};

/// What the genesis of a new chain sets.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub program_id: Pubkey,
    /// The whole supply of the chain. The vault holds every lamport of it
    /// that no deposit credited.
    pub supply_lamports: u64,
    /// The key that seals a bundle and marks it paid.
    pub oracle: Pubkey,
    /// The lamports that the oracle gets to pay its tx fees.
    pub oracle_lamports: u64,
    /// The spendable lamports that `solana-genesis` adds beside these
    /// accounts and that no deposit backs: the identity, the vote and stake
    /// accounts, and the faucet.
    pub float_lamports: u64,
    /// The eCash blocks that the credits must pass above a commitment without
    /// a pair before the BMM cursor skips it.
    pub bmm_skip_blocks: u64,
    pub lamports_per_byte_year: u64,
    /// The eCash tip when the chain starts. BMM settles from this height,
    /// and a new chain counts the deposits up to it as credited.
    pub ecash_start_height: u64,
    /// D, the eCash confirmations before a credit.
    pub deposit_confirmations: u64,
    /// A BMM checkpoint at eCash height H counts only when its bank credited
    /// every deposit through H minus this lag.
    pub deposit_lag: u64,
}

/// One account of the primordial accounts file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub pubkey: Pubkey,
    pub lamports: u64,
    pub owner: Pubkey,
    pub data: Vec<u8>,
    pub executable: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum GenesisError {
    #[error("D must be at least one eCash confirmation")]
    NoConfirmations,
    #[error("the rent of a {0} byte account overflows a u64")]
    RentOverflow(usize),
    #[error("line {0} of the DEX accounts file is not in the form that the genesis reads")]
    BadAccountsFile(usize),
    #[error("the float overflows a u64")]
    FloatOverflow,
}

/// The token program. A token account of 165 bytes can close, so its
/// lamports are spendable.
const TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_ACCOUNT_LEN: usize = 165;

/// The accounts that the genesis writes, one per pubkey. `extra` holds the
/// DEX accounts.
pub fn accounts(params: &Params, extra: &[Account]) -> Result<Vec<Account>, GenesisError> {
    if params.deposit_confirmations == 0 {
        return Err(GenesisError::NoConfirmations);
    }
    let rent = |len: usize| {
        bridge::rent_exempt_lamports(len, params.lamports_per_byte_year)
            .ok_or(GenesisError::RentOverflow(len))
    };
    let program_id = &params.program_id;
    let (config_key, config_bump) = bridge::config_pda(program_id);
    let (vault_key, vault_bump) = bridge::vault_pda(program_id);
    let (treasury_key, treasury_bump) = bridge::treasury_pda(program_id);

    let mut config = Config {
        oracle: params.oracle,
        deposit_high_water: 0,
        pegged_lamports: 0,
        withdrawal_count: 0,
        bmm_next_height: params.ecash_start_height,
        bmm_paid_total: 0,
        deposit_confirmations: params.deposit_confirmations,
        deposit_lag: params.deposit_lag,
        credited_height: params.ecash_start_height,
        credited_block: [0u8; 32],
        credit_index: 0,
        credit_part_block: [0u8; 32],
        stranded_lamports: 0,
        bump: config_bump,
        vault_bump,
        treasury_bump,
        vault_supply: params.supply_lamports,
        float_lamports: params
            .float_lamports
            .checked_add(params.oracle_lamports)
            .ok_or(GenesisError::FloatOverflow)?,
        paid_through: 0,
        bundled_through: 0,
        bundle_sealed_height: 0,
        bmm_skip_blocks: params.bmm_skip_blocks,
        bmm_next_since_slot: 0,
        bundle_m6id: [0u8; 32],
    };
    let mut accounts: BTreeMap<Pubkey, Account> = BTreeMap::new();
    let mut put = |pubkey: Pubkey, lamports: u64, owner: Pubkey, data: Vec<u8>| {
        accounts.insert(
            pubkey,
            Account {
                pubkey,
                lamports,
                owner,
                data,
                executable: false,
            },
        );
    };
    put(
        params.oracle,
        params.oracle_lamports,
        bridge::SYSTEM_PROGRAM_ID,
        Vec::new(),
    );
    put(
        vault_key,
        params.supply_lamports,
        bridge::SYSTEM_PROGRAM_ID,
        Vec::new(),
    );
    // Every fee goes to the treasury, and the runtime burns a fee that would
    // leave it below the rent reserve. So it starts at exactly the reserve.
    put(
        treasury_key,
        rent(0)?,
        bridge::SYSTEM_PROGRAM_ID,
        Vec::new(),
    );
    put(
        bridge::BMM_BLOCKS_ID,
        rent(bridge::BLOCK_RECORD_LEN)?,
        bridge::SYSVAR_OWNER_ID,
        vec![0u8; bridge::BLOCK_RECORD_LEN],
    );

    for account in extra {
        if account.owner == TOKEN_PROGRAM_ID && account.data.len() == TOKEN_ACCOUNT_LEN {
            config.float_lamports = config
                .float_lamports
                .checked_add(account.lamports)
                .ok_or(GenesisError::FloatOverflow)?;
        }
        accounts.insert(account.pubkey, account.clone());
    }

    let data = config.encode();
    accounts.insert(
        config_key,
        Account {
            pubkey: config_key,
            lamports: rent(data.len())?,
            owner: *program_id,
            data,
            executable: false,
        },
    );
    Ok(accounts.into_values().collect())
}

/// Reads a `--primordial-accounts-file` body of the form that [`yaml`] and
/// `fetch-dex-programs.sh` write.
pub fn parse_yaml(text: &str) -> Result<Vec<Account>, GenesisError> {
    let mut accounts = Vec::new();
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty());
    while let Some((at, line)) = lines.next() {
        let bad = || GenesisError::BadAccountsFile(at + 1);
        let pubkey: Pubkey = line
            .strip_suffix(':')
            .filter(|key| !key.starts_with(' '))
            .and_then(|key| key.parse().ok())
            .ok_or_else(bad)?;
        let mut field = |name: &str| -> Result<String, GenesisError> {
            let (at, line) = lines.next().ok_or_else(bad)?;
            line.strip_prefix(&format!("  {name}: "))
                .map(str::to_owned)
                .ok_or(GenesisError::BadAccountsFile(at + 1))
        };
        let lamports = field("balance")?.parse().map_err(|_| bad())?;
        let owner = field("owner")?.parse().map_err(|_| bad())?;
        let data = field("data")?;
        let data = data
            .strip_prefix('"')
            .and_then(|data| data.strip_suffix('"'))
            .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
            .ok_or_else(bad)?;
        let executable = match field("executable")?.as_str() {
            "false" => false,
            "true" => true,
            _ => return Err(bad()),
        };
        accounts.push(Account {
            pubkey,
            lamports,
            owner,
            data,
            executable,
        });
    }
    Ok(accounts)
}

/// The `--primordial-accounts-file` body that `solana-genesis` reads.
pub fn yaml(accounts: &[Account]) -> String {
    accounts
        .iter()
        .map(|account| {
            format!(
                "{}:\n  balance: {}\n  owner: {}\n  data: \"{}\"\n  executable: {}\n",
                account.pubkey,
                account.lamports,
                account.owner,
                base64::engine::general_purpose::STANDARD.encode(&account.data),
                account.executable
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUPPLY: u64 = 21_000_000 * 1_000_000_000;

    fn params() -> Params {
        Params {
            program_id: Pubkey::new_from_array([3u8; 32]),
            supply_lamports: SUPPLY,
            oracle: Pubkey::new_from_array([4u8; 32]),
            oracle_lamports: 1_000_000,
            float_lamports: 120_000,
            bmm_skip_blocks: 6,
            lamports_per_byte_year: 4,
            ecash_start_height: 500,
            deposit_confirmations: 6,
            deposit_lag: 100,
        }
    }

    fn find(accounts: &[Account], pubkey: &Pubkey) -> Account {
        accounts
            .iter()
            .find(|account| &account.pubkey == pubkey)
            .cloned()
            .expect("the genesis holds the account")
    }

    fn config_of(accounts: &[Account]) -> Config {
        Config::decode(&find(accounts, &bridge::config_pda(&params().program_id).0).data).unwrap()
    }

    #[test]
    fn a_new_chain_holds_the_supply_in_the_vault_and_starts_at_the_tip() {
        let accounts = accounts(&params(), &[]).unwrap();
        let program_id = params().program_id;
        assert_eq!(
            find(&accounts, &bridge::vault_pda(&program_id).0).lamports,
            SUPPLY
        );
        assert_eq!(
            find(&accounts, &bridge::treasury_pda(&program_id).0).lamports,
            512
        );
        let config = config_of(&accounts);
        assert_eq!(config.oracle, params().oracle);
        assert_eq!(config.bmm_next_height, 500);
        assert_eq!(config.credited_height, 500);
        assert_eq!(config.credited_block, [0u8; 32]);
        assert_eq!(config.deposit_confirmations, 6);
        assert_eq!(config.deposit_lag, 100);
        assert_eq!(config.bump, bridge::config_pda(&program_id).1);
        assert_eq!(config.vault_bump, bridge::vault_pda(&program_id).1);
        assert_eq!(config.treasury_bump, bridge::treasury_pda(&program_id).1);
    }

    #[test]
    fn the_config_and_the_block_record_are_rent_exempt_at_their_size() {
        let accounts = accounts(&params(), &[]).unwrap();
        let config = find(&accounts, &bridge::config_pda(&params().program_id).0);
        assert_eq!(config.data.len(), Config::LEN);
        assert_eq!(config.lamports, (128 + 275) * 4);
        assert_eq!(config.owner, params().program_id);
        let record = find(&accounts, &bridge::BMM_BLOCKS_ID);
        assert_eq!(record.data, vec![0u8; bridge::BLOCK_RECORD_LEN]);
        assert_eq!(record.lamports, (128 + 229_376) * 4);
        assert_eq!(record.owner, bridge::SYSVAR_OWNER_ID);
    }

    #[test]
    fn d_of_zero_fails() {
        let mut zero = params();
        zero.deposit_confirmations = 0;
        assert!(matches!(
            accounts(&zero, &[]),
            Err(GenesisError::NoConfirmations)
        ));
    }

    #[test]
    fn a_new_chain_counts_the_oracle_and_the_bootstrap_lamports_as_float() {
        let config = config_of(&accounts(&params(), &[]).unwrap());
        assert_eq!(config.vault_supply, SUPPLY);
        assert_eq!(config.float_lamports, 1_000_000 + 120_000);
    }

    fn a_token_account(byte: u8, lamports: u64, len: usize) -> Account {
        Account {
            pubkey: Pubkey::new_from_array([byte; 32]),
            lamports,
            owner: TOKEN_PROGRAM_ID,
            data: vec![0u8; len],
            executable: false,
        }
    }

    #[test]
    fn a_dex_token_account_adds_float_and_a_mint_does_not() {
        let extra = [
            a_token_account(20, 2_344, 165),
            a_token_account(21, 10_000, 82),
        ];
        let accounts = accounts(&params(), &extra).unwrap();
        assert_eq!(find(&accounts, &extra[0].pubkey).lamports, 2_344);
        assert_eq!(find(&accounts, &extra[1].pubkey).lamports, 10_000);
        assert_eq!(
            config_of(&accounts).float_lamports,
            1_000_000 + 120_000 + 2_344
        );
    }

    #[test]
    fn the_yaml_reads_back() {
        let written = [
            a_token_account(20, 2_344, 165),
            Account {
                pubkey: Pubkey::new_from_array([2u8; 32]),
                lamports: 21,
                owner: bridge::SYSVAR_OWNER_ID,
                data: Vec::new(),
                executable: false,
            },
        ];
        assert_eq!(parse_yaml(&yaml(&written)).unwrap(), written);
        assert!(matches!(
            parse_yaml("abc:\n  balance: 1\n"),
            Err(GenesisError::BadAccountsFile(1))
        ));
        let mut program = written[..1].to_vec();
        program[0].executable = true;
        assert_eq!(parse_yaml(&yaml(&program)).unwrap(), program);
        let odd = yaml(&written[..1]).replace("executable: false", "executable: maybe");
        assert!(parse_yaml(&odd).is_err());
    }

    #[test]
    fn the_yaml_names_each_account_with_base64_data() {
        let yaml = yaml(&[Account {
            pubkey: Pubkey::new_from_array([2u8; 32]),
            lamports: 21,
            owner: bridge::SYSVAR_OWNER_ID,
            data: vec![0, 0, 0],
            executable: false,
        }]);
        assert!(yaml.starts_with(&format!("{}:\n", Pubkey::new_from_array([2u8; 32]))));
        assert!(yaml.contains("  balance: 21\n"));
        assert!(yaml.contains("  owner: Sysvar1111111111111111111111111111111111111\n"));
        assert!(yaml.contains("  data: \"AAAA\"\n"));
        assert!(yaml.contains("  executable: false\n"));
    }
}
