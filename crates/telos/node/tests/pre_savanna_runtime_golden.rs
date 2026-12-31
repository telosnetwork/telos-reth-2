//! Executes an authenticated pre-Savanna mainnet block through the production Telos EVM path.

use alloy_consensus::{
    proofs::{calculate_receipt_root, calculate_transaction_root},
    BlockBody, Header, TxReceipt, TxType,
};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{hex, keccak256, Address, Bloom, Bytes, B256, U256};
use alloy_rpc_types_engine::{ExecutionData, ExecutionPayloadSidecar, ExecutionPayloadV1};
use evm2::evm::{AccountInfo, InMemoryDB};
use reth_ethereum_primitives::{Block, TransactionSigned};
use reth_evm::{
    BlockExecutor, BlockExecutorFactory, ConfigureEngineEvm, ConfigureEvm, ConvertTx,
    ExecutableTxTuple,
};
use reth_node_telos::{
    chainspec::TELOS_MAINNET,
    evm::TelosEvmConfig,
    sidecar::{
        InMemoryTelosSidecarStore, TelosChainIdentity, TelosExecutionAnchor, TelosExecutionSidecar,
        TelosSidecarStore, TELOS_EXECUTION_ANCHOR_VERSION,
    },
};
use reth_primitives_traits::{Block as _, RecoveredBlock, SignerRecoverable};
use reth_telos_rpc_engine_api::{
    payload::TelosExecutionData,
    structs::{
        TelosAccountTableRow, TelosEngineApiExtraFields, TelosExecutionChange,
        TelosExecutionMetadataV3, TelosExtraFieldReceipt, TelosReceiptType,
        TELOS_EXECUTION_METADATA_VERSION,
    },
};
use serde_json::Value;
use std::sync::Arc;

const FIXTURE: &str =
    include_str!("../testdata/execution-context/pre-savanna-runtime-mainnet-423015053.v1.json");

#[test]
fn authenticated_pre_savanna_block_executes_with_exact_receipts_and_post_state() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("valid runtime golden JSON");
    assert_eq!(
        string_at(&fixture, "/schema"),
        "telos-reth/pre-savanna-runtime-execution-golden/v1"
    );

    let native_block = u64_at(&fixture, "/evidence/block/native_block_number");
    let evm_block = u64_at(&fixture, "/evidence/block/evm_block_number");
    let delta = u64_at(&fixture, "/network/native_to_evm_block_delta");
    let savanna_activation =
        u64_at(&fixture, "/pre_savanna_binding/savanna_activation_block_number");
    assert_eq!(native_block.checked_sub(delta), Some(evm_block));
    assert!(native_block < savanna_activation);
    assert_eq!(
        savanna_activation - native_block,
        u64_at(&fixture, "/pre_savanna_binding/blocks_before_activation")
    );
    assert_eq!(string_at(&fixture, "/pre_savanna_binding/feature_codename"), "SAVANNA");

    let transactions = array_at(&fixture, "/evidence/transactions")
        .iter()
        .map(|item| {
            let raw = decode_hex(string_at(item, "/raw"));
            let expected_hash = b256_at(item, "/hash");
            assert_eq!(keccak256(&raw), expected_hash);
            let transaction =
                TransactionSigned::decode_2718_exact(&raw).expect("valid exact transaction RLP");
            assert_eq!(*transaction.tx_hash(), expected_hash);
            assert_eq!(
                transaction.recover_signer().expect("recover historical signer"),
                address_at(item, "/from")
            );
            transaction
        })
        .collect::<Vec<_>>();

    let block_evidence = value_at(&fixture, "/evidence/block");
    assert_eq!(string_at(block_evidence, "/logs_bloom"), "zero");
    assert!(value_at(block_evidence, "/base_fee_per_gas").is_null());
    let block = Block {
        header: Header {
            parent_hash: b256_at(block_evidence, "/parent_hash"),
            ommers_hash: b256_at(block_evidence, "/ommers_hash"),
            beneficiary: address_at(block_evidence, "/beneficiary"),
            state_root: b256_at(block_evidence, "/state_root"),
            transactions_root: b256_at(block_evidence, "/transactions_root"),
            receipts_root: b256_at(block_evidence, "/receipts_root"),
            logs_bloom: Bloom::ZERO,
            difficulty: u256_at(block_evidence, "/difficulty"),
            number: evm_block,
            gas_limit: quantity_u64_at(block_evidence, "/gas_limit"),
            gas_used: quantity_u64_at(block_evidence, "/gas_used"),
            timestamp: quantity_u64_at(block_evidence, "/timestamp"),
            extra_data: Bytes::from(decode_hex(string_at(block_evidence, "/extra_data"))),
            mix_hash: b256_at(block_evidence, "/mix_hash"),
            ..Default::default()
        },
        body: BlockBody { transactions, ..Default::default() },
    }
    .seal_slow();
    let block_hash = b256_at(block_evidence, "/hash");
    assert_eq!(block.hash(), block_hash);
    assert_eq!(
        calculate_transaction_root(&block.body().transactions),
        block.header().transactions_root
    );
    assert_eq!(
        block.header().extra_data.as_ref(),
        b256_at(block_evidence, "/native_block_id").as_slice()
    );

    let context = value_at(&fixture, "/evidence/execution_context");
    let starting_gas_price = u256_at(context, "/starting_fixed_gas_price");
    let starting_revision = u64_at(context, "/starting_revision");
    let parent_hash = block.header().parent_hash;
    let chain = TelosChainIdentity { chain_id: 40, genesis_hash: TELOS_MAINNET.genesis_hash() };
    let anchor = TelosExecutionAnchor {
        version: TELOS_EXECUTION_ANCHOR_VERSION,
        chain,
        parent_block_number: evm_block - 1,
        parent_block_hash: parent_hash,
        starting_gas_price,
        starting_revision,
    };

    let expected_receipts = array_at(&fixture, "/evidence/receipts")
        .iter()
        .map(|item| TelosExtraFieldReceipt {
            tx_type: TelosReceiptType::Number(0),
            success: bool_at(item, "/success"),
            cumulative_gas_used: u64_at(item, "/cumulative_gas_used"),
            logs: Vec::new(),
        })
        .collect::<Vec<_>>();
    let post_state = account_rows(&fixture, "/evidence/post_state");
    let gas_price_changes = array_at(context, "/gas_price_changes")
        .iter()
        .map(|change| TelosExecutionChange {
            boundary: u64_at(change, "/boundary"),
            value: u256_at(change, "/value"),
        })
        .collect::<Vec<_>>();
    let fields = TelosEngineApiExtraFields {
        statediffs_account: Some(post_state.clone()),
        statediffs_accountstate: Some(Vec::new()),
        execution: Some(TelosExecutionMetadataV3 {
            version: TELOS_EXECUTION_METADATA_VERSION,
            block_hash,
            parent_hash,
            transaction_count: block.body().transactions.len() as u64,
            execution_base_fee: u256_at(context, "/execution_base_fee"),
            starting_gas_price,
            starting_revision,
            gas_price_changes,
            revision_changes: Vec::new(),
        }),
        new_addresses_using_create: Some(Vec::new()),
        new_addresses_using_openwallet: Some(Vec::new()),
        receipts: Some(expected_receipts),
        ..Default::default()
    };
    let mut payload = ExecutionPayloadV1::from_block_unchecked(block_hash, &block.clone_block());
    payload.base_fee_per_gas = u256_at(context, "/execution_base_fee");
    let payload = TelosExecutionData::new(
        ExecutionData { payload: payload.into(), sidecar: ExecutionPayloadSidecar::none() },
        fields.clone(),
    );
    let sidecar = TelosExecutionSidecar::new(
        chain,
        evm_block,
        block_hash,
        parent_hash,
        block.body().transactions.len() as u64,
        block.header().gas_used,
        fields,
    )
    .expect("valid authenticated historical sidecar");
    let store = Arc::new(InMemoryTelosSidecarStore::new(chain));
    store.put_pending(&sidecar).unwrap();
    store.mark_dispatched(block_hash, sidecar.digest()).unwrap();
    store.mark_accepted(block_hash, sidecar.digest()).unwrap();

    let config = TelosEvmConfig::new(TELOS_MAINNET.clone(), store, anchor);
    let schedule = config.context_for_block(&block).unwrap().schedule;
    for boundary in 0..2 {
        let tx_context = schedule.context_for_boundary(boundary).unwrap();
        assert_eq!(tx_context.fixed_gas_price, u128::try_from(starting_gas_price).unwrap());
        assert_eq!(tx_context.revision, starting_revision);
    }
    let child_context = schedule.child_context();
    assert_eq!(
        child_context.fixed_gas_price,
        u128::try_from(u256_at(context, "/child_fixed_gas_price")).unwrap()
    );
    assert_eq!(child_context.revision, u64_at(context, "/child_revision"));

    let mut database = InMemoryDB::default();
    for row in account_rows(&fixture, "/evidence/pre_state") {
        database.insert_account_info(
            &row.address,
            AccountInfo { balance: row.balance, nonce: row.nonce, ..Default::default() },
        );
    }
    let recovered = RecoveredBlock::new_sealed(block, vec![Address::ZERO, Address::ZERO]);

    let env = config.evm_env_for_payload(&payload).unwrap();
    let ctx = config.context_for_payload(&payload).unwrap();
    let factory = config.block_executor_factory();
    let evm = factory.evm_with_env(database.clone(), env);
    let mut engine_executor = factory.create_executor(evm, ctx);
    engine_executor.apply_pre_execution_changes().unwrap();
    let (transactions, convert) = config.tx_iterator_for_payload(&payload).unwrap().into_parts();
    for raw in transactions {
        engine_executor.execute_transaction(convert.convert(raw).unwrap()).unwrap();
    }
    let engine_output = engine_executor.finish().unwrap();

    let mut executor = config.executor_for_block(database, recovered.sealed_block()).unwrap();
    executor.apply_pre_execution_changes().unwrap();
    for transaction in recovered.transactions_recovered() {
        executor.execute_transaction(transaction).unwrap();
    }
    let output = executor.finish().unwrap();
    assert_eq!(output.result, engine_output.result);
    assert_eq!(output.state, engine_output.state);
    let result = &output.result;

    assert_eq!(result.gas_used, quantity_u64_at(block_evidence, "/gas_used"));
    assert_eq!(result.receipts.len(), 2);
    for (actual, expected) in result.receipts.iter().zip(array_at(&fixture, "/evidence/receipts")) {
        assert_eq!(actual.tx_type, TxType::Legacy);
        assert_eq!(actual.success, bool_at(expected, "/success"));
        assert_eq!(actual.cumulative_gas_used, u64_at(expected, "/cumulative_gas_used"));
        assert!(actual.logs.is_empty());
    }
    assert_eq!(
        calculate_receipt_root(
            &result.receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>()
        ),
        recovered.sealed_block().header().receipts_root
    );

    for expected in post_state {
        let actual = output
            .state
            .account(&expected.address)
            .and_then(|account| account.info.as_ref())
            .expect("expected account");
        assert_eq!(actual.balance, expected.balance, "{} balance", expected.address);
        assert_eq!(actual.nonce, expected.nonce, "{} nonce", expected.address);
        assert_eq!(actual.code_hash, keccak256([]), "{} code hash", expected.address);
    }
    assert!(output.state.account(&Address::ZERO).is_none());
}

fn account_rows(fixture: &Value, pointer: &str) -> Vec<TelosAccountTableRow> {
    array_at(fixture, pointer)
        .iter()
        .map(|row| {
            assert_eq!(string_at(row, "/code"), "0x");
            TelosAccountTableRow {
                removed: false,
                address: address_at(row, "/address"),
                account: String::new(),
                nonce: u64_at(row, "/nonce"),
                code: Bytes::new(),
                balance: u256_at(row, "/balance"),
            }
        })
        .collect()
}

fn value_at<'a>(value: &'a Value, pointer: &str) -> &'a Value {
    value.pointer(pointer).unwrap_or_else(|| panic!("missing JSON pointer {pointer}"))
}

fn array_at<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value_at(value, pointer)
        .as_array()
        .unwrap_or_else(|| panic!("JSON pointer {pointer} is not an array"))
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value_at(value, pointer)
        .as_str()
        .unwrap_or_else(|| panic!("JSON pointer {pointer} is not a string"))
}

fn bool_at(value: &Value, pointer: &str) -> bool {
    value_at(value, pointer)
        .as_bool()
        .unwrap_or_else(|| panic!("JSON pointer {pointer} is not a bool"))
}

fn u64_at(value: &Value, pointer: &str) -> u64 {
    value_at(value, pointer)
        .as_u64()
        .unwrap_or_else(|| panic!("JSON pointer {pointer} is not a u64"))
}

fn quantity_u64_at(value: &Value, pointer: &str) -> u64 {
    let quantity = string_at(value, pointer);
    u64::from_str_radix(quantity.strip_prefix("0x").unwrap_or(quantity), 16)
        .unwrap_or_else(|error| panic!("invalid u64 quantity at {pointer}: {error}"))
}

fn u256_at(value: &Value, pointer: &str) -> U256 {
    let quantity = string_at(value, pointer);
    U256::from_str_radix(quantity.strip_prefix("0x").unwrap_or(quantity), 16)
        .unwrap_or_else(|error| panic!("invalid U256 quantity at {pointer}: {error}"))
}

fn b256_at(value: &Value, pointer: &str) -> B256 {
    string_at(value, pointer)
        .parse()
        .unwrap_or_else(|error| panic!("invalid B256 at {pointer}: {error}"))
}

fn address_at(value: &Value, pointer: &str) -> Address {
    string_at(value, pointer)
        .parse()
        .unwrap_or_else(|error| panic!("invalid address at {pointer}: {error}"))
}

fn decode_hex(value: &str) -> Vec<u8> {
    hex::decode(value.strip_prefix("0x").unwrap_or(value))
        .unwrap_or_else(|error| panic!("invalid hex value: {error}"))
}
