//! Fail-closed offline rewind for accepted Telos sidecars after a canonical database unwind.

use alloy_primitives::{keccak256, B256};
use clap::Args;
use reth_cli_runner::CliRunner;
use reth_db::{mdbx::DatabaseArguments, DatabaseEnv, DatabaseEnvKind};
use reth_db_api::{
    cursor::DbCursorRO,
    tables,
    transaction::{DbTx, DbTxMut},
    Database,
};
use reth_node_telos::sidecar::{
    decode_stored_sidecar_record, TelosChainIdentity, TelosExecutionSidecars,
    TelosExecutionSidecarsByNumberHash, TelosExecutionSidecarsByParentHash,
    TelosSidecarFinalizedCoverage, TelosSidecarNumberHashKey, TelosSidecarParentHashKey,
    TelosSidecarState,
};
use reth_stages_types::StageId;
use serde::Serialize;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const OUTPUT_SCHEMA: &str = "telos-reth-sidecar-unwind/v1";
const MAXIMUM_TAIL_RECORDS: u64 = 10_000;

/// Atomically removes one exact accepted sidecar tail and rewinds finalized coverage after an
/// independently validated canonical database unwind.
#[derive(Debug, Args)]
pub(crate) struct TelosSidecarUnwindCommand {
    /// Existing MDBX directory. The command always requires exclusive access.
    #[arg(long, value_name = "PATH")]
    database: PathBuf,

    /// Exact Telos chain ID committed by every sidecar.
    #[arg(long)]
    chain_id: u64,

    /// Exact genesis hash committed by every sidecar.
    #[arg(long)]
    genesis_hash: B256,

    /// Exact finalized-coverage number expected before the rewind.
    #[arg(long)]
    expected_finalized_number: u64,

    /// Exact finalized-coverage hash expected before the rewind.
    #[arg(long)]
    expected_finalized_hash: B256,

    /// Exact canonical block number already retained by the standard database unwind.
    #[arg(long)]
    unwind_target_number: u64,

    /// Exact canonical hash already retained by the standard database unwind.
    #[arg(long)]
    unwind_target_hash: B256,

    /// Exact highest sidecar number expected in the accepted tail.
    #[arg(long)]
    expected_last_sidecar_number: u64,

    /// Exact highest sidecar hash expected in the accepted tail.
    #[arg(long)]
    expected_last_sidecar_hash: B256,

    /// Exact number of accepted sidecars that must be removed.
    #[arg(long)]
    expected_tail_records: u64,

    /// Perform the atomic accepted-tail removal and marker rewind. Without this flag, every check
    /// is read-only.
    #[arg(long)]
    confirm_unwind_accepted_tail: bool,
}

impl TelosSidecarUnwindCommand {
    /// Runs the exclusive offline check or rewind operation.
    pub(crate) fn execute(self, runner: CliRunner) -> eyre::Result<()> {
        runner.run_blocking_until_ctrl_c(async move { self.unwind() })
    }

    fn unwind(self) -> eyre::Result<()> {
        self.validate_arguments()?;
        preflight_database_directory(&self.database)?;

        let kind = if self.confirm_unwind_accepted_tail {
            DatabaseEnvKind::RW
        } else {
            DatabaseEnvKind::RO
        };
        let arguments = DatabaseArguments::default().with_exclusive(Some(true));
        let database = Arc::new(DatabaseEnv::open(&self.database, kind, arguments)?);
        let chain = TelosChainIdentity { chain_id: self.chain_id, genesis_hash: self.genesis_hash };

        let before = observe_database(&database, chain, &self)?;
        validate_before(&self, &before)?;

        let (action, removed_records, after) = if self.confirm_unwind_accepted_tail {
            commit_unwind(&database, chain, &self, &before)?;
            let after = observe_database(&database, chain, &self)?;
            validate_after(&self, &before, &after)?;
            ("unwound_accepted_tail", self.expected_tail_records, after)
        } else {
            ("dry_run", 0, before.clone())
        };

        let output = SidecarUnwindOutput {
            schema: OUTPUT_SCHEMA,
            action,
            database: std::fs::canonicalize(&self.database)?,
            chain,
            expected_finalized: NumberHash {
                number: self.expected_finalized_number,
                hash: self.expected_finalized_hash,
            },
            unwind_target: NumberHash {
                number: self.unwind_target_number,
                hash: self.unwind_target_hash,
            },
            expected_last_sidecar: NumberHash {
                number: self.expected_last_sidecar_number,
                hash: self.expected_last_sidecar_hash,
            },
            expected_tail_records: self.expected_tail_records,
            removed_records,
            before,
            after,
        };
        write_json_line(io::stdout().lock(), &output)
    }

    fn validate_arguments(&self) -> eyre::Result<()> {
        if !matches!(self.chain_id, 40 | 41) {
            eyre::bail!("Telos sidecar unwind only supports chain IDs 40 and 41");
        }
        for (label, value) in [
            ("genesis hash", self.genesis_hash),
            ("expected finalized hash", self.expected_finalized_hash),
            ("unwind target hash", self.unwind_target_hash),
            ("expected last sidecar hash", self.expected_last_sidecar_hash),
        ] {
            if value == B256::ZERO {
                eyre::bail!("{label} must be nonzero");
            }
        }
        if self.expected_finalized_number <= self.unwind_target_number {
            eyre::bail!("expected finalized coverage must be above the unwind target");
        }
        if self.expected_last_sidecar_number < self.expected_finalized_number {
            eyre::bail!("expected last sidecar must not precede finalized coverage");
        }
        let exact_tail = self
            .expected_last_sidecar_number
            .checked_sub(self.unwind_target_number)
            .ok_or_else(|| eyre::eyre!("sidecar tail range underflows"))?;
        if self.expected_tail_records != exact_tail {
            eyre::bail!(
                "expected tail record count must equal the complete one-record-per-height range"
            );
        }
        if self.expected_tail_records == 0 || self.expected_tail_records > MAXIMUM_TAIL_RECORDS {
            eyre::bail!("sidecar tail record count must be between 1 and {MAXIMUM_TAIL_RECORDS}");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct NumberHash {
    number: u64,
    hash: B256,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct TableCounts {
    primary: usize,
    number_hash: usize,
    parent_hash: usize,
    finalized_coverage: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SidecarObservation {
    number: u64,
    hash: B256,
    parent_hash: B256,
    digest: B256,
    state: &'static str,
    canonical_indexed_number: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DatabaseObservation {
    finish_stage_block: u64,
    target_indexed_number: Option<u64>,
    finalized_coverage: Option<NumberHash>,
    target: Option<SidecarObservation>,
    table_counts: TableCounts,
    tail_records: Vec<SidecarObservation>,
    tail_digest: B256,
}

#[derive(Debug, Serialize)]
struct SidecarUnwindOutput {
    schema: &'static str,
    action: &'static str,
    database: PathBuf,
    chain: TelosChainIdentity,
    expected_finalized: NumberHash,
    unwind_target: NumberHash,
    expected_last_sidecar: NumberHash,
    expected_tail_records: u64,
    removed_records: u64,
    before: DatabaseObservation,
    after: DatabaseObservation,
}

fn observe_database(
    database: &Arc<DatabaseEnv>,
    chain: TelosChainIdentity,
    command: &TelosSidecarUnwindCommand,
) -> eyre::Result<DatabaseObservation> {
    let transaction = database.tx()?;
    let observation = observe_transaction(&transaction, chain, command)?;
    transaction.commit()?;
    Ok(observation)
}

fn observe_transaction<TX: DbTx>(
    transaction: &TX,
    chain: TelosChainIdentity,
    command: &TelosSidecarUnwindCommand,
) -> eyre::Result<DatabaseObservation> {
    let finish_stage_block = transaction
        .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
        .ok_or_else(|| eyre::eyre!("database has no Finish stage checkpoint"))?
        .block_number;
    let target_indexed_number =
        transaction.get::<tables::HeaderNumbers>(command.unwind_target_hash)?;
    let finalized_coverage = read_finalized_coverage(transaction)?;
    let target = read_sidecar(transaction, chain, command.unwind_target_hash)?;
    let table_counts = read_table_counts(transaction)?;

    let first_number = command
        .unwind_target_number
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("unwind target number overflows"))?;
    let start = TelosSidecarNumberHashKey::new(first_number, B256::ZERO);
    let end = TelosSidecarNumberHashKey::new(u64::MAX, B256::repeat_byte(u8::MAX));
    let mut cursor = transaction.cursor_read::<TelosExecutionSidecarsByNumberHash>()?;
    let mut tail_records = Vec::new();
    for row in cursor.walk_range(start..=end)? {
        let (key, indexed_hash) = row?;
        if key.block_hash != indexed_hash {
            eyre::bail!(
                "sidecar number/hash index mismatch at block {}: key {}, value {}",
                key.block_number,
                key.block_hash,
                indexed_hash
            );
        }
        let record = read_sidecar(transaction, chain, indexed_hash)?.ok_or_else(|| {
            eyre::eyre!(
                "sidecar number/hash index at block {} points to missing primary {}",
                key.block_number,
                indexed_hash
            )
        })?;
        if record.number != key.block_number || record.hash != indexed_hash {
            eyre::bail!("sidecar primary does not match its number/hash index");
        }
        tail_records.push(record);
    }
    drop(cursor);

    Ok(DatabaseObservation {
        finish_stage_block,
        target_indexed_number,
        finalized_coverage,
        target,
        table_counts,
        tail_digest: digest_tail(&tail_records),
        tail_records,
    })
}

fn read_sidecar<TX: DbTx>(
    transaction: &TX,
    chain: TelosChainIdentity,
    block_hash: B256,
) -> eyre::Result<Option<SidecarObservation>> {
    let Some(encoded) = transaction.get::<TelosExecutionSidecars>(block_hash)? else {
        return Ok(None);
    };
    let record = decode_stored_sidecar_record(&encoded, chain)?;
    let sidecar = record.sidecar();
    let envelope = sidecar.envelope();
    if envelope.block_hash != block_hash {
        eyre::bail!(
            "sidecar primary key mismatch: requested {block_hash}, record {}",
            envelope.block_hash
        );
    }
    let number_key = TelosSidecarNumberHashKey::new(envelope.block_number, block_hash);
    if transaction.get::<TelosExecutionSidecarsByNumberHash>(number_key)? != Some(block_hash) {
        eyre::bail!("sidecar number/hash index is missing or corrupt for {block_hash}");
    }
    let parent_key = TelosSidecarParentHashKey::new(envelope.parent_hash, block_hash);
    if transaction.get::<TelosExecutionSidecarsByParentHash>(parent_key)? != Some(block_hash) {
        eyre::bail!("sidecar parent/hash index is missing or corrupt for {block_hash}");
    }
    Ok(Some(SidecarObservation {
        number: envelope.block_number,
        hash: envelope.block_hash,
        parent_hash: envelope.parent_hash,
        digest: sidecar.digest(),
        state: sidecar_state_name(record.state()),
        canonical_indexed_number: transaction.get::<tables::HeaderNumbers>(block_hash)?,
    }))
}

fn read_finalized_coverage<TX: DbTx>(transaction: &TX) -> eyre::Result<Option<NumberHash>> {
    let entries = transaction.entries::<TelosSidecarFinalizedCoverage>()?;
    match entries {
        0 => Ok(None),
        1 => {
            let mut cursor = transaction.cursor_read::<TelosSidecarFinalizedCoverage>()?;
            let (number, hash) = cursor
                .first()?
                .ok_or_else(|| eyre::eyre!("finalized-coverage count is one but row is missing"))?;
            Ok(Some(NumberHash { number, hash }))
        }
        count => eyre::bail!("finalized-coverage table contains {count} rows"),
    }
}

fn read_table_counts<TX: DbTx>(transaction: &TX) -> eyre::Result<TableCounts> {
    Ok(TableCounts {
        primary: transaction.entries::<TelosExecutionSidecars>()?,
        number_hash: transaction.entries::<TelosExecutionSidecarsByNumberHash>()?,
        parent_hash: transaction.entries::<TelosExecutionSidecarsByParentHash>()?,
        finalized_coverage: transaction.entries::<TelosSidecarFinalizedCoverage>()?,
    })
}

fn validate_before(
    command: &TelosSidecarUnwindCommand,
    observation: &DatabaseObservation,
) -> eyre::Result<()> {
    if observation.finish_stage_block != command.unwind_target_number {
        eyre::bail!(
            "Finish stage is {}, expected unwind target {}; run the canonical database unwind first",
            observation.finish_stage_block,
            command.unwind_target_number
        );
    }
    if observation.target_indexed_number != Some(command.unwind_target_number) {
        eyre::bail!("unwind target hash is not indexed at the exact target number");
    }
    if observation.finalized_coverage !=
        Some(NumberHash {
            number: command.expected_finalized_number,
            hash: command.expected_finalized_hash,
        })
    {
        eyre::bail!("finalized coverage does not match the exact expected pre-rewind marker");
    }
    let target = observation
        .target
        .as_ref()
        .ok_or_else(|| eyre::eyre!("accepted sidecar at the unwind target is missing"))?;
    if target.number != command.unwind_target_number ||
        target.hash != command.unwind_target_hash ||
        target.state != "accepted" ||
        target.canonical_indexed_number != Some(command.unwind_target_number)
    {
        eyre::bail!("unwind target is not the exact accepted canonical sidecar");
    }
    if observation.table_counts.primary != observation.table_counts.number_hash ||
        observation.table_counts.primary != observation.table_counts.parent_hash ||
        observation.table_counts.finalized_coverage != 1
    {
        eyre::bail!("sidecar primary/index table counts are inconsistent before rewind");
    }
    let actual_records = u64::try_from(observation.tail_records.len())
        .map_err(|_| eyre::eyre!("sidecar tail record count exceeds u64"))?;
    if actual_records != command.expected_tail_records {
        eyre::bail!(
            "accepted sidecar tail has {actual_records} records, expected {}",
            command.expected_tail_records
        );
    }

    let mut expected_number = command
        .unwind_target_number
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("unwind target number overflows"))?;
    let mut expected_parent = command.unwind_target_hash;
    for record in &observation.tail_records {
        if record.number != expected_number ||
            record.parent_hash != expected_parent ||
            record.state != "accepted" ||
            record.canonical_indexed_number.is_some()
        {
            eyre::bail!(
                "sidecar tail is not a complete accepted noncanonical-index-free chain at block {}",
                record.number
            );
        }
        if record.number == command.expected_finalized_number &&
            record.hash != command.expected_finalized_hash
        {
            eyre::bail!("sidecar at the expected finalized height has the wrong hash");
        }
        expected_number = expected_number
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("sidecar tail number overflows"))?;
        expected_parent = record.hash;
    }
    let last =
        observation.tail_records.last().ok_or_else(|| eyre::eyre!("sidecar tail is empty"))?;
    if last.number != command.expected_last_sidecar_number ||
        last.hash != command.expected_last_sidecar_hash
    {
        eyre::bail!("last sidecar does not match the exact expected tail boundary");
    }
    Ok(())
}

fn commit_unwind(
    database: &Arc<DatabaseEnv>,
    chain: TelosChainIdentity,
    command: &TelosSidecarUnwindCommand,
    expected_before: &DatabaseObservation,
) -> eyre::Result<()> {
    let transaction = database.tx_mut()?;
    let observed = observe_transaction(&transaction, chain, command)?;
    if &observed != expected_before {
        eyre::bail!("sidecar database changed between preflight and commit");
    }
    validate_before(command, &observed)?;

    for record in observed.tail_records.iter().rev() {
        if !transaction.delete::<TelosExecutionSidecars>(record.hash, None)? {
            eyre::bail!("sidecar primary disappeared before deletion at block {}", record.number);
        }
        let number_key = TelosSidecarNumberHashKey::new(record.number, record.hash);
        if !transaction.delete::<TelosExecutionSidecarsByNumberHash>(number_key, None)? {
            eyre::bail!("sidecar number/hash index disappeared at block {}", record.number);
        }
        let parent_key = TelosSidecarParentHashKey::new(record.parent_hash, record.hash);
        if !transaction.delete::<TelosExecutionSidecarsByParentHash>(parent_key, None)? {
            eyre::bail!("sidecar parent/hash index disappeared at block {}", record.number);
        }
    }
    transaction.clear::<TelosSidecarFinalizedCoverage>()?;
    transaction.put::<TelosSidecarFinalizedCoverage>(
        command.unwind_target_number,
        command.unwind_target_hash,
    )?;
    transaction.commit()?;
    Ok(())
}

fn validate_after(
    command: &TelosSidecarUnwindCommand,
    before: &DatabaseObservation,
    after: &DatabaseObservation,
) -> eyre::Result<()> {
    if after.finish_stage_block != command.unwind_target_number ||
        after.target_indexed_number != Some(command.unwind_target_number) ||
        after.target != before.target
    {
        eyre::bail!("canonical target or accepted target sidecar changed during sidecar rewind");
    }
    if after.finalized_coverage !=
        Some(NumberHash {
            number: command.unwind_target_number,
            hash: command.unwind_target_hash,
        })
    {
        eyre::bail!("finalized coverage was not rewritten to the exact unwind target");
    }
    if !after.tail_records.is_empty() || after.tail_digest != keccak256([]) {
        eyre::bail!("sidecar records remain above the unwind target");
    }
    let removed = usize::try_from(command.expected_tail_records)
        .map_err(|_| eyre::eyre!("expected tail record count exceeds usize"))?;
    if after.table_counts.primary !=
        before
            .table_counts
            .primary
            .checked_sub(removed)
            .ok_or_else(|| eyre::eyre!("sidecar primary table count underflow"))? ||
        after.table_counts.number_hash !=
            before.table_counts.number_hash.checked_sub(removed).ok_or_else(|| {
                eyre::eyre!("sidecar number/hash index table count underflow")
            })? ||
        after.table_counts.parent_hash !=
            before.table_counts.parent_hash.checked_sub(removed).ok_or_else(|| {
                eyre::eyre!("sidecar parent/hash index table count underflow")
            })? ||
        after.table_counts.finalized_coverage != 1
    {
        eyre::bail!("sidecar table counts did not change by the exact expected tail size");
    }
    if after.table_counts.primary != after.table_counts.number_hash ||
        after.table_counts.primary != after.table_counts.parent_hash
    {
        eyre::bail!("sidecar primary/index table counts are inconsistent after rewind");
    }
    Ok(())
}

fn digest_tail(records: &[SidecarObservation]) -> B256 {
    let mut encoded = Vec::with_capacity(records.len().saturating_mul(137));
    for record in records {
        encoded.extend_from_slice(&record.number.to_be_bytes());
        encoded.extend_from_slice(record.hash.as_slice());
        encoded.extend_from_slice(record.parent_hash.as_slice());
        encoded.extend_from_slice(record.digest.as_slice());
        encoded.push(match record.state {
            "pending" => 0,
            "dispatched" => 1,
            "accepted" => 2,
            _ => u8::MAX,
        });
        match record.canonical_indexed_number {
            Some(number) => {
                encoded.push(1);
                encoded.extend_from_slice(&number.to_be_bytes());
            }
            None => encoded.extend_from_slice(&[0; 9]),
        }
    }
    keccak256(encoded)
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
    let data = path.join("mdbx.dat");
    let data_metadata = std::fs::symlink_metadata(&data).map_err(|error| {
        eyre::eyre!("failed to inspect required MDBX data file {}: {error}", data.display())
    })?;
    if data_metadata.file_type().is_symlink() || !data_metadata.is_file() {
        eyre::bail!("MDBX data path must be a real regular file: {}", data.display());
    }
    let lock = path.join("mdbx.lck");
    match std::fs::symlink_metadata(&lock) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            eyre::bail!("MDBX lock path must be a real regular file: {}", lock.display())
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(eyre::eyre!(
                "failed to inspect optional MDBX lock file {}: {error}",
                lock.display()
            ))
        }
    }
    Ok(())
}

const fn sidecar_state_name(state: TelosSidecarState) -> &'static str {
    match state {
        TelosSidecarState::Pending => "pending",
        TelosSidecarState::Dispatched => "dispatched",
        TelosSidecarState::Accepted => "accepted",
    }
}

fn write_json_line(mut writer: impl Write, output: &SidecarUnwindOutput) -> eyre::Result<()> {
    serde_json::to_writer(&mut writer, output)?;
    writeln!(writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> TelosSidecarUnwindCommand {
        TelosSidecarUnwindCommand {
            database: PathBuf::from("/unused"),
            chain_id: 40,
            genesis_hash: B256::repeat_byte(0x11),
            expected_finalized_number: 9,
            expected_finalized_hash: B256::repeat_byte(0x29),
            unwind_target_number: 7,
            unwind_target_hash: B256::repeat_byte(0x27),
            expected_last_sidecar_number: 10,
            expected_last_sidecar_hash: B256::repeat_byte(0x2a),
            expected_tail_records: 3,
            confirm_unwind_accepted_tail: false,
        }
    }

    fn sidecar(number: u64, hash: u8, parent_hash: u8, indexed: Option<u64>) -> SidecarObservation {
        SidecarObservation {
            number,
            hash: B256::repeat_byte(hash),
            parent_hash: B256::repeat_byte(parent_hash),
            digest: B256::repeat_byte(hash.wrapping_add(0x30)),
            state: "accepted",
            canonical_indexed_number: indexed,
        }
    }

    fn before() -> DatabaseObservation {
        let target = sidecar(7, 0x27, 0x26, Some(7));
        let tail_records = vec![
            sidecar(8, 0x28, 0x27, None),
            sidecar(9, 0x29, 0x28, None),
            sidecar(10, 0x2a, 0x29, None),
        ];
        DatabaseObservation {
            finish_stage_block: 7,
            target_indexed_number: Some(7),
            finalized_coverage: Some(NumberHash { number: 9, hash: B256::repeat_byte(0x29) }),
            target: Some(target),
            table_counts: TableCounts {
                primary: 11,
                number_hash: 11,
                parent_hash: 11,
                finalized_coverage: 1,
            },
            tail_digest: digest_tail(&tail_records),
            tail_records,
        }
    }

    #[test]
    fn accepts_exact_contiguous_accepted_tail() {
        let command = command();
        command.validate_arguments().unwrap();
        validate_before(&command, &before()).unwrap();
    }

    #[test]
    fn rejects_wrong_range_count_or_marker_order() {
        let mut value = command();
        value.expected_tail_records += 1;
        assert!(value.validate_arguments().is_err());

        let mut value = command();
        value.expected_finalized_number = value.unwind_target_number;
        assert!(value.validate_arguments().is_err());
    }

    #[test]
    fn rejects_gap_nonaccepted_or_still_canonical_tail() {
        let command = command();
        let mut value = before();
        value.tail_records[1].number += 1;
        assert!(validate_before(&command, &value).is_err());

        let mut value = before();
        value.tail_records[1].state = "dispatched";
        assert!(validate_before(&command, &value).is_err());

        let mut value = before();
        value.tail_records[1].canonical_indexed_number = Some(9);
        assert!(validate_before(&command, &value).is_err());
    }

    #[test]
    fn post_rewind_requires_exact_counts_marker_and_empty_tail() {
        let command = command();
        let before = before();
        let mut after = before.clone();
        after.finalized_coverage = Some(NumberHash {
            number: command.unwind_target_number,
            hash: command.unwind_target_hash,
        });
        after.tail_records.clear();
        after.tail_digest = keccak256([]);
        after.table_counts.primary -= 3;
        after.table_counts.number_hash -= 3;
        after.table_counts.parent_hash -= 3;
        validate_after(&command, &before, &after).unwrap();

        after.table_counts.primary += 1;
        assert!(validate_after(&command, &before, &after).is_err());
    }
}
