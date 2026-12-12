//! Read-only audit of authenticated storage deletion tombstones in accepted Telos sidecars.

use alloy_primitives::{Address, B256, U256};
use clap::{Args, ValueEnum};
use reth_chainspec::EthChainSpec;
use reth_cli_commands::common::{AccessRights, Environment, EnvironmentArgs};
use reth_cli_runner::CliRunner;
use reth_node_ethereum::EthereumNode;
use reth_node_telos::{
    sidecar::{
        ProviderTelosSidecarStore, TelosChainIdentity, TelosSidecarState, TelosSidecarStore,
    },
    TelosChainSpecParser,
};
use reth_provider::{
    providers::RocksDBProvider, DatabaseProviderFactory, MetadataProvider, StorageSettings,
    StorageSettingsCache,
};
use reth_telos_rpc_engine_api::structs::{TelosAccountStateTableRow, TelosAccountTableRow};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::Path,
};

const OUTPUT_SCHEMA: &str = "telos-reth-sidecar-wipe-audit/v1";
const MAX_SCAN_BLOCKS: u64 = 1_000_000;

/// Scans one bounded accepted-sidecar range without mutating node storage.
#[derive(Debug, Args)]
pub(crate) struct TelosSidecarWipeAuditCommand {
    /// Reth storage configuration.
    #[command(flatten)]
    env: EnvironmentArgs<TelosChainSpecParser>,

    /// First block in the inclusive audit range.
    #[arg(long)]
    from_block: u64,

    /// Last block in the inclusive audit range.
    #[arg(long)]
    to_block: u64,

    /// MDBX access mode for this scan.
    #[arg(long, value_enum)]
    database_access: DatabaseAccess,

    /// Permit accepted records above the durable sidecar finality marker.
    #[arg(long)]
    allow_above_finalized: bool,
}

impl TelosSidecarWipeAuditCommand {
    pub(crate) fn execute(self, runner: CliRunner) -> eyre::Result<()> {
        let runtime = runner.runtime();
        runner.run_blocking_until_ctrl_c(self.scan(runtime))
    }

    async fn scan(mut self, runtime: reth_tasks::Runtime) -> eyre::Result<()> {
        if self.from_block > self.to_block {
            eyre::bail!("--from-block must not exceed --to-block");
        }
        let blocks_requested = self
            .to_block
            .checked_sub(self.from_block)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| eyre::eyre!("audit range length overflow"))?;
        if blocks_requested > MAX_SCAN_BLOCKS {
            eyre::bail!(
                "audit range contains {blocks_requested} blocks, maximum is {MAX_SCAN_BLOCKS}"
            );
        }
        if !self.env.storage.v2 {
            eyre::bail!("sidecar wipe auditing requires Reth storage v2");
        }
        if self.env.datadir.datadir.as_ref().is_none() {
            eyre::bail!("sidecar wipe auditing requires an explicit --datadir");
        }

        let requested_exclusive = self.database_access.is_exclusive();
        if let Some(configured_exclusive) = self.env.db.exclusive &&
            configured_exclusive != requested_exclusive
        {
            eyre::bail!(
                "--db.exclusive={configured_exclusive} conflicts with --database-access {}",
                self.database_access.as_str()
            );
        }
        self.env.db.exclusive = Some(requested_exclusive);

        let resolved_data_dir = self.env.datadir.clone().resolve_datadir(self.env.chain.chain());
        let database_path = resolved_data_dir.db();
        let static_files_path = resolved_data_dir.static_files();
        let rocksdb_path = resolved_data_dir.rocksdb();
        preflight_storage_directory("MDBX", &database_path)?;
        preflight_storage_directory("static files", &static_files_path)?;
        preflight_storage_directory("RocksDB", &rocksdb_path)?;
        if !RocksDBProvider::exists(&rocksdb_path) {
            eyre::bail!(
                "generation is missing RocksDB at {}; refusing initialization that would create it",
                rocksdb_path.display()
            );
        }

        let chain = TelosChainIdentity {
            chain_id: self.env.chain.chain().id(),
            genesis_hash: self.env.chain.genesis_hash(),
        };
        let Environment { provider_factory, .. } =
            self.env.init::<EthereumNode>(AccessRights::RO, runtime)?;
        let provider = provider_factory.database_provider_ro()?;
        verify_storage_v2(&provider_factory, &provider)?;
        drop(provider);

        let store = ProviderTelosSidecarStore::new(provider_factory, chain);
        let finalized = store
            .finalized_coverage()?
            .ok_or_else(|| eyre::eyre!("sidecar store has no finalized coverage marker"))?;
        let range_fully_finalized = finalized.block_number >= self.to_block;
        if !range_fully_finalized && !self.allow_above_finalized {
            eyre::bail!(
                "finalized sidecar coverage ends at {}, below requested block {}",
                finalized.block_number,
                self.to_block
            );
        }

        let mut records_scanned = 0u64;
        let mut removed_storage_rows = Vec::new();
        let mut wipe_candidates = Vec::new();
        for block_number in self.from_block..=self.to_block {
            let records = store.get_records_by_number(block_number)?;
            if records.len() != 1 {
                eyre::bail!(
                    "block {block_number} has {} sidecar records, expected exactly one",
                    records.len()
                );
            }
            let record = &records[0];
            if record.state() != TelosSidecarState::Accepted {
                eyre::bail!(
                    "block {block_number} sidecar is {:?}, expected Accepted",
                    record.state()
                );
            }
            records_scanned += 1;

            let sidecar = record.sidecar();
            let envelope = sidecar.envelope();
            if envelope.block_number != block_number {
                eyre::bail!(
                    "sidecar block number {} differs from index height {block_number}",
                    envelope.block_number
                );
            }
            let account_rows =
                envelope.extra_fields.statediffs_account.as_ref().ok_or_else(|| {
                    eyre::eyre!("block {block_number} has no account state diffs")
                })?;
            let storage_rows =
                envelope.extra_fields.statediffs_accountstate.as_ref().ok_or_else(|| {
                    eyre::eyre!("block {block_number} has no storage state diffs")
                })?;

            for row in storage_rows.iter().filter(|row| row.removed) {
                removed_storage_rows.push(StorageTombstone {
                    block_number,
                    block_hash: envelope.block_hash,
                    parent_hash: envelope.parent_hash,
                    sidecar_digest: sidecar.digest(),
                    address: row.address,
                    key: row.key,
                    value_before_deletion: row.value,
                });
            }

            for account in account_rows {
                let account_storage = storage_rows
                    .iter()
                    .filter(|row| row.address == account.address)
                    .collect::<Vec<_>>();
                if is_storage_wipe_candidate(account, &account_storage) {
                    wipe_candidates.push(StorageWipeCandidate {
                        block_number,
                        block_hash: envelope.block_hash,
                        parent_hash: envelope.parent_hash,
                        sidecar_digest: sidecar.digest(),
                        address: account.address,
                        tombstones: account_storage
                            .into_iter()
                            .map(|row| WipeSlot { key: row.key, value_before_deletion: row.value })
                            .collect(),
                    });
                }
            }
        }

        let output = TelosSidecarWipeAuditOutput {
            schema: OUTPUT_SCHEMA,
            database_access: self.database_access,
            chain,
            from_block: self.from_block,
            to_block: self.to_block,
            blocks_scanned: blocks_requested,
            records_scanned,
            finalized_block_number: finalized.block_number,
            finalized_block_hash: finalized.block_hash,
            range_fully_finalized,
            removed_storage_rows,
            wipe_candidates,
        };
        write_canonical_json_line(io::stdout().lock(), &output)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum DatabaseAccess {
    Cooperative,
    Exclusive,
}

impl DatabaseAccess {
    const fn is_exclusive(self) -> bool {
        matches!(self, Self::Exclusive)
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Cooperative => "cooperative",
            Self::Exclusive => "exclusive",
        }
    }
}

#[derive(Debug, Serialize)]
struct TelosSidecarWipeAuditOutput {
    schema: &'static str,
    database_access: DatabaseAccess,
    chain: TelosChainIdentity,
    from_block: u64,
    to_block: u64,
    blocks_scanned: u64,
    records_scanned: u64,
    finalized_block_number: u64,
    finalized_block_hash: B256,
    range_fully_finalized: bool,
    removed_storage_rows: Vec<StorageTombstone>,
    wipe_candidates: Vec<StorageWipeCandidate>,
}

#[derive(Debug, Serialize)]
struct StorageTombstone {
    block_number: u64,
    block_hash: B256,
    parent_hash: B256,
    sidecar_digest: B256,
    address: Address,
    key: U256,
    value_before_deletion: U256,
}

#[derive(Debug, Serialize)]
struct StorageWipeCandidate {
    block_number: u64,
    block_hash: B256,
    parent_hash: B256,
    sidecar_digest: B256,
    address: Address,
    tombstones: Vec<WipeSlot>,
}

#[derive(Debug, Serialize)]
struct WipeSlot {
    key: U256,
    value_before_deletion: U256,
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

fn preflight_storage_directory(label: &str, path: &Path) -> eyre::Result<()> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        eyre::eyre!("failed to inspect {label} directory {}: {error}", path.display())
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        eyre::bail!(
            "{label} path must be an existing real directory, not a symlink or non-directory: {}",
            path.display()
        );
    }
    Ok(())
}

fn verify_storage_v2<PF, P>(provider_factory: &PF, provider: &P) -> eyre::Result<()>
where
    PF: StorageSettingsCache,
    P: MetadataProvider,
{
    let persisted = provider
        .storage_settings()?
        .ok_or_else(|| eyre::eyre!("generation is missing persisted storage settings"))?;
    let expected = StorageSettings::v2();
    if persisted != expected || provider_factory.cached_storage_settings() != expected {
        eyre::bail!(
            "generation is not storage v2: persisted {persisted:?}, cached {:?}",
            provider_factory.cached_storage_settings()
        );
    }
    Ok(())
}

fn write_canonical_json_line(mut writer: impl Write, output: &impl Serialize) -> eyre::Result<()> {
    serde_json::to_writer(&mut writer, output)?;
    writeln!(writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;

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
    fn classifies_empty_account_with_only_removed_storage_as_wipe() {
        let address = Address::repeat_byte(0x11);
        let row = TelosAccountStateTableRow {
            removed: true,
            address,
            key: U256::ZERO,
            value: U256::from(7),
        };
        assert!(is_storage_wipe_candidate(&destroyed_account_row(address), &[&row]));
    }

    #[test]
    fn rejects_nonremoved_storage_and_empty_storage() {
        let address = Address::repeat_byte(0x22);
        let retained = TelosAccountStateTableRow {
            removed: false,
            address,
            key: U256::ZERO,
            value: U256::from(7),
        };
        assert!(!is_storage_wipe_candidate(&destroyed_account_row(address), &[]));
        assert!(!is_storage_wipe_candidate(&destroyed_account_row(address), &[&retained]));
    }
}
