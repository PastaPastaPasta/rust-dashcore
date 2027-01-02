//! `NetInstantSend`'s batch verification of the received queue (PLAN-LK1b §5 item 4, §6 S3):
//! `BuildVerificationBatch`, `ProcessPendingInstantSendLocks`, `ApplyVerificationResults` and the
//! two passes of `ProcessPendingISLocks`, through the fork's weighted [`BlsBatchVerifier`] built
//! as Core builds its `CBLSBatchVerifier<NodeId, uint256>{false, true}`.
//!
//! The fork's verifier keeps its bad sets to itself, so the two the build adds (a source whose
//! signature is unreadable or whose cycle is unknown, a message with no quorum) are kept beside
//! it, and every read takes the union. Core's `Verify` writes its sets but reads only
//! `badMessages`, to skip re-checking a message one by one; a message the build marked bad is
//! never pushed under its id (the queue holds each hash once, and the lock's bytes alone decide
//! its quorum lookup), so the skip changes no set and the union is Core's sets.
//!
//! A pass reads one quorum view and one sample of the BLS flag ([`IsPassView`]), taken when its
//! turn starts, so the sign height and the start block come from one tip. The worker owns the
//! schedule of a pass's reads, as LQ3a D6 and D22 have it for the two passes. Only those reads
//! (`batch_targets`) run in the view's turn; the locks' own signatures are read before it, those
//! the signing manager doesn't have, and the verifier's pairings, the recovered-signature reads
//! and the processing of each lock run after it, as Core runs them all outside `cs_main`.
//!
//! With rotation only the current set's pass accepts a lock, and only one whose cycle hash is the
//! cycle of the quorum it selects. The previous set's pass then decides the source's score alone
//! (v24.1.0-rc.3, Core PR 8101). Without rotation both passes look up the same quorum and both
//! accept.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use dash_consensus::BlsCtx;
use dash_evo::locks::wire::{RecoveredSig, SigRead, read_lazy_sig};
use dash_evo::locks::{
    LockError, Pass, PrecheckFail, QuorumScanView, islock_precheck_with, islock_request_id,
    islock_sign_target,
};
use dash_num::Hash256;
use dash_params::{ChainSetup, LlmqType};
use dash_pkc::bls::core::{BlsBatchVerifier, BlsPkValue, BlsSigValue};
use dash_primitives::{BlockHash, QuorumHash};
use dash_types::Numeric;
use rand_core::CryptoRng;

use super::IsLockHash;
use super::manager::{NodeId, PendingIsLockEntry};
use super::net::{IsNetError, NetInstantSend};

/// The score of a source whose lock failed on the previous active set too.
/// Core: `instantsend/net_instantsend.cpp:36`.
pub const OLD_ACTIVE_SET_FAILURE_MISBEHAVIOR_SCORE: i32 = 20;

/// What a pass reads of the chain.
pub trait IsQuorumView: QuorumScanView {
    /// `GetCycleHash(quorum_base, dkg_interval)`: the first block of the DKG cycle of the quorum
    /// based at `quorum_hash`, the cycle hash of the locks it signs.
    ///
    /// # Errors
    ///
    /// The view failed, or does not know the block.
    // Core: v24.1.0-rc.3 src/instantsend/lock.cpp GetCycleHash
    fn cycle_hash(&self, quorum_hash: &QuorumHash, interval: u32)
    -> Result<BlockHash, Self::Error>;

    /// The text of `e` if it only says that no file descriptor was free to read a quorum with.
    fn no_descriptor(&self, _e: &Self::Error) -> Option<String> {
        None
    }
}

/// A pass's quorum view and BLS flag, which S6 builds as a [`super::verify::NodeQuorumView`] in
/// one `OnV` turn. `f` only reads the view, and owns what it reads besides, so the turn may run on
/// V.
pub trait IsPassView: Send + Sync {
    /// The view's read error.
    type Error: fmt::Debug + Send + 'static;

    /// Runs `f` with a view and the flag sampled now.
    ///
    /// # Errors
    ///
    /// The view could not be built, or `f`'s error.
    fn with_pass<T: Send + 'static>(
        &self,
        f: impl PassBody<Self::Error, T>,
    ) -> Result<T, IsNetError<Self::Error>>;
}

/// A pass's body over its view and BLS flag, which the turn running it owns.
pub trait PassBody<E, T>:
    FnOnce(&dyn IsQuorumView<Error = E>, BlsCtx) -> Result<T, IsNetError<E>> + Send + 'static
{
}

impl<E, T, F> PassBody<E, T> for F where
    F: FnOnce(&dyn IsQuorumView<Error = E>, BlsCtx) -> Result<T, IsNetError<E>> + Send + 'static
{
}

/// `NetInstantSend::BatchVerificationData`. Its verifier checks a pass's locks as one batch, with
/// nothing checked as they are pushed.
/// Core: v24.1.0-rc.3 `instantsend/net_instantsend.cpp:64-72`.
pub struct BatchVerificationData {
    verifier: BlsBatchVerifier<NodeId, IsLockHash>,
    /// The sources `BuildVerificationBatch` put in `badSources`.
    bad_sources: BTreeSet<NodeId>,
    /// The messages `BuildVerificationBatch` put in `badMessages`.
    bad_messages: BTreeSet<IsLockHash>,
    /// `recSigs`: the recovered signature to hand on for each pushed lock whose request id has
    /// none, first entry kept (`try_emplace`).
    rec_sigs: BTreeMap<IsLockHash, RecoveredSig>,
    /// `checked`: the locks whose own signature was checked, by the verifier or against a stored
    /// recovered signature. Any other lock is dropped.
    checked: BTreeSet<IsLockHash>,
    /// `verifyCount`: the locks pushed.
    pub verify_count: usize,
    /// `alreadyVerified`: the locks whose recovered signature is already stored.
    pub already_verified: usize,
}

impl BatchVerificationData {
    fn new(scheme: BlsCtx) -> Self {
        BatchVerificationData {
            verifier: BlsBatchVerifier::new(false, true, 0, scheme.scheme()),
            bad_sources: BTreeSet::new(),
            bad_messages: BTreeSet::new(),
            rec_sigs: BTreeMap::new(),
            checked: BTreeSet::new(),
            verify_count: 0,
            already_verified: 0,
        }
    }

    /// `batchVerifier.badSources.count(node)`.
    pub fn source_bad(&self, node: NodeId) -> bool {
        self.bad_sources.contains(&node) || self.verifier.bad_sources().contains(&node)
    }

    /// `batchVerifier.badMessages.count(hash)`.
    pub fn message_bad(&self, hash: &IsLockHash) -> bool {
        self.bad_messages.contains(hash) || self.verifier.bad_messages().contains(hash)
    }

    /// `batchVerifier.GetUniqueSourceCount()`: the sources of the pushed locks.
    pub fn unique_source_count(&self) -> usize {
        self.verifier.unique_source_count()
    }

    /// The recovered signature kept for `hash`.
    pub fn rec_sig(&self, hash: &IsLockHash) -> Option<&RecoveredSig> {
        self.rec_sigs.get(hash)
    }
}

/// What one lock's view reads give its batch entry ([`NetInstantSend::batch_targets`]).
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one per lock of a batch of at most 64, consumed at once: a box would allocate per lock"
)]
pub enum BatchTarget {
    /// `badSources.emplace(nodeId)`: an unreadable signature or an unknown cycle (v24.1.0-rc.3
    /// `:178-189`).
    BadSource,
    /// `badMessages.emplace(hash)`: no quorum (`:204-207`).
    BadMessage,
    /// The cycle hash is not the selected quorum's cycle: dropped with no score and no second
    /// pass, because older peers accept and relay such locks.
    OtherCycle,
    /// The quorum cannot be selected now, as no file descriptor is free, with the read's text:
    /// dropped with no score and no second pass (`:196-202`).
    Uncheckable(String),
    /// The pass's quorum and what `PushMessage` takes (`:226-237`).
    Push {
        llmq_type: LlmqType,
        quorum_hash: QuorumHash,
        id: [u8; 32],
        sign_hash: [u8; 32],
        sig: LockSig,
        pk: BlsPkValue,
    },
}

/// A lock's readable signature.
#[derive(Clone, Debug)]
#[expect(clippy::large_enum_variant, reason = "as for `BatchTarget`")]
pub enum LockSig {
    /// Decoded for this pass.
    Read(BlsSigValue),
    /// Not decoded: when the pass began, the signing manager had the same bytes as the recovered
    /// signature over the lock. It stores a signature only as read under the basic scheme, which
    /// is the lock's read scheme too. So it is for a lock of our own: Core's lazy field has its
    /// signature decoded since it was recovered.
    Stored,
}

impl LockSig {
    /// The signature of `pending`, `None` if it is not valid.
    fn read(pending: &PendingIsLockEntry) -> Option<BlsSigValue> {
        #[cfg(test)]
        tests::SIGS_READ.set(tests::SIGS_READ.get() + 1);
        match read_lazy_sig(pending.islock.sig().as_bytes(), BlsCtx::from_legacy(pending.legacy)) {
            SigRead::Valid(sig) => Some(sig),
            SigRead::Invalid | SigRead::Unreadable => None,
        }
    }
}

/// `badSources.emplace` for a build-time precheck failure. Core's build checks only the
/// signature (`:122-126`) and the cycle block (`:130-134`); a queued lock passed the message
/// checks, whose answers cannot change, so the other two are unreachable here and are also the
/// source's fault.
fn precheck_bad_source<E>(fail: PrecheckFail<E>) -> Result<(), IsNetError<E>> {
    match fail {
        PrecheckFail::MalformedSignature
        | PrecheckFail::UnknownCycle
        | PrecheckFail::Malformed
        | PrecheckFail::InvalidCycle => Ok(()),
        PrecheckFail::UnknownLlmqType(t) => Err(IsNetError::UnknownLlmqType(t)),
        PrecheckFail::View(e) => Err(IsNetError::View(e)),
    }
}

/// `llmq_params.useRotation`.
fn rotated(params: &ChainSetup, llmq_type: LlmqType) -> bool {
    params.consensus.llmq(llmq_type).is_some_and(|llmq| llmq.use_rotation)
}

/// [`NetInstantSend::batch_targets`] over the chain's `params`, with `sigs` from
/// [`NetInstantSend::read_sigs`].
fn batch_targets<V: IsQuorumView + ?Sized>(
    params: &ChainSetup,
    view: &V,
    pass: Pass,
    pend: &[PendingIsLockEntry],
    sigs: Vec<Option<LockSig>>,
) -> Result<Vec<BatchTarget>, IsNetError<V::Error>> {
    debug_assert_eq!(pend.len(), sigs.len());
    let mut targets = Vec::with_capacity(pend.len());
    for (pending, sig) in pend.iter().zip(sigs) {
        let islock = &pending.islock;
        let pre = match islock_precheck_with(params, view, || sig, islock) {
            Ok(pre) => pre,
            Err(fail) => {
                precheck_bad_source(fail)?;
                targets.push(BatchTarget::BadSource);
                continue;
            }
        };
        let target = match islock_sign_target(params, view, &pre, islock, pass) {
            Ok((quorum, sign_hash, pk)) => {
                let quorum_hash = *quorum.quorum_hash();
                if pass == Pass::Current
                    && rotated(params, pre.llmq_type)
                    && view
                        .cycle_hash(&quorum_hash, pre.interval.unsigned_abs())
                        .map_err(IsNetError::View)?
                        != islock.cycle_hash()
                {
                    BatchTarget::OtherCycle
                } else {
                    BatchTarget::Push {
                        llmq_type: pre.llmq_type,
                        quorum_hash,
                        id: pre.id,
                        sign_hash,
                        sig: pre.sig,
                        pk,
                    }
                }
            }
            Err(LockError::View(e)) => match view.no_descriptor(&e) {
                Some(why) => BatchTarget::Uncheckable(why),
                None => return Err(IsNetError::View(e)),
            },
            Err(LockError::UnknownLlmqType(t)) => return Err(IsNetError::UnknownLlmqType(t)),
            // `NoQuorum` is Core's (:148-151). A quorum the view cannot verify or reach has
            // no Core answer (the node's view always holds V's) and is the message's fault,
            // never the peer's.
            Err(LockError::Rejected(_) | LockError::BlsUnsupported) => BatchTarget::BadMessage,
        };
        targets.push(target);
    }
    Ok(targets)
}

impl NetInstantSend {
    /// The InstantSend type: Core asserts it is configured (`:274-276`, `:334-336`).
    pub(super) fn is_llmq_type<E>(&self) -> Result<LlmqType, IsNetError<E>> {
        let llmq_type = self.params.consensus.llmq_type_dip0024_instant_send;
        match self.params.consensus.llmq(llmq_type) {
            Some(_) => Ok(llmq_type),
            None => Err(IsNetError::UnknownLlmqType(llmq_type.to_base())),
        }
    }

    /// `BuildVerificationBatch`'s view reads for `pass`, one [`BatchTarget`] per lock of `pend`:
    /// the signature read under the lock's read scheme, the cycle block, the sign height from the
    /// active tip, the pass's quorum and, for the current set of a rotated type, its cycle. Reads
    /// only the view. The signatures take most of the time: a caller in a turn of the chain's
    /// thread uses [`Self::process_pending_instant_send_locks`], which reads them before it.
    ///
    /// # Errors
    ///
    /// A view failure, or an unconfigured InstantSend type.
    // Core: instantsend/net_instantsend.cpp:122-152
    pub fn batch_targets<V: IsQuorumView + ?Sized>(
        &self,
        view: &V,
        pass: Pass,
        pend: &[PendingIsLockEntry],
    ) -> Result<Vec<BatchTarget>, IsNetError<V::Error>> {
        batch_targets(&self.params, view, pass, pend, self.read_sigs(pend))
    }

    /// The signature of each lock of `pend`, under the lock's read scheme; `None` if it is not
    /// valid.
    fn read_sigs(&self, pend: &[PendingIsLockEntry]) -> Vec<Option<LockSig>> {
        let llmq_type = self.params.consensus.llmq_type_dip0024_instant_send;
        let stored = |p: &PendingIsLockEntry| {
            let (id, txid) = (islock_request_id(p.islock.inputs()), p.islock.txid());
            let stored = self.recsigs.get_recovered_sig(llmq_type, &id, txid.as_bytes());
            stored.is_some_and(|(_, sig)| sig == p.islock.sig())
        };
        static SWITCH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        let switch = SWITCH.get_or_init(|| std::env::var_os("LAT_SWITCH").map(Into::into));
        let old = switch.as_ref().is_some_and(|off| off.exists());
        let read = |p: &PendingIsLockEntry| {
            if !old && !p.legacy && stored(p) {
                return Some(LockSig::Stored);
            }
            LockSig::read(p).map(LockSig::Read)
        };
        pend.iter().map(read).collect()
    }

    /// Whether `pass` only decides scores (`ban && useRotation`): the previous active set of a
    /// rotated type.
    fn scoring_only(&self, pass: Pass) -> bool {
        pass == Pass::Previous
            && rotated(&self.params, self.params.consensus.llmq_type_dip0024_instant_send)
    }

    /// The rest of `BuildVerificationBatch`, over `pass`'s `targets` ([`Self::batch_targets`])
    /// under `scheme`, the pass's flag. A [`BatchTarget::BadSource`] makes its source bad, a
    /// [`BatchTarget::BadMessage`] its message, the other two neither; a lock
    /// whose recovered signature is stored from the same quorum with the same signature is already
    /// verified; the rest are pushed, and a recovered signature is kept for each whose request id
    /// has none, unless the pass only scores.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp BuildVerificationBatch
    pub fn build_verification_batch(
        &self,
        pass: Pass,
        scheme: BlsCtx,
        pend: &[PendingIsLockEntry],
        targets: Vec<BatchTarget>,
        rng: &mut impl CryptoRng,
    ) -> BatchVerificationData {
        let mut data = BatchVerificationData::new(scheme);
        for (pending, target) in pend.iter().zip(targets) {
            let (hash, node, islock) = (&pending.islock_hash, pending.node_id, &pending.islock);
            let (llmq_type, quorum_hash, id, sign_hash, sig, pk) = match target {
                BatchTarget::BadSource => {
                    data.bad_sources.insert(node);
                    continue;
                }
                BatchTarget::BadMessage => {
                    data.bad_messages.insert(*hash);
                    continue;
                }
                BatchTarget::OtherCycle => {
                    tracing::debug!(
                        target: "instantsend",
                        "NetInstantSend::BuildVerificationBatch -- txid={}, islock={}: \
                         noncanonical cycleHash, peer={}",
                        islock.txid(),
                        Hash256::from(*hash),
                        node,
                    );
                    continue;
                }
                BatchTarget::Uncheckable(why) => {
                    tracing::warn!(
                        "NetInstantSend::BuildVerificationBatch -- txid={}, islock={}: cannot \
                         select a quorum: {why}, peer={node}",
                        islock.txid(),
                        Hash256::from(*hash),
                    );
                    continue;
                }
                BatchTarget::Push {
                    llmq_type,
                    quorum_hash,
                    id,
                    sign_hash,
                    sig,
                    pk,
                } => (llmq_type, quorum_hash, id, sign_hash, sig, pk),
            };
            let stored = self
                .recsigs
                .get_recovered_sig(llmq_type, &id, islock.txid().as_bytes())
                .filter(|(stored_quorum, _)| *stored_quorum == quorum_hash)
                .map(|(_, stored_sig)| stored_sig);
            // Core reads the stored signature into a fresh lazy field, so under the pass's flag. Where
            // that is the lock's read scheme and the bytes are the lock's, both decode to the same
            // signature, so neither is decoded.
            let same_bytes = scheme == BlsCtx::from_legacy(pending.legacy)
                && stored.as_ref().is_some_and(|stored| *stored == islock.sig());
            let sig = if same_bytes {
                None
            } else {
                let read = match sig {
                    LockSig::Read(sig) => Some(sig),
                    LockSig::Stored => LockSig::read(pending),
                };
                let Some(sig) = read else {
                    data.bad_sources.insert(node);
                    continue;
                };
                let same_sig = stored.is_some_and(|stored| {
                    let stored = read_lazy_sig(stored.as_bytes(), scheme);
                    matches!(stored, SigRead::Valid(ref stored) if *stored == sig)
                });
                (!same_sig).then_some(sig)
            };
            let Some(sig) = sig else {
                data.already_verified += 1;
                data.checked.insert(*hash);
                continue;
            };
            if !data.verifier.push_message(node, *hash, sign_hash, &sig, &pk, &mut *rng) {
                // Core asserts a valid key (`bls_batchverifier.h:70`); a mined quorum's key
                // always is.
                tracing::error!(
                    "NetInstantSend::BuildVerificationBatch -- islock={}: quorum {} has an \
                     invalid key",
                    Hash256::from(*hash),
                    quorum_hash,
                );
                data.bad_messages.insert(*hash);
                continue;
            }
            data.verify_count += 1;
            data.checked.insert(*hash);
            if !self.scoring_only(pass) && !self.recsigs.has_recovered_sig_for_id(llmq_type, &id) {
                data.rec_sigs.entry(*hash).or_insert_with(|| RecoveredSig {
                    llmq_type,
                    quorum_hash,
                    id,
                    msg_hash: *islock.txid().as_bytes(),
                    sig: *islock.sig().as_bytes(),
                });
            }
        }
        data
    }

    /// `ApplyVerificationResults(llmq_params, ban, data, pend)`: each lock whose message is bad or
    /// whose signature was not checked is dropped, its source, if bad, scored +20 once in the
    /// previous set's pass, and returned when its message is bad. Every other lock is processed
    /// (S4's [`IsLockProcessor`](super::seams::IsLockProcessor)) unless the pass only scores, then
    /// its kept recovered signature is handed to the signing manager unless one is stored for its
    /// id by then. Once the node's shutdown was requested the rest of the batch is left.
    ///
    /// # Errors
    ///
    /// The processor's store failure, which stops the batch there.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ApplyVerificationResults
    pub fn apply_verification_results<E>(
        &self,
        llmq_type: LlmqType,
        pass: Pass,
        mut data: BatchVerificationData,
        pend: &[PendingIsLockEntry],
    ) -> Result<BTreeSet<IsLockHash>, IsNetError<E>> {
        let mut bad_is_locks = BTreeSet::new();
        let mut penalized = BTreeSet::new();
        for pending in pend {
            // The node is stopping, possibly because resolving a block conflict failed.
            if self.processor.shutdown_requested() {
                break;
            }
            let (hash, node, islock) = (&pending.islock_hash, pending.node_id, &pending.islock);
            let message_bad = data.message_bad(hash);
            if message_bad || !data.checked.contains(hash) {
                tracing::debug!(
                    target: "instantsend",
                    "NetInstantSend::ApplyVerificationResults -- txid={}, islock={}: \
                     verification failed, peer={}",
                    islock.txid(),
                    Hash256::from(*hash),
                    node,
                );
                if pass == Pass::Previous && data.source_bad(node) && penalized.insert(node) {
                    self.peers.misbehaving(node, OLD_ACTIVE_SET_FAILURE_MISBEHAVIOR_SCORE);
                }
                if message_bad {
                    bad_is_locks.insert(*hash);
                }
                self.manager.done_with(hash);
                continue;
            }
            if self.scoring_only(pass) {
                continue;
            }
            self.processor.process_instant_send_lock(node, hash, islock, pending.legacy)?;
            self.manager.done_with(hash);
            if let Some(rec_sig) = data.rec_sigs.remove(hash)
                && !self.recsigs.has_recovered_sig_for_id(llmq_type, &rec_sig.id)
            {
                tracing::debug!(
                    target: "instantsend",
                    "NetInstantSend::ApplyVerificationResults -- txid={}, islock={}: passing \
                     reconstructed recSig to signing mgr, peer={}",
                    islock.txid(),
                    Hash256::from(*hash),
                    node,
                );
                self.recsigs.push_reconstructed_recovered_sig(Arc::new(rec_sig));
            }
        }
        Ok(bad_is_locks)
    }

    /// `ProcessPendingInstantSendLocks(llmq_params, signOffset, ban, pend)`, `ban` being the
    /// previous set's pass: the locks' signatures read, `pass`'s view reads in one turn of
    /// `views`, then the batch built, verified and applied. Returns the bad messages.
    ///
    /// # Errors
    ///
    /// As [`Self::batch_targets`] and [`Self::apply_verification_results`], or the view could not
    /// be built.
    // Core: instantsend/net_instantsend.cpp:313-329
    pub fn process_pending_instant_send_locks<Q: IsPassView>(
        &self,
        views: &Q,
        pass: Pass,
        pend: &[PendingIsLockEntry],
        rng: &mut impl CryptoRng,
    ) -> Result<BTreeSet<IsLockHash>, IsNetError<Q::Error>> {
        let llmq_type = self.is_llmq_type()?;
        let (params, owned, sigs) = (Arc::clone(&self.params), pend.to_vec(), self.read_sigs(pend));
        let (targets, scheme) = views.with_pass(move |view, scheme| {
            Ok((batch_targets(&params, view, pass, &owned, sigs)?, scheme))
        })?;
        let mut batch = self.build_verification_batch(pass, scheme, pend, targets, rng);
        let _ = batch.verifier.verify();
        tracing::debug!(
            target: "instantsend",
            "NetInstantSend::ProcessPendingInstantSendLocks -- verified locks. count={}, \
             alreadyVerified={}, nodes={}",
            batch.verify_count,
            batch.already_verified,
            batch.unique_source_count(),
        );
        self.apply_verification_results(llmq_type, pass, batch, pend)
    }

    /// `ProcessPendingISLocks(locks)`: the current active set's pass without scoring, then, for
    /// the locks whose message it found bad, the previous active set's pass (offset
    /// `dkgInterval`) with scoring: a lock that fails there too is forged, and one that verifies is
    /// an altered copy of an older lock. Each pass takes its own turn of `views`.
    ///
    /// # Errors
    ///
    /// As [`Self::process_pending_instant_send_locks`].
    // Core: instantsend/net_instantsend.cpp:331-357
    pub fn process_pending_is_locks<Q: IsPassView>(
        &self,
        views: &Q,
        locks: Vec<PendingIsLockEntry>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), IsNetError<Q::Error>> {
        self.is_llmq_type::<Q::Error>()?;
        let bad_is_locks =
            self.process_pending_instant_send_locks(views, Pass::Current, &locks, &mut *rng)?;
        if !bad_is_locks.is_empty() {
            tracing::debug!(
                target: "instantsend",
                "NetInstantSend::ProcessPendingISLocks -- doing verification on old active set",
            );
            let still_pending: Vec<_> =
                locks.into_iter().filter(|p| bad_is_locks.contains(&p.islock_hash)).collect();
            self.process_pending_instant_send_locks(
                views,
                Pass::Previous,
                &still_pending,
                &mut *rng,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "batch_rotation_tests.rs"]
mod rotation_tests;
