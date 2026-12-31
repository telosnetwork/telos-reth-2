//! Telos EVM configuration and authenticated post-execution reconciliation.

use crate::{
    block::{TelosBlockAssembler, TelosBlockExecutionCtx, TelosBlockExecutorFactory},
    engine::recover_telos_sender,
    evm2_adapter::TelosExecutorFactory,
    execution::{TelosBlockExecutionSchedule, TelosScheduleError},
    sidecar::{
        validate_accepted_sidecar_continuity, validate_sidecar_continuity,
        ProviderTelosSidecarStore, TelosChainIdentity, TelosExecutionAnchor, TelosExecutionSidecar,
        TelosSidecarError, TelosSidecarStore,
    },
};

use alloy_consensus::{Header, EMPTY_ROOT_HASH};
use alloy_eips::Decodable2718;
use alloy_primitives::{Bytes, B256, U256};
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_ethereum_primitives::{Block, EthPrimitives, Receipt};
use reth_evm::{
    ConfigureEngineEvm, ConfigureEvm, EvmEnvFor, ExecutableTxIterator, ExecutionCtxFor,
    NextBlockEnvAttributes,
};
use reth_evm_ethereum::{EthBlockExecutionCtx, EthEvmConfig, ExecutableRecoveredTx};
use reth_execution_types::BlockExecutionResult;
use reth_node_api::{FullNodeTypes, NodeTypes};
use reth_node_builder::{components::ExecutorBuilder, BuilderContext};
use reth_primitives_traits::{Recovered, SealedBlock, SealedHeader, SignedTransaction, TxTy};
use reth_storage_errors::any::AnyError;
use reth_telos_rpc_engine_api::{
    payload::TelosExecutionData, structs::TelosExecutionMetadataV3,
    validate_extra_fields_for_payload,
};
use std::{borrow::Cow, convert::Infallible, sync::Arc};

/// Telos EVM configuration failed before execution could start.
#[derive(Debug, thiserror::Error)]
pub enum TelosEvmConfigError {
    /// Stock Ethereum environment construction is infallible for this configuration.
    #[error("unexpected infallible Ethereum EVM configuration error")]
    Infallible(#[from] Infallible),
    /// Payload validation did not attach versioned execution metadata.
    #[error("missing validated Telos execution metadata")]
    MissingExecutionMetadata,
    /// Native execution boundaries cannot be represented deterministically.
    #[error(transparent)]
    Schedule(#[from] TelosScheduleError),
    /// Durable sidecar storage or integrity validation failed.
    #[error(transparent)]
    Sidecar(#[from] TelosSidecarError),
    /// Engine metadata does not bind the exact payload execution environment.
    #[error(transparent)]
    ExtraFields(#[from] reth_telos_rpc_engine_api::ExtraFieldsError),
    /// Engine execution attempted to bypass precommitted sidecar ingress.
    #[error("missing durable Telos execution sidecar for payload {0}")]
    MissingDurableSidecar(B256),
    /// Durable bytes for this payload differ from the authenticated Engine request.
    #[error(
        "durable Telos execution sidecar mismatch for payload {block_hash}: stored {stored}, requested {requested}"
    )]
    DurableSidecarMismatch {
        /// Payload hash.
        block_hash: B256,
        /// Previously committed canonical digest.
        stored: B256,
        /// Digest of this Engine request.
        requested: B256,
    },
    /// A stored block cannot be replayed because it is outside the sidecar-covered range.
    #[error(
        "Telos block {block_number} ({block_hash}) is not after execution anchor {anchor_number}"
    )]
    BlockPrecedesExecutionAnchor {
        /// Candidate block number.
        block_number: u64,
        /// Candidate block hash.
        block_hash: B256,
        /// Snapshot anchor block number.
        anchor_number: u64,
    },
    /// Durable sidecar identity disagrees with the stored block.
    #[error(
        "durable Telos sidecar binding mismatch for block {block_hash} field {field}: expected {expected}, got {actual}"
    )]
    StoredBlockBindingMismatch {
        /// Stored block hash.
        block_hash: B256,
        /// Mismatching field.
        field: &'static str,
        /// Value derived from the stored block.
        expected: String,
        /// Value read from the sidecar.
        actual: String,
    },
    /// Telos cannot synthesize blocks without native consensus metadata.
    #[error("Telos payload building is disabled; blocks require authenticated native sidecars")]
    PayloadBuildingDisabled,
    /// Speculative block-access-list execution cannot preserve Telos transaction ordering.
    #[error(
        "Telos rejects EIP-7928 block access lists; native sidecars require sequential execution"
    )]
    BlockAccessListUnsupported,
    /// Locally generated receipts differ from the authenticated Telos receipt record.
    #[error("local receipts do not match the authenticated receipts for block {0}")]
    ReceiptMismatch(B256),
    /// Locally consumed gas differs from the authenticated block result.
    #[error(
        "local gas used does not match the authenticated result for block {block_hash}: expected {expected}, got {actual}"
    )]
    ExecutionGasUsedMismatch {
        /// Mismatching block.
        block_hash: B256,
        /// Authenticated gas used.
        expected: u64,
        /// Locally executed gas used.
        actual: u64,
    },
}

/// Telos wrapper around the stock Ethereum EVM configuration.
#[derive(Clone)]
pub struct TelosEvmConfig<C> {
    inner: EthEvmConfig<C, TelosExecutorFactory>,
    executor_factory: TelosBlockExecutorFactory<C>,
    block_assembler: TelosBlockAssembler,
    sidecar_store: Arc<dyn TelosSidecarStore>,
    execution_anchor: TelosExecutionAnchor,
}

impl<C> std::fmt::Debug for TelosEvmConfig<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelosEvmConfig")
            .field("execution_anchor", &self.execution_anchor)
            .finish_non_exhaustive()
    }
}

impl<C> TelosEvmConfig<C> {
    /// Creates a Telos EVM configuration.
    pub fn new(
        chain_spec: Arc<C>,
        sidecar_store: Arc<dyn TelosSidecarStore>,
        execution_anchor: TelosExecutionAnchor,
    ) -> Self {
        Self {
            inner: EthEvmConfig::new_with_evm_factory(chain_spec.clone(), TelosExecutorFactory),
            executor_factory: TelosBlockExecutorFactory::new(chain_spec),
            block_assembler: TelosBlockAssembler,
            sidecar_store,
            execution_anchor,
        }
    }

    fn durable_sidecar_for_payload(
        &self,
        payload: &TelosExecutionData,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        self.validate_payload_metadata(payload)?;
        let requested = TelosExecutionSidecar::new(
            self.sidecar_store.chain_identity(),
            payload.inner.payload.as_v1().block_number,
            payload.inner.payload.block_hash(),
            payload.inner.parent_hash(),
            u64::try_from(payload.inner.payload.transactions().len())
                .map_err(|_| TelosSidecarError::TransactionCountOverflow(u64::MAX))?,
            payload.inner.payload.as_v1().gas_used,
            payload.extra_fields.clone(),
        )?;
        let block_hash = requested.envelope().block_hash;
        let stored = self
            .sidecar_store
            .get_engine_by_hash(block_hash)?
            .ok_or(TelosEvmConfigError::MissingDurableSidecar(block_hash))?;
        if stored.digest() != requested.digest() ||
            stored.canonical_bytes() != requested.canonical_bytes()
        {
            return Err(TelosEvmConfigError::DurableSidecarMismatch {
                block_hash,
                stored: stored.digest(),
                requested: requested.digest(),
            })
        }
        validate_sidecar_continuity(self.sidecar_store.as_ref(), &self.execution_anchor, &stored)?;
        Ok(stored)
    }

    fn validate_payload_metadata<'a>(
        &self,
        payload: &'a TelosExecutionData,
    ) -> Result<&'a TelosExecutionMetadataV3, TelosEvmConfigError> {
        validate_extra_fields_for_payload(
            &payload.extra_fields,
            payload.inner.payload.transactions().len(),
            payload.inner.payload.as_v1().gas_used,
            payload.inner.payload.as_v1().base_fee_per_gas,
            payload.inner.payload.block_hash(),
            payload.inner.parent_hash(),
        )?;
        payload.extra_fields.execution.as_ref().ok_or(TelosEvmConfigError::MissingExecutionMetadata)
    }

    fn execution_base_fee(
        execution: &TelosExecutionMetadataV3,
    ) -> Result<u64, TelosEvmConfigError> {
        u64::try_from(execution.execution_base_fee)
            .map_err(|_| TelosScheduleError::ExecutionBaseFeeOverflow.into())
    }

    pub(crate) fn validate_execution_result(
        block_hash: B256,
        expected_gas_used: u64,
        expected_receipts: &[Receipt],
        result: &BlockExecutionResult<Receipt>,
    ) -> Result<(), TelosEvmConfigError> {
        if result.receipts != expected_receipts {
            return Err(TelosEvmConfigError::ReceiptMismatch(block_hash))
        }
        if result.gas_used != expected_gas_used {
            return Err(TelosEvmConfigError::ExecutionGasUsedMismatch {
                block_hash,
                expected: expected_gas_used,
                actual: result.gas_used,
            })
        }
        Ok(())
    }

    fn durable_sidecar_for_header(
        &self,
        header: &Header,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        self.durable_sidecar_for_header_with_policy(header, false)
    }

    fn durable_sidecar_for_engine_header(
        &self,
        header: &Header,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        self.durable_sidecar_for_header_with_policy(header, true)
    }

    fn durable_sidecar_for_header_with_policy(
        &self,
        header: &Header,
        engine_buffered: bool,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        let block_hash = header.hash_slow();
        let sidecar = if engine_buffered {
            self.sidecar_store.get_engine_by_hash(block_hash)?
        } else {
            self.sidecar_store.get_accepted_by_hash(block_hash)?
        }
        .ok_or(TelosEvmConfigError::MissingDurableSidecar(block_hash))?;
        if engine_buffered {
            validate_sidecar_continuity(
                self.sidecar_store.as_ref(),
                &self.execution_anchor,
                &sidecar,
            )?;
        } else {
            validate_accepted_sidecar_continuity(
                self.sidecar_store.as_ref(),
                &self.execution_anchor,
                &sidecar,
            )?;
        }
        let envelope = sidecar.envelope();
        let bindings = [
            ("block_number", header.number.to_string(), envelope.block_number.to_string()),
            ("block_hash", block_hash.to_string(), envelope.block_hash.to_string()),
            ("parent_hash", header.parent_hash.to_string(), envelope.parent_hash.to_string()),
            ("gas_used", header.gas_used.to_string(), envelope.gas_used.to_string()),
        ];
        for (field, expected, actual) in bindings {
            if expected != actual {
                return Err(TelosEvmConfigError::StoredBlockBindingMismatch {
                    block_hash,
                    field,
                    expected,
                    actual,
                })
            }
        }
        Ok(sidecar)
    }

    fn durable_sidecar_for_block(
        &self,
        block: &SealedBlock<Block>,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        self.durable_sidecar_for_block_with_policy(block, false)
    }

    fn durable_sidecar_for_engine_block(
        &self,
        block: &SealedBlock<Block>,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        self.durable_sidecar_for_block_with_policy(block, true)
    }

    fn durable_sidecar_for_block_with_policy(
        &self,
        block: &SealedBlock<Block>,
        engine_buffered: bool,
    ) -> Result<TelosExecutionSidecar, TelosEvmConfigError> {
        let block_number = block.header().number;
        let block_hash = block.hash();
        if block.header().block_access_list_hash.is_some() {
            return Err(TelosEvmConfigError::BlockAccessListUnsupported)
        }
        if block_number <= self.execution_anchor.parent_block_number {
            return Err(TelosEvmConfigError::BlockPrecedesExecutionAnchor {
                block_number,
                block_hash,
                anchor_number: self.execution_anchor.parent_block_number,
            })
        }
        let sidecar = if engine_buffered {
            self.sidecar_store.get_engine_by_hash(block_hash)?
        } else {
            self.sidecar_store.get_accepted_by_hash(block_hash)?
        }
        .ok_or(TelosEvmConfigError::MissingDurableSidecar(block_hash))?;
        if engine_buffered {
            validate_sidecar_continuity(
                self.sidecar_store.as_ref(),
                &self.execution_anchor,
                &sidecar,
            )?;
        } else {
            validate_accepted_sidecar_continuity(
                self.sidecar_store.as_ref(),
                &self.execution_anchor,
                &sidecar,
            )?;
        }
        let envelope = sidecar.envelope();
        let bindings = [
            ("block_number", block_number.to_string(), envelope.block_number.to_string()),
            ("block_hash", block_hash.to_string(), envelope.block_hash.to_string()),
            (
                "parent_hash",
                block.header().parent_hash.to_string(),
                envelope.parent_hash.to_string(),
            ),
            (
                "transaction_count",
                block.body().transactions.len().to_string(),
                envelope.transaction_count.to_string(),
            ),
            ("gas_used", block.header().gas_used.to_string(), envelope.gas_used.to_string()),
        ];
        for (field, expected, actual) in bindings {
            if expected != actual {
                return Err(TelosEvmConfigError::StoredBlockBindingMismatch {
                    block_hash,
                    field,
                    expected,
                    actual,
                })
            }
        }
        Ok(sidecar)
    }

    fn block_execution_context<'a>(
        &self,
        ethereum: EthBlockExecutionCtx<'a>,
        sidecar: TelosExecutionSidecar,
    ) -> Result<TelosBlockExecutionCtx<'a>, TelosEvmConfigError> {
        let execution = sidecar
            .envelope()
            .extra_fields
            .execution
            .as_ref()
            .ok_or(TelosEvmConfigError::MissingExecutionMetadata)?;
        let schedule = Arc::new(TelosBlockExecutionSchedule::from_metadata(execution)?);
        Ok(TelosBlockExecutionCtx { ethereum, schedule, sidecar: Arc::new(sidecar) })
    }
}

impl<C> ConfigureEvm for TelosEvmConfig<C>
where
    C: EthereumHardforks + EthChainSpec<Header = Header> + Hardforks + 'static,
{
    type Primitives = EthPrimitives;
    type Error = TelosEvmConfigError;
    type NextBlockEnvCtx = NextBlockEnvAttributes;
    type BlockExecutorFactory = TelosBlockExecutorFactory<C>;
    type BlockAssembler = TelosBlockAssembler;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.block_assembler
    }

    fn evm_env(&self, header: &Header) -> Result<EvmEnvFor<Self>, Self::Error> {
        let mut env = self.inner.evm_env(header)?;
        if header.number > self.execution_anchor.parent_block_number {
            let sidecar = self.durable_sidecar_for_header(header)?;
            let execution = sidecar
                .envelope()
                .extra_fields
                .execution
                .as_ref()
                .ok_or(TelosEvmConfigError::MissingExecutionMetadata)?;
            env.block.basefee = U256::from(Self::execution_base_fee(execution)?);
        }
        Ok(env)
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &NextBlockEnvAttributes,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        Ok(self.inner.next_evm_env(parent, attributes)?)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<Block>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>
    where
        Self: 'a,
    {
        let sidecar = self.durable_sidecar_for_block(block)?;
        self.block_execution_context(self.inner.context_for_block(block)?, sidecar)
    }

    fn context_for_next_block(
        &self,
        _parent: &SealedHeader<Header>,
        _attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        Err(TelosEvmConfigError::PayloadBuildingDisabled)
    }

    fn recover_block_transaction(
        &self,
        transaction: reth_ethereum_primitives::TransactionSigned,
    ) -> Result<
        Recovered<reth_ethereum_primitives::TransactionSigned>,
        reth_execution_errors::BlockExecutionError,
    > {
        let signer = recover_telos_sender(&transaction)
            .map_err(reth_execution_errors::BlockExecutionError::other)?;
        Ok(Recovered::new_unchecked(transaction, signer))
    }
}

impl<C> ConfigureEngineEvm<TelosExecutionData> for TelosEvmConfig<C>
where
    C: EthereumHardforks + EthChainSpec<Header = Header> + Hardforks + 'static,
{
    fn evm_env_for_payload(
        &self,
        payload: &TelosExecutionData,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        let execution = self.validate_payload_metadata(payload)?;
        let mut env = self.inner.evm_env_for_payload(&payload.inner)?;
        env.block.basefee = U256::from(Self::execution_base_fee(execution)?);
        Ok(env)
    }

    fn evm_env_for_engine_block(&self, header: &Header) -> Result<EvmEnvFor<Self>, Self::Error> {
        let mut env = self.inner.evm_env(header)?;
        if header.number > self.execution_anchor.parent_block_number {
            let sidecar = self.durable_sidecar_for_engine_header(header)?;
            let execution = sidecar
                .envelope()
                .extra_fields
                .execution
                .as_ref()
                .ok_or(TelosEvmConfigError::MissingExecutionMetadata)?;
            env.block.basefee = U256::from(Self::execution_base_fee(execution)?);
        }
        Ok(env)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a TelosExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        let sidecar = self.durable_sidecar_for_payload(payload)?;
        let ethereum = EthBlockExecutionCtx {
            tx_count_hint: Some(payload.inner.payload.transactions().len()),
            parent_hash: payload.inner.parent_hash(),
            parent_beacon_block_root: payload.inner.sidecar.parent_beacon_block_root(),
            ommers: &[],
            withdrawals: payload
                .inner
                .payload
                .withdrawals()
                .map(|withdrawals| Cow::Borrowed(withdrawals.as_slice())),
            extra_data: payload.inner.payload.as_v1().extra_data.clone(),
            slot_number: payload.inner.payload.as_v4().map(|v4| v4.slot_number),
        };
        self.block_execution_context(ethereum, sidecar)
    }

    fn context_for_engine_block<'a>(
        &self,
        block: &'a SealedBlock<Block>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>
    where
        Self: 'a,
    {
        let sidecar = self.durable_sidecar_for_engine_block(block)?;
        self.block_execution_context(self.inner.context_for_block(block)?, sidecar)
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &TelosExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        self.durable_sidecar_for_payload(payload)?;
        let txs = payload.inner.payload.transactions().clone();
        let convert = |encoded: Bytes| {
            let tx = TxTy::<Self::Primitives>::decode_2718_exact(encoded.as_ref())
                .map_err(AnyError::new)?;
            let signer = recover_telos_sender(&tx).map_err(AnyError::new)?;
            Ok::<_, AnyError>(ExecutableRecoveredTx::new(tx.with_signer(signer)))
        };
        Ok((txs, convert))
    }

    fn state_root_matches(&self, _computed: B256, expected: B256) -> bool {
        // Both Engine payloads and sidecar-gated stored blocks carry Telos's historical placeholder
        // root. Stored execution cannot reach this check without an exact durable sidecar.
        expected == EMPTY_ROOT_HASH
    }
}

/// Telos EVM/executor builder.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct TelosExecutorBuilder {
    execution_anchor: TelosExecutionAnchor,
}

impl TelosExecutorBuilder {
    /// Creates an executor builder bound to a trusted snapshot anchor.
    pub const fn new(execution_anchor: TelosExecutionAnchor) -> Self {
        Self { execution_anchor }
    }
}

impl<Types, Node> ExecutorBuilder<Node> for TelosExecutorBuilder
where
    Types: NodeTypes<
        ChainSpec: Hardforks + EthereumHardforks + EthChainSpec<Header = Header>,
        Primitives = EthPrimitives,
    >,
    Node: FullNodeTypes<Types = Types>,
{
    type EVM = TelosEvmConfig<Types::ChainSpec>;

    async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
        let chain_spec = ctx.chain_spec();
        let chain = TelosChainIdentity {
            chain_id: chain_spec.chain().id(),
            genesis_hash: chain_spec.genesis_hash(),
        };
        self.execution_anchor.validate_for_chain(chain)?;
        let store: Arc<dyn TelosSidecarStore> =
            Arc::new(ProviderTelosSidecarStore::new(ctx.provider().clone(), chain));
        Ok(TelosEvmConfig::new(chain_spec, store, self.execution_anchor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chainspec::TELOS_MAINNET,
        sidecar::{InMemoryTelosSidecarStore, TELOS_EXECUTION_ANCHOR_VERSION},
    };
    use alloy_consensus::{BlockBody, SignableTransaction, TxLegacy, TxType};
    use alloy_genesis::Genesis;
    use alloy_primitives::{hex, keccak256, Address, Log, Signature, TxKind, U256};
    use alloy_rpc_types_engine::ExecutionPayloadV1;
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use reth_chainspec::{Chain, ChainSpec};
    use reth_evm::{BlockExecutor, BlockExecutorFactory};
    use reth_primitives_traits::{Block as _, RecoveredBlock};
    use reth_telos_rpc_engine_api::structs::{
        TelosAccountTableRow, TelosEngineApiExtraFields, TelosExecutionChange,
        TelosExecutionMetadataV3, TelosExtraFieldReceipt, TelosReceiptType,
        TELOS_EXECUTION_METADATA_VERSION,
    };

    fn empty_payload() -> ExecutionPayloadV1 {
        ExecutionPayloadV1 {
            parent_hash: Default::default(),
            fee_recipient: Default::default(),
            state_root: Default::default(),
            receipts_root: Default::default(),
            logs_bloom: Default::default(),
            prev_randao: Default::default(),
            block_number: 0,
            gas_limit: 0,
            gas_used: 0,
            timestamp: 0,
            extra_data: Default::default(),
            base_fee_per_gas: Default::default(),
            block_hash: Default::default(),
            transactions: Vec::new(),
        }
    }

    fn chain_three_transaction(
        sender: Address,
        recipient: Address,
        nonce: u64,
    ) -> reth_ethereum_primitives::TransactionSigned {
        let mut s = [0u8; 32];
        s[..20].copy_from_slice(sender.as_slice());
        TxLegacy {
            chain_id: Some(3),
            nonce,
            gas_price: 100,
            gas_limit: 25_000,
            to: TxKind::Call(recipient),
            ..Default::default()
        }
        .into_signed(Signature::new(U256::MAX, U256::from_be_bytes(s), false))
        .into()
    }

    fn receipt(success: bool, cumulative_gas_used: u64) -> Receipt {
        Receipt { tx_type: TxType::Legacy, success, cumulative_gas_used, logs: Vec::new() }
    }

    #[test]
    fn rejects_authenticated_receipts_that_differ_from_local_execution() {
        let block_hash = B256::repeat_byte(0x44);
        let expected = vec![receipt(true, 21_000)];
        let result = BlockExecutionResult {
            receipts: vec![receipt(false, 21_000)],
            gas_used: 21_000,
            ..Default::default()
        };

        let err = TelosEvmConfig::<ChainSpec>::validate_execution_result(
            block_hash, 21_000, &expected, &result,
        )
        .unwrap_err();

        assert!(matches!(err, TelosEvmConfigError::ReceiptMismatch(hash) if hash == block_hash));
        assert!(!result.receipts[0].success);
    }

    #[test]
    fn rejects_authenticated_gas_that_differs_from_local_execution() {
        let block_hash = B256::repeat_byte(0x55);
        let receipts = vec![receipt(true, 21_000)];
        let result = BlockExecutionResult {
            receipts: receipts.clone(),
            gas_used: 20_999,
            ..Default::default()
        };

        let err = TelosEvmConfig::<ChainSpec>::validate_execution_result(
            block_hash, 21_000, &receipts, &result,
        )
        .unwrap_err();

        assert!(matches!(
            err,
            TelosEvmConfigError::ExecutionGasUsedMismatch {
                block_hash: hash,
                expected: 21_000,
                actual: 20_999,
            } if hash == block_hash
        ));
    }

    #[test]
    fn placeholder_state_root_is_bypassed_for_payload_and_sidecar_gated_replay() {
        let chain_spec = Arc::new(
            ChainSpec::builder().chain(Chain::from_id(40)).genesis(Genesis::default()).build(),
        );
        let chain = TelosChainIdentity { chain_id: 40, genesis_hash: chain_spec.genesis_hash() };
        let anchor = TelosExecutionAnchor {
            version: TELOS_EXECUTION_ANCHOR_VERSION,
            chain,
            parent_block_number: 0,
            parent_block_hash: B256::ZERO,
            starting_gas_price: Default::default(),
            starting_revision: 0,
        };
        let config = TelosEvmConfig::new(
            chain_spec,
            Arc::new(InMemoryTelosSidecarStore::new(chain)),
            anchor,
        );
        let computed = B256::repeat_byte(0x11);
        assert!(ConfigureEngineEvm::<TelosExecutionData>::state_root_matches(
            &config,
            computed,
            EMPTY_ROOT_HASH,
        ));
        assert!(!ConfigureEngineEvm::<TelosExecutionData>::state_root_matches(
            &config,
            computed,
            B256::repeat_byte(0x22),
        ));
    }

    #[test]
    fn empty_first_child_does_not_create_an_ethereum_block_reward() {
        let chain_spec = TELOS_MAINNET.clone();
        let chain = TelosChainIdentity { chain_id: 40, genesis_hash: chain_spec.genesis_hash() };
        let parent_block_number = 479_294_328;
        let parent_hash = B256::from_slice(&alloy_primitives::hex!(
            "7d62876c8248867708f934b13184ff03440c2b4447a0434562c10bbc783bef51"
        ));
        let block_number = parent_block_number + 1;
        let block_hash = B256::repeat_byte(0x92);
        let base_fee = U256::from(7);
        let anchor = TelosExecutionAnchor {
            version: TELOS_EXECUTION_ANCHOR_VERSION,
            chain,
            parent_block_number,
            parent_block_hash: parent_hash,
            starting_gas_price: base_fee,
            starting_revision: 0,
        };

        let mut execution_payload = empty_payload();
        execution_payload.parent_hash = parent_hash;
        execution_payload.state_root = EMPTY_ROOT_HASH;
        execution_payload.block_number = block_number;
        execution_payload.gas_limit = u64::MAX;
        execution_payload.timestamp = 1_754_000_000;
        execution_payload.base_fee_per_gas = base_fee;
        execution_payload.block_hash = block_hash;
        let extra_fields = TelosEngineApiExtraFields {
            statediffs_account: Some(Vec::new()),
            statediffs_accountstate: Some(Vec::new()),
            execution: Some(TelosExecutionMetadataV3 {
                version: TELOS_EXECUTION_METADATA_VERSION,
                block_hash,
                parent_hash,
                transaction_count: 0,
                execution_base_fee: base_fee,
                starting_gas_price: base_fee,
                starting_revision: 0,
                gas_price_changes: Vec::new(),
                revision_changes: Vec::new(),
            }),
            new_addresses_using_create: Some(Vec::new()),
            new_addresses_using_openwallet: Some(Vec::new()),
            receipts: Some(Vec::new()),
            ..Default::default()
        };
        let payload = TelosExecutionData::new(
            alloy_rpc_types_engine::ExecutionData {
                payload: execution_payload.into(),
                sidecar: alloy_rpc_types_engine::ExecutionPayloadSidecar::none(),
            },
            extra_fields.clone(),
        );
        let sidecar = TelosExecutionSidecar::new(
            chain,
            block_number,
            block_hash,
            parent_hash,
            0,
            0,
            extra_fields,
        )
        .unwrap();
        let store = Arc::new(InMemoryTelosSidecarStore::new(chain));
        store.validate_and_mark_dispatched(&anchor, &sidecar).unwrap();
        let config = TelosEvmConfig::new(chain_spec, store, anchor);

        let initial_zero_balance = U256::from(0x23fd_d711_b3cc_6713_u64);
        let mut database = InMemoryDB::default();
        database.insert_account_info(
            &Address::ZERO,
            AccountInfo { balance: initial_zero_balance, ..Default::default() },
        );
        let env = <TelosEvmConfig<ChainSpec> as ConfigureEngineEvm<TelosExecutionData>>::
            evm_env_for_payload(&config, &payload)
            .unwrap();
        let ctx = <TelosEvmConfig<ChainSpec> as ConfigureEngineEvm<TelosExecutionData>>::
            context_for_payload(&config, &payload)
            .unwrap();
        let evm = config.block_executor_factory().evm_with_env(database, env);
        let mut executor = config.block_executor_factory().create_executor(evm, ctx);
        executor.apply_pre_execution_changes().unwrap();
        let output = executor.finish().unwrap();
        assert!(output.result.receipts.is_empty());
        assert_eq!(output.result.gas_used, 0);
        assert!(output.state.state().is_empty());
    }

    #[test]
    fn stored_block_replay_uses_embedded_senders_and_zero_based_sidecar_schedule() {
        let chain_spec = TELOS_MAINNET.clone();
        let chain = TelosChainIdentity { chain_id: 40, genesis_hash: chain_spec.genesis_hash() };
        let parent_hash = B256::repeat_byte(0x10);
        let anchor = TelosExecutionAnchor {
            version: TELOS_EXECUTION_ANCHOR_VERSION,
            chain,
            parent_block_number: 0,
            parent_block_hash: parent_hash,
            starting_gas_price: U256::from(2),
            starting_revision: 1,
        };
        let first_sender = Address::repeat_byte(0x11);
        let second_sender = Address::repeat_byte(0x22);
        let contract = Address::repeat_byte(0x44);
        let log_bytecode = Bytes::from_static(&hex!("60006000a000"));
        let log = Log::new_unchecked(contract, Vec::new(), Bytes::new());
        // Two PUSH1s and LOG0 with zero-length data add 381 gas to the first transaction.
        let first_gas = 21_381;
        let second_gas = 21_000;
        let block_gas = first_gas + second_gas;
        let transactions = vec![
            chain_three_transaction(first_sender, contract, 0),
            chain_three_transaction(second_sender, Address::repeat_byte(0x55), 0),
        ];
        let block = Block {
            header: Header {
                parent_hash,
                number: 1,
                gas_limit: 1_000_000,
                gas_used: block_gas,
                ..Default::default()
            },
            body: BlockBody { transactions, ..Default::default() },
        }
        .seal_slow();
        let block_hash = block.hash();
        let expected_first_balance = U256::from(10_000_000 - first_gas * 2);
        let expected_second_balance = U256::from(10_000_000 - second_gas * 2);
        let fields = TelosEngineApiExtraFields {
            statediffs_account: Some(
                [(first_sender, expected_first_balance), (second_sender, expected_second_balance)]
                    .into_iter()
                    .map(|(address, balance)| TelosAccountTableRow {
                        address,
                        nonce: 1,
                        balance,
                        account: String::new(),
                        code: Bytes::new(),
                        removed: false,
                    })
                    .collect(),
            ),
            statediffs_accountstate: Some(Vec::new()),
            execution: Some(TelosExecutionMetadataV3 {
                version: TELOS_EXECUTION_METADATA_VERSION,
                block_hash,
                parent_hash,
                transaction_count: 2,
                execution_base_fee: U256::from(1),
                starting_gas_price: U256::from(2),
                starting_revision: 1,
                gas_price_changes: vec![TelosExecutionChange { boundary: 2, value: U256::from(7) }],
                revision_changes: Vec::new(),
            }),
            new_addresses_using_create: Some(Vec::new()),
            new_addresses_using_openwallet: Some(Vec::new()),
            receipts: Some(vec![
                TelosExtraFieldReceipt {
                    tx_type: TelosReceiptType::Name("Legacy".to_string()),
                    success: true,
                    cumulative_gas_used: first_gas,
                    logs: vec![log.clone()],
                },
                TelosExtraFieldReceipt {
                    tx_type: TelosReceiptType::Name("Legacy".to_string()),
                    success: true,
                    cumulative_gas_used: block_gas,
                    logs: Vec::new(),
                },
            ]),
            ..Default::default()
        };
        let sidecar =
            TelosExecutionSidecar::new(chain, 1, block_hash, parent_hash, 2, block_gas, fields)
                .unwrap();
        let store = Arc::new(InMemoryTelosSidecarStore::new(chain));
        store.put_pending(&sidecar).unwrap();
        store.mark_dispatched(block_hash, sidecar.digest()).unwrap();
        let config = TelosEvmConfig::new(chain_spec, store.clone(), anchor);

        assert!(matches!(
            config.evm_env(block.header()),
            Err(TelosEvmConfigError::MissingDurableSidecar(hash)) if hash == block_hash
        ));
        assert_eq!(
            <TelosEvmConfig<ChainSpec> as ConfigureEngineEvm<TelosExecutionData>>::
                evm_env_for_engine_block(&config, block.header())
                .unwrap()
                .block
                .basefee,
            U256::from(1)
        );
        <TelosEvmConfig<ChainSpec> as ConfigureEngineEvm<TelosExecutionData>>::
            context_for_engine_block(&config, &block)
            .unwrap();

        store.mark_accepted(block_hash, sidecar.digest()).unwrap();
        assert_eq!(config.evm_env(block.header()).unwrap().block.basefee, U256::from(1));

        let mut database = InMemoryDB::default();
        for sender in [first_sender, second_sender] {
            database.insert_account_info(
                &sender,
                AccountInfo { balance: U256::from(10_000_000), ..Default::default() },
            );
        }
        database.insert_account_info(
            &contract,
            AccountInfo {
                code_hash: keccak256(&log_bytecode),
                code: Some(Bytecode::new_raw(log_bytecode)),
                ..Default::default()
            },
        );
        let recovered = RecoveredBlock::new_sealed(
            block,
            vec![Address::repeat_byte(0xaa), Address::repeat_byte(0xbb)],
        );

        let mut executor = config.executor_for_block(database, recovered.sealed_block()).unwrap();
        executor.apply_pre_execution_changes().unwrap();
        for transaction in recovered.transactions_recovered() {
            executor.execute_transaction(transaction).unwrap();
        }
        let output = executor.finish().unwrap();

        assert_eq!(output.result.gas_used, block_gas);
        assert_eq!(output.result.receipts[0].logs, vec![log]);
        assert!(output.result.receipts[1].logs.is_empty());
        assert_eq!(
            output.state.account(&first_sender).unwrap().info.as_ref().unwrap().balance,
            expected_first_balance
        );
        assert_eq!(
            output.state.account(&second_sender).unwrap().info.as_ref().unwrap().balance,
            expected_second_balance
        );
        assert!(output.state.account(&Address::repeat_byte(0xaa)).is_none());
        assert!(output.state.account(&Address::repeat_byte(0xbb)).is_none());
        assert!(output.state.account(&Address::ZERO).is_none());
    }
}
