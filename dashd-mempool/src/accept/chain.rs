//! [`SpecialTxChain`] on V's [`MempoolTurn`]: Core's `CheckSpecialTx(tx, pindex, rules,
//! CoinsTip(), /*check_sigs=*/true)` on the mempool path, `CheckSpecialTxInner(chain = nullptr,
//! …, indexes = nullopt)` (`evo/specialtxman.cpp:276-281` at v24.0.0), over
//! [`MempoolTurn::with_llmq`].
//!
//! Its conditions (MP1a-5 review, item 3):
//! - (a) the BLS decode context and verify scheme are the tip's for every `pindex`: Core's
//!   `GetSpecialTxRules(tip)` holds it, whichever block `CheckSpecialTxForMempool` checks at
//!   (`validation.cpp:831-836`);
//! - (b) `LookupBlockIndex` is [`TipLlmq::index`](dashd_chainstate::chain::TipLlmq::index), any known header;
//! - (c) the DIP0003 gate (`evo/specialtxman.cpp:227`) and `ScanQuorums`' `IsQuorumTypeEnabled`
//!   (`llmq/quorumsman.cpp:183`) are evaluated at `pindex`, as is every other deployment the
//!   checks read; only `rules` and the scheme are the tip's;
//! - (d) faults are mapped in `store_throw` and `check_special_tx_at`.

use std::fmt::Debug;
use std::sync::Arc;

use dash_consensus::coins::CoinsView;
use dash_consensus::ctx::{ChainAncestry, CheckpointView, Deployment, DeploymentView};
use dash_consensus::primitives::CommitmentBls;
use dash_consensus::validation::{TxValidationError, TxValidationResult};
use dash_consensus::{BlockId, ConsensusCtx, Tx};
use dash_dml::blockprocessor::QcBlockError;
use dash_dml::mnhf::{MnhfLine, trace_activation_check};
use dash_dml::netinfo::NetInfoRules;
use dash_dml::specialtx::qc::CommitmentVerifier;
use dash_dml::specialtx::quorum::SeamError;
use dash_dml::specialtx::reasons::{BAD_TX_TYPE_DIP3_INACTIVE, FAILED_CHECK_SPECIAL_TX};
use dash_dml::specialtx::sig::SerialVerifier;
use dash_dml::specialtx::{
    self, QuorumSeams, SpecialTxCtx, SpecialTxFault, check_special_tx_inner,
};
use dash_dml::{MnList, StoreError};
use dash_evo::EffectSink;
use dash_evo::ctx::EvoCtx;
use dash_evo::llmq::LlmqCommitment;
use dash_params::{BuriedDeployment, ChainSetup};
use dash_pkc::bls::BlsCtx;
use dash_primitives::TxType;
use dashd_chainstate::chain::{AdmissionFault, Fatal, MempoolTurn, OnVMembersError, TipFacts};
use dashd_chainstate::connect::SpecialTxRules;
use dashd_chainstate::llmq::mined::{MinedQuorums, member_store_error};

use super::special::SpecialTxChain;

/// What a check reads of V besides the transaction and the block it is checked at.
struct ChainInputs<'a> {
    pub params: &'a ChainSetup,
    pub deployments: &'a dyn DeploymentView,
    pub ancestry: &'a dyn ChainAncestry,
    /// The scheme after the tip is legacy: [`ConsensusCtx::bls`], which no pooled type's check
    /// reads.
    pub tip_legacy: bool,
    pub net_info: NetInfoRules,
}

impl SpecialTxChain for MempoolTurn<'_> {
    /// Core's first two steps of `CheckSpecialTxInner` run before any evo read, so a node
    /// without evo state still rejects below DIP0003 as Core does; past it, a check without evo
    /// state is a wiring fault, never a verdict.
    // Core: evo/specialtxman.cpp:217-229, :276-281 at v24.0.0
    fn check_special_tx(
        &mut self,
        tx: &Tx,
        pindex: BlockId,
        rules: SpecialTxRules,
    ) -> Result<Result<(), TxValidationError>, AdmissionFault> {
        if !tx.has_extra_payload_field() {
            return Ok(Ok(()));
        }
        let turn: &MempoolTurn<'_> = self;
        let dip3 = Deployment::Buried(BuriedDeployment::Dip0003);
        if !turn.deployments().active_after(Some(pindex), dip3) {
            return Ok(Err(TxValidationError::new(
                TxValidationResult::BadSpecial,
                BAD_TX_TYPE_DIP3_INACTIVE,
            )));
        }
        let tip =
            turn.tip().ok_or_else(|| Fatal::assert("CheckSpecialTx without an active tip"))?;
        let net_info =
            turn.net_info().ok_or_else(|| Fatal::new("CheckSpecialTx without evo state"))?;
        let inputs = ChainInputs {
            params: turn.params(),
            deployments: turn.deployments(),
            ancestry: turn.ancestry(),
            tip_legacy: turn.bls().is_legacy(),
            net_info,
        };
        let list = || turn.try_list_at_block(pindex);
        let mut verdict = None;
        let coins = turn.with_coins_tip(&mut |coins| {
            let mut checked = None;
            let llmq = turn.with_llmq(&mut |at| {
                checked = Some(check_special_tx_at(
                    &inputs,
                    tx,
                    pindex,
                    rules,
                    &list,
                    coins,
                    MinedQuorums {
                        ctx: at.ctx,
                        mined: at.mined,
                        index: at.index,
                        tip,
                        scans: at.scans,
                    },
                    &MempoolTurn::coins_read_fault,
                ));
                Ok(())
            });
            verdict = Some(match llmq {
                Ok(()) => checked.expect("with_llmq answers Ok only after its call"),
                Err(e) => llmq_refusal(e),
            });
        })?;
        if coins.is_none() {
            return Err(Fatal::new("CheckSpecialTx over a connector without coins").into());
        }
        verdict.expect("with_coins_tip answers Some only after its call")
    }
}

/// `with_llmq`'s own refusal: its parameters outside `LlmqCtx`'s domain, or no evo state. Neither
/// has a Core counterpart (Core asserts its parameters at startup and always has its evo DB), so
/// neither is a reject.
fn llmq_refusal(e: OnVMembersError) -> Result<Result<(), TxValidationError>, AdmissionFault> {
    match e {
        OnVMembersError::Params(e) => {
            Err(Fatal::new(format!("CheckSpecialTx LLMQ parameters: {e}")).into())
        }
        OnVMembersError::Members(e) => store_throw(member_store_error(e)),
    }
}

/// Core's catch in `CheckSpecialTxInner`: an evo read that throws there is `failed-check-special-
/// tx` (`TX_CONSENSUS`), logged as Core logs it. A list this node does not have passes that catch
/// (`BlockDataUnavailableError`, no `std::exception`). A readiness refusal (no evo state) has no
/// Core counterpart and is a fault, never a reject.
// Core: v24.1.0-rc.3 src/evo/specialtxman.cpp:354-357, src/evo/snapshot_types.h:19-35
pub(crate) fn store_throw(e: StoreError) -> Result<Result<(), TxValidationError>, AdmissionFault> {
    if let Some(capability) = e.capability() {
        return Err(Fatal::new(format!("CheckSpecialTx: {capability} is not built")).into());
    }
    if let StoreError::ListUnavailable(_) = e {
        return Err(AdmissionFault::LocalState(e.to_string()));
    }
    tracing::info!("CheckSpecialTxInner -- failed: {e}");
    Ok(Err(TxValidationError::new(TxValidationResult::Consensus, FAILED_CHECK_SPECIAL_TX)))
}

/// The types of Core's `IsProviderTx`, whose checks alone read `GetListForBlock(pindexPrev)`.
pub(crate) fn is_provider_type(t: TxType) -> bool {
    matches!(
        t,
        TxType::ProviderRegister
            | TxType::ProviderUpdateService
            | TxType::ProviderUpdateRegistrar
            | TxType::ProviderUpdateRevoke
            | TxType::ProviderDissolve
            | TxType::ProviderUpdateShare
            | TxType::ProviderUpdateSharedRegistrar
    )
}

/// `CheckSpecialTxInner` at `pindex` on the mempool path over `quorums`, `coins` (CoinsTip) and
/// the list `list` resolves (read only for the provider types).
///
/// # Errors
///
/// A fault without a verdict: a masternode list this node does not have, a coins read fault
/// (`coins_fault`), a readiness refusal, a signature outside the BLS domain, or one of Core's
/// asserts.
#[allow(clippy::too_many_arguments)]
fn check_special_tx_at<E: Debug>(
    inputs: &ChainInputs<'_>,
    tx: &Tx,
    pindex: BlockId,
    rules: SpecialTxRules,
    list: &dyn Fn() -> Result<Arc<MnList>, StoreError>,
    coins: &dyn CoinsView<Error = E>,
    mut quorums: MinedQuorums<'_, '_>,
    coins_fault: &dyn Fn(E) -> Fatal,
) -> Result<Result<(), TxValidationError>, AdmissionFault> {
    // PreChecks rejects a quorum commitment (`qc-not-allowed`) before any special-tx check.
    // Core: validation.cpp:866-869 at v24.0.0
    if tx.tx_type() == TxType::QuorumCommitment {
        return Err(Fatal::assert("CheckSpecialTx of a quorum commitment in the mempool").into());
    }
    let list = if is_provider_type(tx.tx_type()) {
        match list() {
            Ok(list) => list,
            Err(e) => return store_throw(e),
        }
    } else {
        Arc::new(MnList::default_pre_dip3())
    };
    let header = inputs.ancestry.header(pindex);
    let cons = ConsensusCtx {
        params: inputs.params,
        height: header.height + 1,
        prev: Some(pindex),
        chain: inputs.ancestry,
        deployments: inputs.deployments,
        checkpoints: &NoCheckpoints,
        bls: BlsCtx::from_legacy(inputs.tip_legacy),
        median_time_past: header.mtp,
        header_check_time: 0,
    };
    let mut effects = Vec::new();
    let mut cx = SpecialTxCtx {
        evo: EvoCtx {
            cons: &cons,
            check_sigs: true,
        },
        rules: specialtx::SpecialTxRules {
            v24: rules.v24,
            evo_shares: rules.evo_shares,
            ipv4_optional: rules.ipv4_optional,
        },
        list: &list,
        coins,
        net_info: inputs.net_info,
        verifier: &SerialVerifier,
        quorum: Some(QuorumSeams {
            llmq: *quorums.ctx,
            index: quorums.index,
            commitments: &NoCommitments,
            quorums: &mut quorums,
            effects: &mut effects,
        }),
        unlock_indexes: None,
    };
    let cons = cx.evo.cons;
    let payload = tx.payload();
    let mut log = |line: MnhfLine| tracing::info!("{line}");
    trace_activation_check(cons.params, tx, payload, cons.median_time_past, &mut log);
    let verdict = match check_special_tx_inner(tx, payload, &mut cx) {
        Ok(verdict) => Ok(verdict),
        Err(SpecialTxFault::Coins(e)) => Err(coins_fault(e).into()),
        Err(SpecialTxFault::Quorum(SeamError::Store(e))) => store_throw(e),
        Err(SpecialTxFault::Quorum(SeamError::ScanCapacity)) => {
            Err(Fatal::assert("CheckSpecialTx: a quorum scan above MAX_QUORUM_SCAN").into())
        }
        // EV1 D2: no verdict, so never a reject.
        Err(SpecialTxFault::VerifyUnavailable) => {
            Err(Fatal::abort_node("CheckSpecialTx: a signature outside the BLS domain").into())
        }
        Err(SpecialTxFault::NoLlmq(t)) => {
            Err(Fatal::assert(format!("CheckSpecialTx: no LLMQ {t:?} in the params")).into())
        }
        Err(SpecialTxFault::Unbound(t) | SpecialTxFault::NoPrev(t)) => {
            Err(Fatal::assert(format!("CheckSpecialTx: type {t:?} without its seams")).into())
        }
        Err(SpecialTxFault::Commitment(e)) => {
            Err(Fatal::assert(format!("CheckSpecialTx: a commitment check: {e:?}")).into())
        }
    };
    debug_assert!(effects.is_empty(), "the mempool's quorum reads write no rows");
    verdict
}

/// The special-tx checks read no checkpoint.
struct NoCheckpoints;

impl CheckpointView for NoCheckpoints {
    fn highest_checkpoint_in_index(&self) -> Option<u32> {
        None
    }
}

/// Type 6's seams, which the mempool never reaches (`qc-not-allowed`).
struct NoCommitments;

impl CommitmentVerifier for NoCommitments {
    fn verify_null(&self, _: &LlmqCommitment, _: CommitmentBls<'_>) -> bool {
        false
    }

    fn verify_with(
        &self,
        _: &LlmqCommitment,
        _: dash_consensus::primitives::CommitmentBls<'_>,
        _: BlockId,
        _: &mut dyn EffectSink,
    ) -> Result<bool, QcBlockError> {
        Err(QcBlockError::NoReason("a quorum commitment in the mempool"))
    }
}

#[cfg(test)]
#[path = "chain_tests.rs"]
mod tests;
