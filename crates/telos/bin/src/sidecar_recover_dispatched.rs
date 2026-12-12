//! Fail-closed offline recovery for one exact unaccepted Telos sidecar.

use alloy_primitives::B256;
use clap::Args;
use reth_cli_runner::CliRunner;
use reth_db::{mdbx::DatabaseArguments, DatabaseEnv, DatabaseEnvKind};
use reth_db_api::{tables, transaction::DbTx, Database};
use reth_node_telos::sidecar::{
    DatabaseTelosSidecarStore, TelosChainIdentity, TelosSidecarRemoveOutcome, TelosSidecarState,
    TelosSidecarStore,
};
use reth_stages_types::StageId;
use serde::Serialize;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const OUTPUT_SCHEMA: &str = "telos-reth-sidecar-recover-dispatched/v1";

/// Removes one exact dispatched sidecar that the Engine deterministically rejected before it was
/// accepted or persisted as canonical history.
#[derive(Debug, Args)]
pub(crate) struct TelosSidecarRecoverDispatchedCommand {
    /// Existing MDBX directory. The command always requires exclusive access.
    #[arg(long, value_name = "PATH")]
    database: PathBuf,

    /// Exact Telos chain ID committed by the sidecar.
    #[arg(long)]
    chain_id: u64,

    /// Exact genesis hash committed by the sidecar.
    #[arg(long)]
    genesis_hash: B256,

    /// Persisted canonical head number expected before and after recovery.
    #[arg(long)]
    expected_head_number: u64,

    /// Persisted canonical head hash expected before and after recovery.
    #[arg(long)]
    expected_head_hash: B256,

    /// Exact unaccepted block number to recover. It must be head + 1.
    #[arg(long)]
    block_number: u64,

    /// Exact unaccepted block hash used as the sidecar primary key.
    #[arg(long)]
    block_hash: B256,

    /// Exact currently dispatched sidecar digest to remove.
    #[arg(long)]
    expected_digest: B256,

    /// Exact corrected sidecar digest that will be submitted after recovery.
    #[arg(long)]
    replacement_digest: B256,

    /// Perform the atomic removal. Without this flag, all checks run read-only.
    #[arg(long)]
    confirm_remove_unaccepted: bool,
}

impl TelosSidecarRecoverDispatchedCommand {
    /// Runs the exclusive offline check or recovery operation.
    pub(crate) fn execute(self, runner: CliRunner) -> eyre::Result<()> {
        runner.run_blocking_until_ctrl_c(async move { self.recover() })
    }

    fn recover(self) -> eyre::Result<()> {
        self.validate_arguments()?;
        preflight_database_directory(&self.database)?;

        let kind =
            if self.confirm_remove_unaccepted { DatabaseEnvKind::RW } else { DatabaseEnvKind::RO };
        let arguments = DatabaseArguments::default().with_exclusive(Some(true));
        let database = Arc::new(DatabaseEnv::open(&self.database, kind, arguments)?);
        let chain = TelosChainIdentity { chain_id: self.chain_id, genesis_hash: self.genesis_hash };
        let store = DatabaseTelosSidecarStore::new(Arc::clone(&database), chain);

        let before = observe_database(&database, &store, &self)?;
        validate_observation(&self, &before)?;

        let (action, remove_outcome, after) = if self.confirm_remove_unaccepted {
            let outcome = store.remove_pending(self.block_hash, self.expected_digest)?;
            if outcome != TelosSidecarRemoveOutcome::RemovedPending {
                eyre::bail!("exact sidecar was not removed: {outcome:?}");
            }
            let after = observe_database(&database, &store, &self)?;
            validate_post_recovery(&self, &before, &after)?;
            ("removed_unaccepted", Some(remove_outcome_name(outcome)), after)
        } else {
            ("dry_run", None, before.clone())
        };

        let output = RecoveryOutput {
            schema: OUTPUT_SCHEMA,
            action,
            database: std::fs::canonicalize(&self.database)?,
            chain,
            expected_head: NumberHash {
                number: self.expected_head_number,
                hash: self.expected_head_hash,
            },
            target: RecoveryTarget {
                number: self.block_number,
                hash: self.block_hash,
                dispatched_digest: self.expected_digest,
                replacement_digest: self.replacement_digest,
            },
            before,
            remove_outcome,
            after,
        };
        write_json_line(io::stdout().lock(), &output)
    }

    fn validate_arguments(&self) -> eyre::Result<()> {
        if !matches!(self.chain_id, 40 | 41) {
            eyre::bail!("Telos recovery only supports chain IDs 40 and 41");
        }
        let next = self
            .expected_head_number
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("expected head number overflows"))?;
        if self.block_number != next {
            eyre::bail!("recovery target must be exactly one block above the expected head");
        }
        for (label, value) in [
            ("genesis hash", self.genesis_hash),
            ("expected head hash", self.expected_head_hash),
            ("block hash", self.block_hash),
            ("expected digest", self.expected_digest),
            ("replacement digest", self.replacement_digest),
        ] {
            if value == B256::ZERO {
                eyre::bail!("{label} must be nonzero");
            }
        }
        if self.expected_digest == self.replacement_digest {
            eyre::bail!("replacement digest must differ from the dispatched digest");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DatabaseObservation {
    finish_stage_block: u64,
    expected_head_indexed_number: Option<u64>,
    target_indexed_number: Option<u64>,
    parent: Option<SidecarObservation>,
    target: Option<SidecarObservation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SidecarObservation {
    number: u64,
    hash: B256,
    parent_hash: B256,
    digest: B256,
    state: &'static str,
}

impl SidecarObservation {
    fn from_record(record: &reth_node_telos::sidecar::TelosStoredSidecar) -> Self {
        let sidecar = record.sidecar();
        let envelope = sidecar.envelope();
        Self {
            number: envelope.block_number,
            hash: envelope.block_hash,
            parent_hash: envelope.parent_hash,
            digest: sidecar.digest(),
            state: sidecar_state_name(record.state()),
        }
    }
}

#[derive(Debug, Serialize)]
struct RecoveryOutput {
    schema: &'static str,
    action: &'static str,
    database: PathBuf,
    chain: TelosChainIdentity,
    expected_head: NumberHash,
    target: RecoveryTarget,
    before: DatabaseObservation,
    remove_outcome: Option<&'static str>,
    after: DatabaseObservation,
}

#[derive(Debug, Serialize)]
struct NumberHash {
    number: u64,
    hash: B256,
}

#[derive(Debug, Serialize)]
struct RecoveryTarget {
    number: u64,
    hash: B256,
    dispatched_digest: B256,
    replacement_digest: B256,
}

fn observe_database(
    database: &Arc<DatabaseEnv>,
    store: &DatabaseTelosSidecarStore<DatabaseEnv>,
    command: &TelosSidecarRecoverDispatchedCommand,
) -> eyre::Result<DatabaseObservation> {
    let transaction = database.tx()?;
    let finish_stage_block = transaction
        .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
        .ok_or_else(|| eyre::eyre!("database has no Finish stage checkpoint"))?
        .block_number;
    let expected_head_indexed_number =
        transaction.get::<tables::HeaderNumbers>(command.expected_head_hash)?;
    let target_indexed_number = transaction.get::<tables::HeaderNumbers>(command.block_hash)?;
    transaction.commit()?;

    Ok(DatabaseObservation {
        finish_stage_block,
        expected_head_indexed_number,
        target_indexed_number,
        parent: store
            .get_record_by_hash(command.expected_head_hash)?
            .as_ref()
            .map(SidecarObservation::from_record),
        target: store
            .get_record_by_hash(command.block_hash)?
            .as_ref()
            .map(SidecarObservation::from_record),
    })
}

fn validate_observation(
    command: &TelosSidecarRecoverDispatchedCommand,
    observation: &DatabaseObservation,
) -> eyre::Result<()> {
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
    if observation.target_indexed_number.is_some() {
        eyre::bail!("recovery target is already persisted in Reth's header index");
    }

    let parent = observation
        .parent
        .as_ref()
        .ok_or_else(|| eyre::eyre!("expected accepted parent sidecar is missing"))?;
    if parent.number != command.expected_head_number ||
        parent.hash != command.expected_head_hash ||
        parent.state != "accepted"
    {
        eyre::bail!("expected parent sidecar is not the exact accepted head");
    }

    let target = observation
        .target
        .as_ref()
        .ok_or_else(|| eyre::eyre!("exact recovery target sidecar is missing"))?;
    if target.number != command.block_number ||
        target.hash != command.block_hash ||
        target.parent_hash != command.expected_head_hash ||
        target.digest != command.expected_digest ||
        target.state != "dispatched"
    {
        eyre::bail!("recovery target does not match the exact dispatched child expectation");
    }
    Ok(())
}

fn validate_post_recovery(
    command: &TelosSidecarRecoverDispatchedCommand,
    before: &DatabaseObservation,
    after: &DatabaseObservation,
) -> eyre::Result<()> {
    if after.target.is_some() {
        eyre::bail!("target sidecar remains after recovery");
    }
    if after.finish_stage_block != before.finish_stage_block ||
        after.expected_head_indexed_number != before.expected_head_indexed_number ||
        after.target_indexed_number != before.target_indexed_number ||
        after.parent != before.parent
    {
        eyre::bail!("canonical head, header indexes, or accepted parent changed during recovery");
    }
    if after.finish_stage_block != command.expected_head_number {
        eyre::bail!("Finish stage changed during recovery");
    }
    Ok(())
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
    for filename in ["mdbx.dat", "mdbx.lck"] {
        let candidate = path.join(filename);
        if !candidate.is_file() {
            eyre::bail!("MDBX directory is missing required file {}", candidate.display());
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

const fn remove_outcome_name(outcome: TelosSidecarRemoveOutcome) -> &'static str {
    match outcome {
        TelosSidecarRemoveOutcome::RemovedPending => "removed_pending",
        TelosSidecarRemoveOutcome::AlreadyAbsent => "already_absent",
    }
}

fn write_json_line(mut writer: impl Write, output: &RecoveryOutput) -> eyre::Result<()> {
    serde_json::to_writer(&mut writer, output)?;
    writeln!(writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> TelosSidecarRecoverDispatchedCommand {
        TelosSidecarRecoverDispatchedCommand {
            database: PathBuf::from("/unused"),
            chain_id: 40,
            genesis_hash: B256::repeat_byte(0x11),
            expected_head_number: 7,
            expected_head_hash: B256::repeat_byte(0x22),
            block_number: 8,
            block_hash: B256::repeat_byte(0x33),
            expected_digest: B256::repeat_byte(0x44),
            replacement_digest: B256::repeat_byte(0x55),
            confirm_remove_unaccepted: false,
        }
    }

    fn observation() -> DatabaseObservation {
        let command = command();
        DatabaseObservation {
            finish_stage_block: command.expected_head_number,
            expected_head_indexed_number: Some(command.expected_head_number),
            target_indexed_number: None,
            parent: Some(SidecarObservation {
                number: command.expected_head_number,
                hash: command.expected_head_hash,
                parent_hash: B256::repeat_byte(0x21),
                digest: B256::repeat_byte(0x66),
                state: "accepted",
            }),
            target: Some(SidecarObservation {
                number: command.block_number,
                hash: command.block_hash,
                parent_hash: command.expected_head_hash,
                digest: command.expected_digest,
                state: "dispatched",
            }),
        }
    }

    #[test]
    fn exact_dispatched_child_is_eligible() {
        let command = command();
        command.validate_arguments().unwrap();
        validate_observation(&command, &observation()).unwrap();
    }

    #[test]
    fn wrong_state_digest_or_persisted_target_is_rejected() {
        let command = command();
        let mut value = observation();
        value.target.as_mut().unwrap().state = "accepted";
        assert!(validate_observation(&command, &value).is_err());

        let mut value = observation();
        value.target.as_mut().unwrap().digest = B256::repeat_byte(0x99);
        assert!(validate_observation(&command, &value).is_err());

        let mut value = observation();
        value.target_indexed_number = Some(command.block_number);
        assert!(validate_observation(&command, &value).is_err());
    }

    #[test]
    fn post_recovery_requires_only_target_to_disappear() {
        let command = command();
        let before = observation();
        let mut after = before.clone();
        after.target = None;
        validate_post_recovery(&command, &before, &after).unwrap();

        let mut changed = after;
        changed.finish_stage_block += 1;
        assert!(validate_post_recovery(&command, &before, &changed).is_err());
    }

    #[test]
    fn argument_gate_rejects_non_adjacent_or_same_digest() {
        let mut value = command();
        value.block_number += 1;
        assert!(value.validate_arguments().is_err());

        let mut value = command();
        value.replacement_digest = value.expected_digest;
        assert!(value.validate_arguments().is_err());
    }
}
