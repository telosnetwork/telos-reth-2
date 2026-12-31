//! Telos-aware stored block execution.

use crate::{
    engine::recover_telos_sender,
    evm::TelosEvmConfig,
    evm2_adapter::{legacy_env, TelosEvmTypes, TelosExecutorFactory},
    execution::TelosBlockExecutionSchedule,
    sidecar::TelosExecutionSidecar,
};
use alloy_consensus::{transaction::Recovered, Header};
use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use alloy_primitives::{Address, B256};
use evm2::{
    block::ethereum::EthBlockRules,
    evm::{Bal, DynDatabase, PendingState},
    Evm,
};
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_ethereum_primitives::{Block, Receipt, TransactionSigned};
use reth_evm::{
    BlockAssembler, BlockAssemblerInput, BlockExecutionError, BlockExecutionOutput, BlockExecutor,
    BlockExecutorFactory, BundleState, ExecutorTx, GasOutput, RecoveredTx, StateUpdate,
};
use reth_evm_ethereum::{
    EthBlockExecutionCtx, EthBlockExecutor, EthBlockExecutorFactory, EthEvmEnv, RethReceiptBuilder,
};
use reth_execution_types::BlockExecutionResult;
use reth_telos_rpc_engine_api::{compare::reconcile_evm2_state_diffs, convert_receipts};
use std::sync::Arc;

/// Block execution context bound to a durable, validated native sidecar.
#[derive(Clone, Debug)]
pub struct TelosBlockExecutionCtx<'a> {
    /// Standard Ethereum block context used for system calls and block-level accounting.
    pub ethereum: EthBlockExecutionCtx<'a>,
    /// Per-transaction native execution schedule.
    pub schedule: Arc<TelosBlockExecutionSchedule>,
    /// Exact sidecar whose state and receipt records validate this block.
    pub sidecar: Arc<TelosExecutionSidecar>,
}

/// Factory for Telos-aware block executors.
#[derive(Clone, Debug)]
pub struct TelosBlockExecutorFactory<C> {
    inner: EthBlockExecutorFactory<RethReceiptBuilder, C, TelosExecutorFactory>,
}

impl<C> TelosBlockExecutorFactory<C> {
    /// Creates a factory for the given chain specification.
    pub const fn new(chain_spec: Arc<C>) -> Self {
        Self {
            inner: EthBlockExecutorFactory::new_with_evm_factory(chain_spec, TelosExecutorFactory),
        }
    }
}

impl<C> BlockExecutorFactory for TelosBlockExecutorFactory<C>
where
    C: EthChainSpec<Header = Header> + EthereumHardforks + Hardforks + 'static,
{
    type EvmFactory = TelosExecutorFactory;
    type EvmTypes = TelosEvmTypes;
    type Transaction = TransactionSigned;
    type Receipt = Receipt;
    type Evm<'a> = Evm<'a, TelosEvmTypes>;
    type EvmEnv = EthEvmEnv<TelosEvmTypes>;
    type ExecutionCtx<'a>
        = TelosBlockExecutionCtx<'a>
    where
        Self: 'a;
    type Executor<'a>
        = TelosBlockExecutor<'a>
    where
        Self: 'a;

    fn evm_factory(&self) -> &Self::EvmFactory {
        self.inner.evm_factory()
    }

    fn evm_with_env<'a, DB>(&self, db: DB, env: Self::EvmEnv) -> Self::Evm<'a>
    where
        DB: DynDatabase + 'a,
    {
        self.inner.evm_with_env(db, env)
    }

    fn create_executor<'a>(
        &'a self,
        mut evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        let spec = evm.spec_id();
        let chain_id = evm.version().chain_id;
        let block = evm.block();
        let chain_spec = self.inner.chain_spec();
        let mut rules = EthBlockRules::new(
            chain_spec.as_ref(),
            block.number.to::<u64>(),
            chain_spec.deposit_contract().map(|contract| contract.address),
        );
        // Telos has no proof-of-work subsidy. Keep the canonical pre-Paris opcode table.
        rules.base_block_reward = None;
        evm.ext_mut().block = u64::try_from(block.basefee)
            .ok()
            .and_then(|base_fee| legacy_env(spec, chain_id, block, base_fee));
        let inner = EthBlockExecutor::new_with_rules(
            evm,
            ctx.ethereum,
            rules,
            RethReceiptBuilder::default(),
        );
        TelosBlockExecutor { inner, schedule: ctx.schedule, sidecar: ctx.sidecar }
    }
}

/// Executor wrapper that attaches authenticated Telos context before every transaction.
#[expect(missing_debug_implementations)]
pub struct TelosBlockExecutor<'a> {
    inner: EthBlockExecutor<'a, TelosEvmTypes>,
    schedule: Arc<TelosBlockExecutionSchedule>,
    sidecar: Arc<TelosExecutionSidecar>,
}

impl<'a> BlockExecutor for TelosBlockExecutor<'a> {
    type Transaction = TransactionSigned;
    type Receipt = Receipt;
    type Evm = Evm<'a, TelosEvmTypes>;
    type TransactionResultWithState =
        <EthBlockExecutor<'a, TelosEvmTypes> as BlockExecutor>::TransactionResultWithState;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.inner.set_state_hook(hook)
    }

    fn convert_block_access_list(_: &BlockAccessList) -> Result<Bal, BlockExecutionError> {
        Err(BlockExecutionError::msg(
            "Telos requires sequential execution without an EIP-7928 block access list",
        ))
    }

    fn set_block_access_list(&mut self, bal: Arc<Bal>) {
        self.inner.set_block_access_list(bal);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.inner.set_block_access_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        self.inner.enable_block_access_list_builder();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.inner.take_block_access_list()
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        if self.inner.evm().ext().block.is_none() {
            return Err(BlockExecutionError::msg("unsupported Telos legacy block environment"))
        }
        self.inner.apply_pre_execution_changes()
    }

    fn into_state(self) -> BundleState {
        self.inner.into_state()
    }

    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        self.inner.validate_transaction_gas_limit(gas_limit)
    }

    fn execute_transaction_without_commit(
        &mut self,
        tx: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let transaction_index = self.inner.receipts().len();
        let transaction_boundary = u64::try_from(transaction_index)
            .map_err(|_| BlockExecutionError::msg("Telos transaction boundary exceeds u64"))?;
        let creates = self
            .sidecar
            .envelope()
            .extra_fields
            .new_addresses_using_create
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("missing new_addresses_using_create"))?;
        for (_, value) in creates.iter().filter(|(boundary, _)| *boundary == transaction_boundary) {
            let address = Address::from_word(B256::from(*value));
            let state = self.inner.evm_mut().state_mut();
            if state.account_info_untracked(&address).map_err(BlockExecutionError::other)?.is_none()
            {
                let mut pending = PendingState::default();
                pending.insert_account(
                    address,
                    None,
                    Some(evm2::evm::AccountInfo::default().with_nonce(1)),
                );
                self.inner.commit_pending_state(&pending);
            }
        }

        let (_, recovered) = tx.into_parts();
        let signer = recover_telos_sender(recovered.tx()).map_err(BlockExecutionError::other)?;
        let context = self
            .schedule
            .context_for_transaction(transaction_index)
            .map_err(BlockExecutionError::other)?;
        self.inner.evm_mut().ext_mut().tx = Some(context);
        let tx_env = recovered.tx().clone().into();
        let result = self.inner.execute_transaction_without_commit((
            Recovered::new_unchecked(tx_env, signer),
            Recovered::new_unchecked(recovered.tx(), signer),
        ));
        self.inner.evm_mut().ext_mut().tx = None;
        result
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        self.inner.commit_transaction(output)
    }

    fn receipts(&self) -> &[Receipt] {
        self.inner.receipts()
    }

    fn finish_with_block_access_list(
        mut self,
    ) -> Result<(BlockExecutionOutput<Receipt>, Option<BlockAccessList>), BlockExecutionError> {
        let post = self.inner.inner.apply_post_execution_changes(0)?;
        let result = BlockExecutionResult {
            receipts: std::mem::take(&mut self.inner.inner.receipts),
            gas_used: post.gas_used,
            blob_gas_used: post.blob_gas_used,
            requests: post.requests,
        };
        let envelope = self.sidecar.envelope();
        let fields = &envelope.extra_fields;
        let expected = fields
            .receipts
            .as_deref()
            .ok_or_else(|| BlockExecutionError::msg("missing validated receipts"))?;
        let expected = convert_receipts(expected).map_err(BlockExecutionError::other)?;
        TelosEvmConfig::<reth_chainspec::ChainSpec>::validate_execution_result(
            envelope.block_hash,
            envelope.gas_used,
            &expected,
            &result,
        )
        .map_err(BlockExecutionError::other)?;
        let bundle = self.inner.block_state().clone().into_bundle();
        let pending = reconcile_evm2_state_diffs(self.inner.evm_mut().state_mut(), &bundle, fields)
            .map_err(BlockExecutionError::other)?;
        let state = if pending.is_empty() {
            bundle
        } else {
            self.inner.commit_pending_state(&pending);
            self.inner.into_state()
        };

        Ok((BlockExecutionOutput::new(result, state), None))
    }
}

/// Payload building is unsupported because Telos blocks require authoritative native sidecars.
#[derive(Clone, Copy, Debug, Default)]
pub struct TelosBlockAssembler;

impl<F> BlockAssembler<F> for TelosBlockAssembler
where
    F: BlockExecutorFactory<Transaction = TransactionSigned, Receipt = Receipt>,
{
    type Block = Block;

    fn assemble_block(
        &self,
        _input: BlockAssemblerInput<'_, '_, F>,
    ) -> Result<Self::Block, BlockExecutionError> {
        Err(BlockExecutionError::msg(
            "Telos payload building is disabled; blocks require authenticated native sidecars",
        ))
    }
}
