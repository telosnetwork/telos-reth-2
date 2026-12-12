use alloy_primitives::B256;
use reth_db::{mdbx::DatabaseArguments, DatabaseEnv, DatabaseEnvKind};
use reth_node_telos::{
    execution::TelosBlockExecutionSchedule,
    sidecar::{
        DatabaseTelosSidecarStore, TelosChainIdentity, TelosSidecarState, TelosSidecarStore,
    },
};
use serde_json::json;
use std::{path::PathBuf, str::FromStr, sync::Arc};

fn main() -> eyre::Result<()> {
    let database = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| eyre::eyre!("usage: sidecar_record DATABASE BLOCK_HASH"))?;
    let block_hash = std::env::args()
        .nth(2)
        .ok_or_else(|| eyre::eyre!("usage: sidecar_record DATABASE BLOCK_HASH"))
        .and_then(|value| B256::from_str(&value).map_err(Into::into))?;
    let chain = TelosChainIdentity {
        chain_id: 40,
        genesis_hash: B256::from_str(
            "0x36fe7024b760365e3970b7b403e161811c1e626edd68460272fcdfa276272563",
        )?,
    };
    let database = Arc::new(DatabaseEnv::open(
        &database,
        DatabaseEnvKind::RO,
        DatabaseArguments::default().with_exclusive(Some(false)),
    )?);
    let store = DatabaseTelosSidecarStore::new(database, chain);
    let record = store
        .get_record_by_hash(block_hash)?
        .ok_or_else(|| eyre::eyre!("sidecar record is missing"))?;
    let sidecar = record.sidecar();
    let envelope = sidecar.envelope();
    let state = match record.state() {
        TelosSidecarState::Pending => "pending",
        TelosSidecarState::Dispatched => "dispatched",
        TelosSidecarState::Accepted => "accepted",
    };
    if record.state() != TelosSidecarState::Accepted {
        eyre::bail!("sidecar record is not Engine-accepted");
    }
    let execution = envelope
        .extra_fields
        .execution
        .as_ref()
        .ok_or_else(|| eyre::eyre!("sidecar has no authenticated execution metadata"))?;
    let child_context = TelosBlockExecutionSchedule::from_metadata(execution)?.child_context();
    println!(
        "{}",
        serde_json::to_string(&json!({
            "number": envelope.block_number,
            "hash": envelope.block_hash,
            "parent_hash": envelope.parent_hash,
            "digest": sidecar.digest(),
            "state": state,
            "execution_metadata": execution,
            "child_context": {
                "gas_price": child_context.fixed_gas_price.to_string(),
                "revision": child_context.revision,
            },
        }))?
    );
    Ok(())
}
