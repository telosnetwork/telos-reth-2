//! Runs the Telos revm backend inside Reth's EVM2 transaction and state lifecycle.

use crate::execution::{TelosEvmFactory, TelosExecutionContext, TelosTxEnv};
use alloy_consensus::TxLegacy;
use alloy_evm::{Evm, EvmEnv, EvmFactory};
use alloy_primitives::{Address, B256, U256};
use evm2::{
    bytecode::Bytecode,
    ethereum::TxEnvelope,
    evm::{DynDatabase, State},
    interpreter::InstrStop,
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    BaseEvmConfigSelector, DatabaseError, EvmTypesHost, SpecId, TxResult,
};
use reth_evm_ethereum::EvmFactory as RethEvmFactory;
use revm::{
    context::{
        result::{EVMError, ExecutionResult, HaltReason, OutOfGasError, SuccessReason},
        BlockEnv, CfgEnv,
    },
    database_interface::DBErrorMarker,
    primitives::hardfork::SpecId as LegacySpec,
    state::AccountInfo,
    Database,
};

/// EVM2 type family for Telos execution. The EIP-2718 envelope stays compatible with RPC and Reth.
#[derive(Clone, Copy, Debug)]
pub struct TelosEvmTypes;

impl EvmTypesHost for TelosEvmTypes {
    type ConfigSelector = BaseEvmConfigSelector;
    type SpecId = SpecId;
    type Tx = TxEnvelope;
    type EvmExt = TelosRuntimeContext;
    type MessageExt = ();
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = ();
    type BlockEnvExt = ();
    type Host<'a> = evm2::Evm<'a, Self>;
}

/// Inputs authenticated by the block executor, scoped to one transaction.
#[derive(Debug, Default)]
pub struct TelosRuntimeContext {
    pub(crate) block: Option<EvmEnv>,
    pub(crate) tx: Option<TelosExecutionContext>,
}

/// Builds Reth's EVM2 executor with Telos's transaction handler.
#[derive(Clone, Copy, Debug)]
pub struct TelosExecutorFactory;

impl RethEvmFactory for TelosExecutorFactory {
    type Types = TelosEvmTypes;
    type SpecId = SpecId;

    fn spec_id(&self, spec: SpecId) -> SpecId {
        spec
    }

    fn tx_registry(&self, _spec: SpecId) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        TxRegistry::new().with_handler(0, TxEnvelope::as_legacy, handler(prepare, execute))
    }
}

pub(crate) fn legacy_env(
    spec: SpecId,
    chain_id: u64,
    block: &evm2::env::BlockEnv<TelosEvmTypes>,
    execution_base_fee: u64,
) -> Option<EvmEnv> {
    let spec = match spec {
        SpecId::FRONTIER => LegacySpec::FRONTIER,
        SpecId::HOMESTEAD => LegacySpec::HOMESTEAD,
        SpecId::TANGERINE => LegacySpec::TANGERINE,
        SpecId::SPURIOUS_DRAGON => LegacySpec::SPURIOUS_DRAGON,
        SpecId::BYZANTIUM => LegacySpec::BYZANTIUM,
        SpecId::PETERSBURG => LegacySpec::PETERSBURG,
        SpecId::ISTANBUL => LegacySpec::ISTANBUL,
        SpecId::BERLIN => LegacySpec::BERLIN,
        SpecId::LONDON => LegacySpec::LONDON,
        _ => return None,
    };
    Some(EvmEnv {
        cfg_env: CfgEnv::new_with_spec(spec).with_chain_id(chain_id),
        block_env: BlockEnv {
            number: block.number,
            beneficiary: block.beneficiary,
            timestamp: block.timestamp,
            gas_limit: u64::try_from(block.gas_limit).ok()?,
            basefee: execution_base_fee,
            difficulty: block.difficulty,
            prevrandao: None,
            blob_excess_gas_and_price: None,
            slot_num: u64::try_from(block.slot_num).ok()?,
        },
    })
}

#[derive(Debug, thiserror::Error)]
enum LegacyExecutionError {
    #[error(
        "Telos execution requires an authenticated transaction schedule and block environment"
    )]
    MissingContext,
    #[error("Telos EVM2 storage rejected the account created by the legacy executor")]
    CreateCollision,
    #[error("unmapped Telos execution halt: {0}")]
    UnmappedHalt(HaltReason),
}

type Request<'a, 'host> = TxRequest<'a, 'host, TelosEvmTypes, TxLegacy>;

fn prepare(req: &mut Request<'_, '_>) -> HandlerResult<(EvmEnv, TelosTxEnv)> {
    let ext = req.host.ext();
    let (Some(block), Some(context)) = (ext.block.clone(), ext.tx) else {
        return Err(HandlerError::external(LegacyExecutionError::MissingContext))
    };
    let tx = &*req.tx;
    let env = revm::context::TxEnv {
        caller: req.tx.signer(),
        gas_limit: tx.gas_limit,
        gas_price: tx.gas_price,
        kind: tx.to,
        value: tx.value,
        data: tx.input.clone(),
        nonce: tx.nonce,
        chain_id: tx.chain_id,
        ..Default::default()
    };
    Ok((block, TelosTxEnv::new(env).with_telos_context(context)))
}

fn execute(
    req: Request<'_, '_>,
    (env, tx): (EvmEnv, TelosTxEnv),
) -> HandlerResult<TxResult<TelosEvmTypes>> {
    let mut legacy = TelosEvmFactory.create_evm(LegacyDb(req.host.state_mut()), env);
    let result = legacy.transact_raw(tx).map_err(|error| match error {
        EVMError::Database(error) => HandlerError::Database(error.0),
        EVMError::Transaction(_) | EVMError::Header(_) => HandlerError::external(error),
        EVMError::Custom(_) | EVMError::CustomAny(_) => {
            HandlerError::Fatal(evm2::AnyError::new(error))
        }
    })?;
    drop(legacy);
    record_state(req.host.state_mut(), result.state)?;
    let output = result.result;
    let stop = match &output {
        ExecutionResult::Success { reason, .. } => match reason {
            SuccessReason::Stop => InstrStop::Stop,
            SuccessReason::Return => InstrStop::Return,
            SuccessReason::SelfDestruct => InstrStop::SelfDestruct,
        },
        ExecutionResult::Revert { .. } => InstrStop::Revert,
        ExecutionResult::Halt { reason, .. } => match reason {
            HaltReason::OutOfGas(reason) => match reason {
                OutOfGasError::Basic => InstrStop::OutOfGas,
                OutOfGasError::MemoryLimit => InstrStop::MemoryLimitOOG,
                OutOfGasError::Memory => InstrStop::MemoryOOG,
                OutOfGasError::Precompile => InstrStop::PrecompileOOG,
                OutOfGasError::InvalidOperand => InstrStop::InvalidOperandOOG,
                OutOfGasError::ReentrancySentry => InstrStop::ReentrancySentryOOG,
            },
            HaltReason::OpcodeNotFound => InstrStop::OpcodeNotFound,
            HaltReason::InvalidFEOpcode => InstrStop::InvalidFEOpcode,
            HaltReason::InvalidJump => InstrStop::InvalidJump,
            HaltReason::NotActivated => InstrStop::NotActivated,
            HaltReason::StackUnderflow => InstrStop::StackUnderflow,
            HaltReason::StackOverflow => InstrStop::StackOverflow,
            HaltReason::OutOfOffset => InstrStop::OutOfOffset,
            HaltReason::CreateCollision => InstrStop::CreateCollision,
            HaltReason::PrecompileError | HaltReason::PrecompileErrorWithContext(_) => {
                InstrStop::PrecompileError
            }
            HaltReason::NonceOverflow => InstrStop::NonceOverflow,
            HaltReason::CreateContractSizeLimit => InstrStop::CreateContractSizeLimit,
            HaltReason::CreateContractStartingWithEF => InstrStop::CreateContractStartingWithEF,
            HaltReason::CreateInitCodeSizeLimit => InstrStop::CreateInitCodeSizeLimit,
            HaltReason::StateChangeDuringStaticCall => InstrStop::StateChangeDuringStaticCall,
            HaltReason::CallNotAllowedInsideStatic => InstrStop::CallNotAllowedInsideStatic,
            HaltReason::OutOfFunds => InstrStop::OutOfFunds,
            HaltReason::CallTooDeep => InstrStop::CallTooDeep,
            HaltReason::OverflowPayment => {
                return Err(HandlerError::external(LegacyExecutionError::UnmappedHalt(
                    reason.clone(),
                )))
            }
        },
    };
    let gas = output.gas();
    let result = TxResult::<TelosEvmTypes> {
        status: output.is_success(),
        total_gas_spent: gas.total_gas_spent(),
        state_gas_spent: gas.state_gas_spent_final(),
        refunded: gas.inner_refunded(),
        floor_gas: gas.floor_gas(),
        stop,
        output: output.output().cloned().unwrap_or_default(),
        created_address: output.created_address(),
        ..Default::default()
    };
    // EVM2 takes receipt logs from its journal when it finalizes the transaction.
    for log in output.into_logs() {
        req.host.log(log);
    }
    Ok(result)
}

fn record_state(state: &mut State<'_>, changes: revm::state::EvmState) -> HandlerResult<()> {
    for (address, account) in changes {
        if !account.is_touched() {
            continue
        }
        if account.is_selfdestructed() {
            state.account(&address)?.mark_destructed();
            continue
        }
        if account.is_created() &&
            state
                .create_account(&address, &address, &U256::ZERO, evm2::EvmFeatures::empty())?
                .is_err()
        {
            return Err(HandlerError::external(LegacyExecutionError::CreateCollision))
        }
        {
            let mut handle = state.account(&address)?;
            handle.touch();
            let info = handle.get_or_insert();
            info.balance = account.info.balance;
            info.nonce = account.info.nonce;
            info.code_hash = account.info.code_hash;
            info.code = account.info.code.map(|code| Bytecode::new_raw(code.original_bytes()));
        }
        for (key, slot) in account.storage {
            if slot.is_changed() {
                state.storage_slot(&address, key)?.set(slot.present_value());
            }
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct LegacyDbError(#[from] DatabaseError);

impl DBErrorMarker for LegacyDbError {}

#[derive(Debug)]
struct LegacyDb<'a, 'db>(&'a mut State<'db>);

impl Database for LegacyDb<'_, '_> {
    type Error = LegacyDbError;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(self.0.account_info_untracked(&address)?.map(|info| AccountInfo {
            balance: info.balance,
            nonce: info.nonce,
            code_hash: info.code_hash,
            code: info.code.map(|code| revm::bytecode::Bytecode::new_raw(code.original_bytes())),
            ..Default::default()
        }))
    }

    fn code_by_hash(&mut self, hash: B256) -> Result<revm::bytecode::Bytecode, Self::Error> {
        let code = self.0.overlay_db_mut().get_code_by_hash(&hash)?;
        Ok(revm::bytecode::Bytecode::new_raw(code.original_bytes()))
    }

    fn storage(&mut self, address: Address, key: U256) -> Result<U256, Self::Error> {
        Ok(self.0.storage_slot_untracked(&address, &key)?)
    }

    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        Ok(self.0.overlay_db_mut().get_block_hash(&U256::from(number))?)
    }
}
