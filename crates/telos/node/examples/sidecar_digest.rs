use alloy_primitives::B256;
use alloy_rpc_types_engine::ExecutionPayloadV1;
use reth_node_telos::sidecar::{TelosChainIdentity, TelosExecutionSidecar};
use reth_telos_rpc_engine_api::structs::TelosEngineApiExtraFields;
use serde::Deserialize;
use serde_json::Value;
use std::{fs, path::PathBuf, str::FromStr};

#[derive(Deserialize)]
struct RpcRequest {
    method: String,
    params: Value,
}

fn main() -> eyre::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| eyre::eyre!("usage: sidecar_digest REQUEST.json"))?;
    let request: RpcRequest = serde_json::from_slice(&fs::read(path)?)?;
    if request.method != "engine_telosNewPayloadsV1" {
        eyre::bail!("captured request is not engine_telosNewPayloadsV1");
    }
    let (batch,): (Vec<(ExecutionPayloadV1, TelosEngineApiExtraFields)>,) =
        serde_json::from_value(request.params)?;
    let chain = TelosChainIdentity {
        chain_id: 40,
        genesis_hash: B256::from_str(
            "0x36fe7024b760365e3970b7b403e161811c1e626edd68460272fcdfa276272563",
        )?,
    };
    for (payload, extra_fields) in batch {
        let transaction_count = u64::try_from(payload.transactions.len())?;
        let sidecar = TelosExecutionSidecar::new(
            chain,
            payload.block_number,
            payload.block_hash,
            payload.parent_hash,
            transaction_count,
            payload.gas_used,
            extra_fields,
        )?;
        println!("{} {}", payload.block_number, sidecar.digest());
    }
    Ok(())
}
