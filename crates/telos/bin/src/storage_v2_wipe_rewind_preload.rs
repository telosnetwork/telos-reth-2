//! Fail-closed preload of authenticated storage-wipe reverts before a Storage V2 unwind.

use alloy_primitives::{keccak256, Address, B256, U256};
use clap::Args;
use reth_cli_runner::CliRunner;
use reth_db::{mdbx::DatabaseArguments, DatabaseEnv, DatabaseEnvKind};
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO},
    models::StorageSettings,
    tables,
    transaction::{DbTx, DbTxMut},
    Database,
};
use reth_node_telos::sidecar::{
    DatabaseTelosSidecarStore, TelosChainIdentity, TelosFinalizedCoverage, TelosSidecarState,
    TelosSidecarStore,
};
use reth_primitives_traits::StorageEntry;
use reth_stages_types::StageId;
use reth_telos_rpc_engine_api::structs::{TelosAccountStateTableRow, TelosAccountTableRow};
use serde::Serialize;
use std::{
    collections::{btree_map::Entry, BTreeMap},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const OUTPUT_SCHEMA: &str = "telos-reth-storage-v2-wipe-rewind-preload/v1";
const STORAGE_SETTINGS_KEY: &str = "storage_settings";
const MAX_SCAN_BLOCKS: u64 = 1_000_000;

/// Preloads authenticated pre-wipe slots as orphan hashed storage so the normal unwind can restore
/// destroyed accounts and prove the target state root. The command never changes block history,
/// trie tables, checkpoints, static files, or RocksDB.
#[derive(Debug, Args)]
pub(crate) struct TelosStorageV2WipeRewindPreloadCommand {
    /// Existing MDBX directory. A committed preload requires exclusive access.
    #[arg(long, value_name = "PATH")]
    database: PathBuf,

    /// Exact Telos chain ID committed by every accepted sidecar.
    #[arg(long)]
    chain_id: u64,

    /// Exact genesis hash committed by every accepted sidecar.
    #[arg(long)]
    genesis_hash: B256,

    /// Exact current canonical head number.
    #[arg(long)]
    expected_head_number: u64,

    /// Exact current canonical head hash.
    #[arg(long)]
    expected_head_hash: B256,

    /// Exact block that must remain after the subsequent standard unwind.
    #[arg(long)]
    unwind_target_number: u64,

    /// Exact canonical hash at the unwind target.
    #[arg(long)]
    unwind_target_hash: B256,

    /// Minimum accepted-sidecar finality coverage required before deriving repair values.
    #[arg(long)]
    minimum_finalized_block: u64,

    /// Exact number of removed storage rows expected in the scanned range.
    #[arg(long)]
    expected_removed_storage_rows: u64,

    /// Exact number of storage-wipe account transitions expected in the scanned range.
    #[arg(long)]
    expected_wipe_candidates: u64,

    /// Exact number of authenticated pre-wipe slots expected to be preloaded.
    #[arg(long)]
    expected_preload_slots: u64,

    /// Commit the preload. Without this flag every check runs read-only.
    #[arg(long)]
    confirm_preload_for_unwind: bool,
}

impl TelosStorageV2WipeRewindPreloadCommand {
    pub(crate) fn execute(self, runner: CliRunner) -> eyre::Result<()> {
        runner.run_blocking_until_ctrl_c(async move { self.preload() })
    }

    fn preload(self) -> eyre::Result<()> {
        self.validate_arguments()?;
        preflight_database_directory(&self.database)?;

        let kind =
            if self.confirm_preload_for_unwind { DatabaseEnvKind::RW } else { DatabaseEnvKind::RO };
        let arguments =
            DatabaseArguments::default().with_exclusive(Some(self.confirm_preload_for_unwind));
        let database = Arc::new(DatabaseEnv::open(&self.database, kind, arguments)?);
        let chain = TelosChainIdentity { chain_id: self.chain_id, genesis_hash: self.genesis_hash };
        let store = DatabaseTelosSidecarStore::new(Arc::clone(&database), chain);

        let database_before = observe_database(&database, &self)?;
        let scan = scan_authenticated_range(&database, &store, &self)?;
        validate_scan(&scan, &self)?;
        let slots_before = observe_slots(&database, &scan.preload_slots)?;
        validate_slots_absent(&slots_before)?;

        let (action, slots_after) = if self.confirm_preload_for_unwind {
            commit_preload(&database, &scan.preload_slots, &self)?;
            let slots_after = observe_slots(&database, &scan.preload_slots)?;
            validate_slots_preloaded(&slots_after, &scan.preload_slots)?;
            ("preloaded_for_unwind", slots_after)
        } else {
            ("dry_run", slots_before.clone())
        };

        let database_after = observe_database(&database, &self)?;
        if database_after != database_before {
            eyre::bail!("canonical indexes, metadata, or Finish checkpoint changed during preload");
        }

        write_json_line(
            io::stdout().lock(),
            &PreloadOutput {
                schema: OUTPUT_SCHEMA,
                action,
                database: std::fs::canonicalize(&self.database)?,
                chain,
                expected_head: NumberHash {
                    number: self.expected_head_number,
                    hash: self.expected_head_hash,
                },
                unwind_target: NumberHash {
                    number: self.unwind_target_number,
                    hash: self.unwind_target_hash,
                },
                database_observation: database_after,
                scan,
                slots_before,
                slots_after,
                next_required_action: if self.confirm_preload_for_unwind {
                    "run the standard full-pipeline unwind to unwind_target immediately"
                } else {
                    "rerun with --confirm-preload-for-unwind, then immediately run the standard full-pipeline unwind"
                },
            },
        )
    }

    fn validate_arguments(&self) -> eyre::Result<()> {
        if !matches!(self.chain_id, 40 | 41) {
            eyre::bail!("Telos repair only supports chain IDs 40 and 41");
        }
        for (label, value) in [
            ("genesis hash", self.genesis_hash),
            ("expected head hash", self.expected_head_hash),
            ("unwind target hash", self.unwind_target_hash),
        ] {
            if value == B256::ZERO {
                eyre::bail!("{label} must be nonzero");
            }
        }
        if self.unwind_target_number >= self.expected_head_number {
            eyre::bail!("unwind target must be below the expected head");
        }
        let blocks = self
            .expected_head_number
            .checked_sub(self.unwind_target_number)
            .ok_or_else(|| eyre::eyre!("repair range underflow"))?;
        if blocks == 0 || blocks > MAX_SCAN_BLOCKS {
            eyre::bail!("repair range contains {blocks} blocks, maximum is {MAX_SCAN_BLOCKS}");
        }
        if self.minimum_finalized_block < self.unwind_target_number {
            eyre::bail!("minimum finalized block must not precede the unwind target");
        }
        if self.expected_wipe_candidates == 0 || self.expected_preload_slots == 0 {
            eyre::bail!("expected wipe candidates and preload slots must both be nonzero");
        }
        if self.expected_preload_slots < self.expected_wipe_candidates {
            eyre::bail!("expected preload slots cannot be fewer than wipe candidates");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DatabaseObservation {
    storage_settings: StorageSettings,
    finish_stage_block: u64,
    expected_head_indexed_number: Option<u64>,
    unwind_target_indexed_number: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
struct AuthenticatedRangeScan {
    from_block: u64,
    to_block: u64,
    blocks_scanned: u64,
    finalized: TelosFinalizedCoverage,
    range_fully_finalized: bool,
    removed_storage_rows: u64,
    wipe_candidates: u64,
    preload_slots: Vec<AuthenticatedPreloadSlot>,
}

#[derive(Clone, Debug, Serialize)]
struct AuthenticatedPreloadSlot {
    wipe_block_number: u64,
    wipe_block_hash: B256,
    sidecar_digest: B256,
    address: Address,
    plain_key: B256,
    value_before_wipe: U256,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SlotObservation {
    address: Address,
    plain_key: B256,
    hashed_address: B256,
    hashed_key: B256,
    account_present: bool,
    storage_value: Option<U256>,
}

#[derive(Debug, Serialize)]
struct PreloadOutput {
    schema: &'static str,
    action: &'static str,
    database: PathBuf,
    chain: TelosChainIdentity,
    expected_head: NumberHash,
    unwind_target: NumberHash,
    database_observation: DatabaseObservation,
    scan: AuthenticatedRangeScan,
    slots_before: Vec<SlotObservation>,
    slots_after: Vec<SlotObservation>,
    next_required_action: &'static str,
}

#[derive(Debug, Serialize)]
struct NumberHash {
    number: u64,
    hash: B256,
}

fn observe_database(
    database: &Arc<DatabaseEnv>,
    command: &TelosStorageV2WipeRewindPreloadCommand,
) -> eyre::Result<DatabaseObservation> {
    let transaction = database.tx()?;
    let storage_settings = read_storage_settings(&transaction)?;
    if storage_settings != StorageSettings::v2() {
        eyre::bail!("database is not Storage V2: {storage_settings:?}");
    }
    let finish_stage_block = transaction
        .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
        .ok_or_else(|| eyre::eyre!("database has no Finish stage checkpoint"))?
        .block_number;
    let observation = DatabaseObservation {
        storage_settings,
        finish_stage_block,
        expected_head_indexed_number: transaction
            .get::<tables::HeaderNumbers>(command.expected_head_hash)?,
        unwind_target_indexed_number: transaction
            .get::<tables::HeaderNumbers>(command.unwind_target_hash)?,
    };
    transaction.commit()?;

    if observation.finish_stage_block != command.expected_head_number {
        eyre::bail!(
            "Finish stage is {}, expected {}; database changed or the wrong database was selected",
            observation.finish_stage_block,
            command.expected_head_number
        );
    }
    if observation.expected_head_indexed_number != Some(command.expected_head_number) {
        eyre::bail!("expected head hash is not indexed at the expected head number");
    }
    if observation.unwind_target_indexed_number != Some(command.unwind_target_number) {
        eyre::bail!("unwind target hash is not indexed at the expected target number");
    }
    Ok(observation)
}

fn scan_authenticated_range(
    database: &Arc<DatabaseEnv>,
    store: &DatabaseTelosSidecarStore<DatabaseEnv>,
    command: &TelosStorageV2WipeRewindPreloadCommand,
) -> eyre::Result<AuthenticatedRangeScan> {
    let finalized = store
        .finalized_coverage()?
        .ok_or_else(|| eyre::eyre!("sidecar store has no finalized coverage marker"))?;
    if finalized.block_number < command.minimum_finalized_block {
        eyre::bail!(
            "finalized sidecar coverage ends at {}, below required minimum {}",
            finalized.block_number,
            command.minimum_finalized_block
        );
    }

    let from_block = command
        .unwind_target_number
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("unwind target overflows"))?;
    let to_block = command.expected_head_number;
    let transaction = database.tx()?;
    let mut previous_hash = command.unwind_target_hash;
    let mut removed_storage_rows = 0u64;
    let mut wipe_candidates = 0u64;
    let mut preload_by_key = BTreeMap::<(Address, B256), AuthenticatedPreloadSlot>::new();
    let mut account_occurrences = BTreeMap::<Address, u64>::new();
    let mut storage_occurrences = BTreeMap::<(Address, B256), u64>::new();

    for block_number in from_block..=to_block {
        let records = store.get_records_by_number(block_number)?;
        if records.len() != 1 {
            eyre::bail!(
                "block {block_number} has {} sidecar records, expected exactly one",
                records.len()
            );
        }
        let record = &records[0];
        if record.state() != TelosSidecarState::Accepted {
            eyre::bail!("block {block_number} sidecar is not accepted");
        }
        let sidecar = record.sidecar();
        let envelope = sidecar.envelope();
        if envelope.block_number != block_number {
            eyre::bail!(
                "sidecar block number {} differs from index height {block_number}",
                envelope.block_number
            );
        }
        if envelope.parent_hash != previous_hash {
            eyre::bail!(
                "sidecar parent continuity failed at block {block_number}: got {}, expected {}",
                envelope.parent_hash,
                previous_hash
            );
        }
        if transaction.get::<tables::HeaderNumbers>(envelope.block_hash)? != Some(block_number) {
            eyre::bail!("sidecar hash at block {block_number} is not canonically indexed");
        }
        previous_hash = envelope.block_hash;

        let account_rows = envelope
            .extra_fields
            .statediffs_account
            .as_ref()
            .ok_or_else(|| eyre::eyre!("block {block_number} has no account state diffs"))?;
        let storage_rows = envelope
            .extra_fields
            .statediffs_accountstate
            .as_ref()
            .ok_or_else(|| eyre::eyre!("block {block_number} has no storage state diffs"))?;

        for account in account_rows {
            *account_occurrences.entry(account.address).or_default() += 1;
        }
        for row in storage_rows {
            let plain_key = B256::from(row.key.to_be_bytes());
            *storage_occurrences.entry((row.address, plain_key)).or_default() += 1;
            if row.removed {
                removed_storage_rows += 1;
            }
        }

        for account in account_rows {
            let account_storage = storage_rows
                .iter()
                .filter(|row| row.address == account.address)
                .collect::<Vec<_>>();
            if !is_storage_wipe_candidate(account, &account_storage) {
                continue;
            }
            if block_number > finalized.block_number {
                eyre::bail!(
                    "storage wipe candidate at block {block_number} is above finalized coverage {}",
                    finalized.block_number
                );
            }
            wipe_candidates += 1;
            for row in account_storage {
                let plain_key = B256::from(row.key.to_be_bytes());
                if row.value.is_zero() {
                    eyre::bail!(
                        "storage wipe candidate at block {block_number} has a zero pre-wipe value"
                    );
                }
                let slot = AuthenticatedPreloadSlot {
                    wipe_block_number: block_number,
                    wipe_block_hash: envelope.block_hash,
                    sidecar_digest: sidecar.digest(),
                    address: row.address,
                    plain_key,
                    value_before_wipe: row.value,
                };
                match preload_by_key.entry((row.address, plain_key)) {
                    Entry::Vacant(entry) => {
                        entry.insert(slot);
                    }
                    Entry::Occupied(_) => eyre::bail!(
                        "repair range contains repeated wipe data for address {} slot {}",
                        row.address,
                        plain_key
                    ),
                }
            }
        }
    }
    transaction.commit()?;

    if previous_hash != command.expected_head_hash {
        eyre::bail!("accepted sidecar chain does not end at the exact expected head hash");
    }
    for ((address, key), _) in &preload_by_key {
        if account_occurrences.get(address).copied() != Some(1) {
            eyre::bail!(
                "wipe address {address} has another account transition in the unwind range"
            );
        }
        if storage_occurrences.get(&(*address, *key)).copied() != Some(1) {
            eyre::bail!(
                "wipe address {address} slot {key} has another storage transition in the unwind range"
            );
        }
    }

    Ok(AuthenticatedRangeScan {
        from_block,
        to_block,
        blocks_scanned: to_block - from_block + 1,
        finalized,
        range_fully_finalized: finalized.block_number >= to_block,
        removed_storage_rows,
        wipe_candidates,
        preload_slots: preload_by_key.into_values().collect(),
    })
}

fn validate_scan(
    scan: &AuthenticatedRangeScan,
    command: &TelosStorageV2WipeRewindPreloadCommand,
) -> eyre::Result<()> {
    if scan.removed_storage_rows != command.expected_removed_storage_rows {
        eyre::bail!(
            "found {} removed storage rows, expected {}",
            scan.removed_storage_rows,
            command.expected_removed_storage_rows
        );
    }
    if scan.wipe_candidates != command.expected_wipe_candidates {
        eyre::bail!(
            "found {} wipe candidates, expected {}",
            scan.wipe_candidates,
            command.expected_wipe_candidates
        );
    }
    if scan.preload_slots.len() as u64 != command.expected_preload_slots {
        eyre::bail!(
            "found {} preload slots, expected {}",
            scan.preload_slots.len(),
            command.expected_preload_slots
        );
    }
    Ok(())
}

fn observe_slots(
    database: &Arc<DatabaseEnv>,
    slots: &[AuthenticatedPreloadSlot],
) -> eyre::Result<Vec<SlotObservation>> {
    let transaction = database.tx()?;
    let mut accounts = transaction.cursor_read::<tables::HashedAccounts>()?;
    let mut storage = transaction.cursor_dup_read::<tables::HashedStorages>()?;
    let mut observations = Vec::with_capacity(slots.len());
    for slot in slots {
        let hashed_address = keccak256(slot.address);
        let hashed_key = keccak256(slot.plain_key);
        let account_present = accounts.seek_exact(hashed_address)?.is_some();
        let storage_value = storage
            .seek_by_key_subkey(hashed_address, hashed_key)?
            .filter(|entry| entry.key == hashed_key)
            .map(|entry| entry.value);
        observations.push(SlotObservation {
            address: slot.address,
            plain_key: slot.plain_key,
            hashed_address,
            hashed_key,
            account_present,
            storage_value,
        });
    }
    drop(accounts);
    drop(storage);
    transaction.commit()?;
    Ok(observations)
}

fn validate_slots_absent(observations: &[SlotObservation]) -> eyre::Result<()> {
    for observation in observations {
        if observation.account_present {
            eyre::bail!(
                "wipe address {} is present at the current head; preload would change live state",
                observation.address
            );
        }
        if observation.storage_value.is_some() {
            eyre::bail!(
                "wipe address {} slot {} already exists in hashed storage",
                observation.address,
                observation.plain_key
            );
        }
    }
    Ok(())
}

fn validate_slots_preloaded(
    observations: &[SlotObservation],
    expected: &[AuthenticatedPreloadSlot],
) -> eyre::Result<()> {
    if observations.len() != expected.len() {
        eyre::bail!("observed {} preloaded slots, expected {}", observations.len(), expected.len());
    }
    for (observation, expected) in observations.iter().zip(expected) {
        if observation.address != expected.address || observation.plain_key != expected.plain_key {
            eyre::bail!("preloaded slot identity differs from authenticated sidecar data");
        }
        if observation.account_present {
            eyre::bail!("wipe address became present while preloading storage");
        }
        if observation.storage_value != Some(expected.value_before_wipe) {
            eyre::bail!(
                "persisted pre-wipe value for address {} slot {} differs from authenticated sidecar value",
                observation.address,
                observation.plain_key
            );
        }
    }
    Ok(())
}

fn commit_preload(
    database: &Arc<DatabaseEnv>,
    slots: &[AuthenticatedPreloadSlot],
    command: &TelosStorageV2WipeRewindPreloadCommand,
) -> eyre::Result<()> {
    let transaction = database.tx_mut()?;
    if read_storage_settings(&transaction)? != StorageSettings::v2() {
        eyre::bail!("storage settings changed before commit");
    }
    let finish = transaction
        .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
        .ok_or_else(|| eyre::eyre!("database has no Finish stage checkpoint"))?;
    if finish.block_number != command.expected_head_number ||
        transaction.get::<tables::HeaderNumbers>(command.expected_head_hash)? !=
            Some(command.expected_head_number) ||
        transaction.get::<tables::HeaderNumbers>(command.unwind_target_hash)? !=
            Some(command.unwind_target_number)
    {
        eyre::bail!("database head or unwind target changed before commit");
    }

    let mut accounts = transaction.cursor_read::<tables::HashedAccounts>()?;
    let mut storage = transaction.cursor_dup_write::<tables::HashedStorages>()?;
    for slot in slots {
        let hashed_address = keccak256(slot.address);
        let hashed_key = keccak256(slot.plain_key);
        if accounts.seek_exact(hashed_address)?.is_some() {
            eyre::bail!("wipe address became present before commit");
        }
        if storage
            .seek_by_key_subkey(hashed_address, hashed_key)?
            .is_some_and(|entry| entry.key == hashed_key)
        {
            eyre::bail!("wipe slot became present before commit");
        }
        storage.upsert(
            hashed_address,
            &StorageEntry { key: hashed_key, value: slot.value_before_wipe },
        )?;
    }
    drop(accounts);
    drop(storage);
    transaction.commit()?;
    Ok(())
}

fn read_storage_settings<TX: DbTx>(transaction: &TX) -> eyre::Result<StorageSettings> {
    let bytes = transaction
        .get::<tables::Metadata>(STORAGE_SETTINGS_KEY.to_string())?
        .ok_or_else(|| eyre::eyre!("database has no persisted storage settings"))?;
    serde_json::from_slice(&bytes).map_err(Into::into)
}

fn is_storage_wipe_candidate(
    account: &TelosAccountTableRow,
    storage: &[&TelosAccountStateTableRow],
) -> bool {
    !account.removed &&
        account.balance == U256::ZERO &&
        account.nonce == 0 &&
        account.code.is_empty() &&
        !storage.is_empty() &&
        storage.iter().all(|row| row.removed)
}

fn preflight_database_directory(path: &Path) -> eyre::Result<()> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        eyre::eyre!("failed to inspect MDBX directory {}: {error}", path.display())
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        eyre::bail!(
            "MDBX path must be an existing real directory, not a symlink or non-directory: {}",
            path.display()
        );
    }
    let data_file = path.join("mdbx.dat");
    let data_metadata = std::fs::symlink_metadata(&data_file).map_err(|error| {
        eyre::eyre!("failed to inspect MDBX data file {}: {error}", data_file.display())
    })?;
    if data_metadata.file_type().is_symlink() || !data_metadata.is_file() {
        eyre::bail!("MDBX data file must be a real regular file: {}", data_file.display());
    }

    // MDBX creates its lock file when opening a copied database. If one already exists, reject
    // symlinks and non-files before handing the path to MDBX.
    let lock_file = path.join("mdbx.lck");
    match std::fs::symlink_metadata(&lock_file) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            eyre::bail!("MDBX lock file must be a real regular file: {}", lock_file.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(eyre::eyre!(
                "failed to inspect MDBX lock file {}: {error}",
                lock_file.display()
            ));
        }
    }
    Ok(())
}

fn write_json_line(mut writer: impl Write, output: &impl Serialize) -> eyre::Result<()> {
    serde_json::to_writer(&mut writer, output)?;
    writeln!(writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;

    fn command() -> TelosStorageV2WipeRewindPreloadCommand {
        TelosStorageV2WipeRewindPreloadCommand {
            database: PathBuf::from("/unused"),
            chain_id: 40,
            genesis_hash: B256::repeat_byte(0x11),
            expected_head_number: 100,
            expected_head_hash: B256::repeat_byte(0x22),
            unwind_target_number: 90,
            unwind_target_hash: B256::repeat_byte(0x33),
            minimum_finalized_block: 99,
            expected_removed_storage_rows: 3,
            expected_wipe_candidates: 2,
            expected_preload_slots: 2,
            confirm_preload_for_unwind: false,
        }
    }

    fn destroyed_account_row(address: Address) -> TelosAccountTableRow {
        TelosAccountTableRow {
            removed: false,
            address,
            account: String::new(),
            nonce: 0,
            code: Bytes::new(),
            balance: U256::ZERO,
        }
    }

    #[test]
    fn validates_exact_bounded_arguments() {
        command().validate_arguments().unwrap();
        let mut invalid = command();
        invalid.expected_head_number = invalid.unwind_target_number;
        assert!(invalid.validate_arguments().is_err());
        let mut invalid = command();
        invalid.expected_preload_slots = 1;
        assert!(invalid.validate_arguments().is_err());
    }

    #[test]
    fn classifies_only_empty_account_with_removed_storage() {
        let address = Address::repeat_byte(0x44);
        let removed = TelosAccountStateTableRow {
            removed: true,
            address,
            key: U256::ZERO,
            value: U256::from(7),
        };
        assert!(is_storage_wipe_candidate(&destroyed_account_row(address), &[&removed]));

        let mut retained = removed.clone();
        retained.removed = false;
        assert!(!is_storage_wipe_candidate(&destroyed_account_row(address), &[&retained]));
        assert!(!is_storage_wipe_candidate(&destroyed_account_row(address), &[]));
    }

    #[test]
    fn validates_before_and_after_slot_observations() {
        let expected = AuthenticatedPreloadSlot {
            wipe_block_number: 91,
            wipe_block_hash: B256::repeat_byte(0x22),
            sidecar_digest: B256::repeat_byte(0x33),
            address: Address::repeat_byte(0x55),
            plain_key: B256::ZERO,
            value_before_wipe: U256::from(9),
        };
        let absent = SlotObservation {
            address: expected.address,
            plain_key: expected.plain_key,
            hashed_address: B256::repeat_byte(0x66),
            hashed_key: B256::repeat_byte(0x77),
            account_present: false,
            storage_value: None,
        };
        validate_slots_absent(std::slice::from_ref(&absent)).unwrap();
        assert!(validate_slots_preloaded(
            std::slice::from_ref(&absent),
            std::slice::from_ref(&expected)
        )
        .is_err());

        let present = SlotObservation { storage_value: Some(U256::from(9)), ..absent };
        assert!(validate_slots_absent(std::slice::from_ref(&present)).is_err());
        validate_slots_preloaded(std::slice::from_ref(&present), std::slice::from_ref(&expected))
            .unwrap();

        let wrong_value = SlotObservation { storage_value: Some(U256::from(8)), ..present };
        assert!(validate_slots_preloaded(
            std::slice::from_ref(&wrong_value),
            std::slice::from_ref(&expected)
        )
        .is_err());
    }

    #[test]
    fn preflight_allows_mdbx_to_create_a_missing_lock_file() {
        let directory = tempfile::tempdir().unwrap();
        assert!(preflight_database_directory(directory.path()).is_err());

        std::fs::write(directory.path().join("mdbx.dat"), []).unwrap();
        preflight_database_directory(directory.path()).unwrap();
    }
}
