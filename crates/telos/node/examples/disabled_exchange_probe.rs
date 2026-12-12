//! Synthetic execution diagnostic; not an archive parity or historical-state qualification.

use alloy_evm::{Evm, EvmEnv, EvmFactory};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use reth_node_telos::execution::{TelosEvmFactory, TelosTxEnv};
use revm::{
    context::{BlockEnv, CfgEnv, TxEnv},
    context_interface::result::{ExecutionResult, HaltReason},
    database::InMemoryDB,
    primitives::hardfork::SpecId,
    state::AccountInfo,
};
use serde_json::{json, Value};

fn execute(spec: SpecId, code: Bytes, name: &str) -> Value {
    let caller: Address = "0xbbe2b49d637629280543d9550bceb80bf802287e".parse().unwrap();
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        caller,
        AccountInfo { balance: U256::MAX, nonce: 13, ..Default::default() },
    );
    let env = EvmEnv {
        cfg_env: CfgEnv::new_with_spec(spec).with_chain_id(40),
        block_env: BlockEnv {
            number: U256::from(320_714_770),
            gas_limit: 0x7fff_ffff,
            ..Default::default()
        },
    };
    let mut evm = TelosEvmFactory::default().create_evm(db, env);
    let tx = TelosTxEnv::new(TxEnv {
        caller,
        chain_id: Some(40),
        nonce: 13,
        gas_limit: 9_500_000,
        gas_price: u128::from_str_radix("76f0472d6a", 16).unwrap(),
        kind: TxKind::Create,
        data: code,
        ..Default::default()
    });
    let output = evm.transact_raw(tx).expect("synthetic creation must reach execution");
    let reason = match &output.result {
        ExecutionResult::Halt { reason, .. } => Some(format!("{reason:?}")),
        _ => None,
    };
    json!({
        "case": name,
        "spec": format!("{spec:?}"),
        "success": output.result.is_success(),
        "halt_reason": reason,
        "gas_used": output.result.tx_gas_used(),
        "logs": output.result.logs().len(),
        "output_bytes": output.result.output().map_or(0, |data| data.len()),
        "created_address": output.result.created_address(),
        "sender_nonce_after": output.state.get(&caller).unwrap().info.nonce,
    })
}

fn main() {
    let path = std::env::args().nth(1).expect("pass the public historical witness JSON");
    let witness: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let code: Bytes = witness["call"]["data"].as_str().unwrap().parse().unwrap();
    assert_eq!(code.first(), Some(&0xe8));
    let mut cases = Vec::new();
    for spec in [SpecId::BERLIN, SpecId::LONDON, SpecId::SHANGHAI, SpecId::CANCUN, SpecId::PRAGUE] {
        let row = execute(spec, code.clone(), "historical_creation_input");
        assert_eq!(row["halt_reason"], format!("{:?}", HaltReason::NotActivated));
        assert_eq!(row["gas_used"], 9_500_000);
        assert_eq!(row["logs"], 0);
        assert_eq!(row["output_bytes"], 0);
        assert_eq!(row["sender_nonce_after"], 14);
        assert!(row["created_address"].is_null());
        cases.push(row);
    }
    let unknown = execute(SpecId::LONDON, Bytes::from_static(&[0x0c]), "unknown_opcode");
    assert_eq!(unknown["halt_reason"], format!("{:?}", HaltReason::OpcodeNotFound));
    cases.push(unknown);
    let push0 = execute(SpecId::LONDON, Bytes::from_static(&[0x5f, 0x00]), "inactive_push0");
    assert_eq!(push0["halt_reason"], format!("{:?}", HaltReason::NotActivated));
    cases.push(push0);
    let stop = execute(SpecId::LONDON, Bytes::from_static(&[0x00]), "successful_empty_creation");
    assert_eq!(stop["success"], true);
    assert!(stop["gas_used"].as_u64().unwrap() < 9_500_000);
    cases.push(stop);
    let activated = execute(SpecId::AMSTERDAM, code, "activated_exchange");
    assert_ne!(activated["halt_reason"], format!("{:?}", HaltReason::NotActivated));
    cases.push(activated);
    println!(
        "{}",
        json!({
            "scope": "Synthetic funded account; exact public initcode, nonce and gas. Not historical state parity.",
            "cases": cases,
            "production_binary_changed": false,
            "verifier_normalizations_changed": false
        })
    );
}
