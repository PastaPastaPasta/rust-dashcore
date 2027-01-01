//! Core's `CSigSharesManager` behind `NetSigning`: the share message entry points, `BanNode`,
//! the `AsyncSign` queue, the recovered-signature listener, one cleaning or dispatcher pass and
//! the dispatcher's sign and verify tasks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use dash_evo::locks::wire::RecoveredSig;
use dash_evo::types::ProTxHash;
use dash_llmq::dkg::bls::{BlsCtx, BlsSchemeKind, BlsSigValue};
use dash_llmq::dkg::wire::{BatchedSigShares, QuorumHash, SigSesAnn, SigShare, SigSharesInv};
use dash_llmq::sigenv::{
    Collected, OperatorSigner, PeerId, PendingSign, QuorumKey, QuorumLookup, RecSigReads,
    Recovered, ShareBatch, ShareRecovery, ShareVerifier, SharesEffect, SharesEnv, SigSharesNet,
    SigningQuorum, VerifyError, select_for_signing_default,
};
use dash_llmq::signing::api::{
    RecoveredSigIntake, RecoveredSigListener, RecoveredSigResult, SigningFault,
};
use dash_llmq::sigshares::manager::SigSharesManager;
use dash_llmq::sigshares::optimistic::{OptimisticOutcome, OptimisticRecovery};
use dash_llmq::sigshares::outbound::{ConcentratedSend, QuorumKeys, TimedOutSession, gone_quorums};
use dash_llmq::sigshares::sign::{ShareRefusal, create_share};
use dash_llmq::sigshares::state::SessionInfo;
use dash_llmq::sigshares::ticks::{MAX_SHARES_PER_BATCH, MAX_UNVERIFIED_BATCHES, cleaning_tick};
use dash_params::{ChainSetup, LlmqParams, LlmqParamsExt, LlmqType};
use dash_types::Numeric as _;
use dashd_chainstate::chain::reply::no_wait_marked;

use super::facts::{SharesFacts, SharesOut};
use crate::signing::SignQueue;
use crate::signing::wakeup::Wakeup;

// Core: v24.0.0 src/llmq/signing_shares.h:462, :464
const MAX_MSGS_CNT_QSIGSESANN: usize = 100;
const MAX_MSGS_SIG_SHARES: usize = 32;

fn share_ban(peer: PeerId) -> SharesEffect {
    SharesEffect::Ban {
        peer,
        mark_shares_banned: true,
    }
}

/// Core's `BanNode` score.
// Core: v24.0.0 src/llmq/net_signing.cpp:311
const BAN_SCORE: i32 = 100;

/// Which `qsigsinv`-family message an inventory came in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharesInvKind {
    /// `qsigsinv`.
    Announced,
    /// `qgetsigs`.
    Requested,
}

/// The runtime's handles into the rest of the node.
pub struct SharesHandles<L, I, N, X, F, S> {
    pub lookup: Arc<L>,
    /// SG1a's signing runtime.
    pub intake: Arc<I>,
    pub net: Arc<N>,
    pub out: Arc<X>,
    pub facts: Arc<F>,
    pub recovery: Arc<S>,
    pub operator: Arc<dyn OperatorSigner + Send + Sync>,
    /// The same `ChainSetup` the signing runtime holds.
    pub chain: Arc<ChainSetup>,
    /// The node's abort path, called with the fault's text at most once, possibly with S held:
    /// it must not block on or call back into the runtime.
    pub abort: Arc<Abort>,
}

/// The node's sig-share manager.
///
/// The shares mutex (S) is never held across `process_recovered_sig` or a send: every pure
/// call's effects are applied after S is released, and S is only ever taken before SG1a's
/// signing lock.
pub struct SigSharesRuntime<L: QuorumLookup, I, N, X, F, S> {
    shares: Mutex<SigSharesManager<L::Quorum>>,
    in_flight: Arc<AtomicUsize>,
    /// Sign requests queued or being signed.
    signs_unfinished: AtomicUsize,
    /// One of them stored a share for a recovery member since the last send.
    own_share_unsent: AtomicBool,
    /// The dispatcher found no work when it last looked. Read under S, and written by the
    /// dispatcher under S.
    dispatcher_idle: AtomicBool,
    pub(super) dispatch_wakeup: Wakeup,
    pub(super) send_wakeup: Wakeup,
    started: Instant,
    h: SharesHandles<L, I, N, X, F, S>,
}

type Abort = dyn Fn(&str) + Send + Sync;

fn fatal(abort: &Abort, what: &str) {
    tracing::error!("sig-shares fault: {what}");
    abort(what);
}

/// Logs the fault; calls `abort` unless on a `sigsh-work` task.
// Core: v24.0.6 src/ctpl_stl.h `push`
fn fault(abort: &Abort, what: &str) {
    tracing::error!("sig-shares fault: {what}");
    if !super::pool::IN_TASK.get() {
        abort(what);
    }
}

/// Every fault but `Stopped` is reported through `fault`.
fn check<T>(abort: &Abort, r: Result<T, SigningFault>) -> Result<T, SigningFault> {
    if let Err(e) = &r
        && *e != SigningFault::Stopped
    {
        fault(abort, &e.to_string());
    }
    r
}

/// `RecSigReads` that reports every fault but `Stopped` through `fault`.
struct AbortOnFault<'a, I> {
    inner: &'a I,
    abort: &'a Abort,
}

impl<I: RecSigReads<Error = SigningFault>> RecSigReads for AbortOnFault<'_, I> {
    type Error = SigningFault;

    fn has_for_signing(
        &self,
        t: LlmqType,
        id: &[u8; 32],
        msg: &[u8; 32],
    ) -> Result<bool, SigningFault> {
        check(self.abort, self.inner.has_for_signing(t, id, msg))
    }

    fn has_for_session(&self, sign_hash: &[u8; 32]) -> Result<bool, SigningFault> {
        check(self.abort, self.inner.has_for_session(sign_hash))
    }
}

/// Quorum reads made before S is taken, falling back to the lookup on a miss. A failed read
/// is reported through `fault` and reads as absent; a type the chain lacks is never looked up.
/// A peer's message reads as absent, with no fault, what no file descriptor was free for.
// Core: v24.1.0-rc.3 src/net_processing.cpp:6229-6231
struct Prefetched<'a, L: QuorumLookup> {
    for_peer: bool,
    lookup: &'a L,
    chain: &'a ChainSetup,
    abort: &'a Abort,
    active: BTreeMap<QuorumKey, bool>,
    quorums: BTreeMap<QuorumKey, Option<Arc<L::Quorum>>>,
}

impl<L: QuorumLookup> Prefetched<'_, L> {
    fn guard<T>(&self, r: Result<T, L::Error>) -> Result<T, L::Error> {
        if let Err(e) = &r {
            if self.for_peer && L::is_no_descriptor(e) {
                tracing::warn!(
                    "a sig-share message is dropped: its quorum cannot be checked: {e:?}"
                );
            } else {
                fault(self.abort, &format!("quorum lookup fault: {e:?}"));
            }
        }
        r
    }

    // Core: v24.0.0 src/llmq/signing_shares.cpp:253-256 ProcessMessageSigSesAnn
    fn unknown(&self, t: LlmqType) -> bool {
        self.chain.consensus.llmq(t).is_none()
    }

    // Core: v24.0.0 src/llmq/signing_shares.cpp:264-276 ProcessMessageSigSesAnn
    fn fetch(mut self, keys: impl IntoIterator<Item = (LlmqType, QuorumHash)>) -> Self {
        for (t, h) in keys {
            let key = (t.to_base(), h);
            if self.active.contains_key(&key) {
                continue;
            }
            let active = self.is_quorum_active(t, &h).unwrap_or(false);
            self.active.insert(key, active);
            if active {
                let quorum = self.get_quorum(t, &h).ok().flatten();
                self.quorums.insert(key, quorum);
            }
        }
        self
    }

    fn fetch_active(mut self, quorums: &QuorumKeys) -> Self {
        for (&key, &t) in quorums {
            self.active.insert(key, self.is_quorum_active(t, &key.1).unwrap_or(false));
        }
        self
    }
}

impl<L: QuorumLookup> QuorumLookup for Prefetched<'_, L> {
    type Quorum = L::Quorum;
    type Error = L::Error;

    fn get_quorum(&self, t: LlmqType, h: &QuorumHash) -> Result<Option<Arc<L::Quorum>>, L::Error> {
        match self.quorums.get(&(t.to_base(), *h)) {
            Some(quorum) => Ok(quorum.clone()),
            None if self.unknown(t) => Ok(None),
            None => self.guard(self.lookup.get_quorum(t, h)),
        }
    }

    fn is_quorum_active(&self, t: LlmqType, h: &QuorumHash) -> Result<bool, L::Error> {
        match self.active.get(&(t.to_base(), *h)) {
            Some(active) => Ok(*active),
            None if self.unknown(t) => Ok(false),
            None => self.guard(self.lookup.is_quorum_active(t, h)),
        }
    }

    fn select_quorum_for_signing(
        &self,
        t: LlmqType,
        sel: &[u8; 32],
        height: i32,
        offset: i32,
    ) -> Result<Option<Arc<L::Quorum>>, L::Error> {
        self.guard(self.lookup.select_quorum_for_signing(t, sel, height, offset))
    }
}

struct Operator<'a>(&'a (dyn OperatorSigner + Send + Sync));

impl OperatorSigner for Operator<'_> {
    fn sign(&self, hash: &[u8; 32], scheme: BlsSchemeKind) -> Option<BlsSigValue> {
        self.0.sign(hash, scheme)
    }
}

impl<L: QuorumLookup, I, N, X, F, S> SigSharesRuntime<L, I, N, X, F, S> {
    fn shares(&self) -> MutexGuard<'_, SigSharesManager<L::Quorum>> {
        self.shares.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Env<'a, L, I, N, S> =
    SharesEnv<'a, Prefetched<'a, L>, AbortOnFault<'a, I>, N, LoggedRecovery<'a, S>>;

impl<L, I, N, X, F, S> SigSharesRuntime<L, I, N, X, F, S>
where
    L: QuorumLookup,
    I: RecoveredSigIntake + RecSigReads<Error = SigningFault>,
    N: SigSharesNet,
    X: SharesOut,
    F: SharesFacts,
    S: ShareRecovery,
{
    pub fn new(mut h: SharesHandles<L, I, N, X, F, S>) -> Self {
        let (abort, fired) = (h.abort, AtomicBool::new(false));
        h.abort = Arc::new(move |e: &str| {
            if !fired.swap(true, Ordering::AcqRel) {
                abort(e);
            }
        });
        Self {
            shares: Mutex::new(SigSharesManager::new()),
            in_flight: Arc::new(AtomicUsize::new(0)),
            signs_unfinished: AtomicUsize::new(0),
            own_share_unsent: AtomicBool::new(false),
            dispatcher_idle: AtomicBool::new(false),
            dispatch_wakeup: Wakeup::default(),
            send_wakeup: Wakeup::default(),
            started: h.facts.steady(),
            h,
        }
    }

    /// Core's `unverified_batches`: share batches being verified off the dispatcher.
    pub fn in_flight(&self) -> &Arc<AtomicUsize> {
        &self.in_flight
    }

    pub fn chain(&self) -> &Arc<ChainSetup> {
        &self.h.chain
    }

    /// `quorum sign`'s share without submitting it: this node's share in the quorum
    /// `quorum_hash` names, or else the one selected at the tip; `Ok(None)` when there is no such
    /// quorum. It takes no lock and waits on no worker.
    // Core: v24.0.0 src/rpc/quorums.cpp:548-564
    pub fn create_sig_share(
        &self,
        t: LlmqType,
        id: [u8; 32],
        msg: [u8; 32],
        quorum_hash: Option<QuorumHash>,
    ) -> Result<Option<Option<SigShare>>, L::Error> {
        let quorum = match quorum_hash {
            None => select_for_signing_default(&*self.h.lookup, t, &id)?,
            Some(hash) => self.h.lookup.get_quorum(t, &hash)?,
        };
        Ok(quorum.map(|q| self.own_share(&q, id, msg)))
    }

    fn own_share(&self, q: &L::Quorum, id: [u8; 32], msg: [u8; 32]) -> Option<SigShare> {
        let signer = self.h.facts.signer();
        let timer = Instant::now();
        let made = create_share(q, id, msg, &signer, &Operator(&*self.h.operator), BlsCtx::BASIC);
        log_own_share(q, &id, &msg, &made, timer.elapsed().as_millis());
        made.ok()
    }

    /// The monotonic clock since this runtime was made.
    fn steady_ms(&self) -> i64 {
        let ms = self.h.facts.steady().saturating_duration_since(self.started).as_millis();
        i64::try_from(ms).unwrap_or(i64::MAX)
    }

    fn recsigs(&self) -> AbortOnFault<'_, I> {
        AbortOnFault {
            inner: &*self.h.intake,
            abort: &*self.h.abort,
        }
    }

    /// [`Self::prefetch`] for a peer's message.
    fn prefetch_for_peer(&self) -> Prefetched<'_, L> {
        Prefetched {
            for_peer: true,
            ..self.prefetch()
        }
    }

    fn prefetch(&self) -> Prefetched<'_, L> {
        Prefetched {
            for_peer: false,
            lookup: &*self.h.lookup,
            chain: &self.h.chain,
            abort: &*self.h.abort,
            active: BTreeMap::new(),
            quorums: BTreeMap::new(),
        }
    }

    /// Runs `f` under S with the facts sampled now; the guard is released before this returns.
    fn locked<T>(
        &self,
        lookup: &Prefetched<'_, L>,
        f: impl FnOnce(&mut SigSharesManager<L::Quorum>, &Env<'_, L, I, N, S>) -> T,
    ) -> T {
        let recsigs = self.recsigs();
        let signer = self.h.facts.signer();
        let recovery = LoggedRecovery(&*self.h.recovery);
        let env = SharesEnv {
            lookup,
            recsigs: &recsigs,
            net: &*self.h.net,
            recovery: &recovery,
            signer: &signer,
            sporks: self.h.facts.sporks(),
            now: self.h.facts.now(),
            steady_ms: self.steady_ms(),
            bls: BlsCtx::BASIC,
            chain: &self.h.chain,
        };
        let (out, wake) = {
            let mut shares = self.shares();
            let out = f(&mut shares, &env);
            (out, self.ends_idle_wait(&shares) || shares.has_optimistic_recovery())
        };
        if wake {
            self.dispatch_wakeup.notify();
        }
        out
    }

    /// Whether the dispatcher has nothing to do. If so, whoever queues work under S wakes it.
    pub(super) fn dispatcher_idles(&self) -> bool {
        let shares = self.shares();
        let idle = !shares.has_dispatcher_work();
        self.dispatcher_idle.store(idle, Ordering::Release);
        idle
    }

    /// Whether the caller, which still has S, must wake an idle dispatcher: there is work.
    fn ends_idle_wait(&self, shares: &SigSharesManager<L::Quorum>) -> bool {
        self.dispatcher_idle.load(Ordering::Acquire) && shares.has_dispatcher_work()
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:307-320 NetSigning::BanNode
    pub fn ban_node(&self, peer: PeerId, mark_shares_banned: bool) {
        if peer == -1 {
            return;
        }
        self.h.out.misbehaving(peer, BAN_SCORE);
        self.h.intake.remove_node(peer);
        if mark_shares_banned {
            self.shares().mark_banned(peer);
        }
    }

    /// Applies effects with S released; returns whether a failed recovered sig stopped the task.
    // Core: v24.0.0 src/llmq/net_signing.cpp:350, :453-459 ProcessPendingSigShares;
    // src/llmq/signing_shares.cpp:1201-1297 SendMessages
    fn apply(&self, effects: Vec<SharesEffect>) -> bool {
        for effect in effects {
            match effect {
                SharesEffect::Ban {
                    peer,
                    mark_shares_banned,
                } => self.ban_node(peer, mark_shares_banned),
                SharesEffect::Recovered(rs) => {
                    let r =
                        check(&*self.h.abort, self.h.intake.process_recovered_sig(rs.into(), true));
                    // On a `sigsh-work` task the job's remaining steps don't run.
                    // Core: v24.0.6 src/llmq/net_signing.cpp:459
                    if r.is_err_and(|e| e != SigningFault::Stopped) && super::pool::IN_TASK.get() {
                        return true;
                    }
                }
                SharesEffect::Send {
                    peer,
                    msgs,
                } => self.h.out.send(peer, msgs),
            }
        }
        false
    }

    /// Whether `qsigshare` is read at all.
    // Core: v24.0.0 src/llmq/net_signing.cpp:66
    pub fn spork21_active(&self) -> bool {
        self.h.facts.sporks().spork21_active
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:97-114; src/llmq/signing_shares.cpp:251-300 ProcessMessageSigSesAnn
    pub fn on_ses_ann(&self, peer: PeerId, mut msgs: Vec<SigSesAnn>) {
        let cut = self.first_unrun(&msgs, MAX_MSGS_CNT_QSIGSESANN, |a| a.llmq_type());
        msgs.truncate(cut.unwrap_or(msgs.len()));
        let pre =
            self.prefetch_for_peer().fetch(msgs.iter().map(|a| (a.llmq_type(), a.quorum_hash())));
        let mut effects = self.locked(&pre, |m, env| m.on_ses_ann(peer, msgs, env));
        if cut.is_some() && !effects.iter().any(|e| matches!(e, SharesEffect::Ban { .. })) {
            effects.push(share_ban(peer));
        }
        self.apply(effects);
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:115-132; src/llmq/signing_shares.cpp:302-349 ProcessMessageSigShares
    pub fn on_sig_shares_inv(&self, peer: PeerId, msgs: Vec<SigSharesInv>, kind: SharesInvKind) {
        self.apply(self.locked(&self.prefetch_for_peer(), |m, env| match kind {
            SharesInvKind::Announced => m.on_inv(peer, msgs, env),
            SharesInvKind::Requested => m.on_get_sig_shares(peer, msgs, env),
        }));
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:133-148; src/llmq/signing_shares.cpp:350-450 ProcessMessageBatchedSigShares
    pub fn on_batched(&self, peer: PeerId, msgs: Vec<BatchedSigShares>) {
        let quorums = self.shares().batched_quorums(peer, &msgs);
        let pre = self.prefetch_for_peer().fetch_active(&quorums);
        self.apply(self.locked(&pre, |m, env| m.on_batched(peer, msgs, env)));
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:66-95; src/llmq/signing_shares.cpp:451-509 ProcessMessageSigShare
    pub fn on_sig_share(&self, peer: PeerId, mut msgs: Vec<SigShare>) {
        let mut pre = self.prefetch_for_peer();
        let mut cut = None;
        if self.spork21_active() {
            cut = self.first_unrun(&msgs, MAX_MSGS_SIG_SHARES, |m| m.llmq_type());
            msgs.truncate(cut.unwrap_or(msgs.len()));
            pre = pre.fetch(msgs.iter().map(|m| (m.llmq_type(), m.quorum_hash())));
        }
        let mut effects = self.locked(&pre, |m, env| m.on_sig_share(peer, msgs, env));
        if cut.is_some() {
            effects.push(share_ban(peer));
        }
        self.apply(effects);
    }

    /// The first message whose type this chain doesn't run; Core bans there and stops. An
    /// oversized message is left whole for the manager's size ban.
    // Core: v24.0.0 src/llmq/net_signing.cpp:85-92, :110-113; src/llmq/signing_shares.cpp:253-256
    fn first_unrun<T>(&self, msgs: &[T], cap: usize, t: impl Fn(&T) -> LlmqType) -> Option<usize> {
        if msgs.len() > cap {
            return None;
        }
        msgs.iter().position(|m| self.h.chain.consensus.llmq(t(m)).is_none())
    }

    /// A share message that failed to decode.
    // Core: v24.0.0 src/llmq/net_signing.cpp:72-76
    pub fn ban(&self, peer: PeerId) {
        self.ban_node(peer, true);
    }

    pub fn session_info(&self, peer: PeerId, recv_id: u32) -> Option<SessionInfo<L::Quorum>> {
        self.shares().session_info_by_recv_id(peer, recv_id)
    }

    /// One `WorkThreadCleaning` pass, without its sleep. A cleanup looks its quorums up with S
    /// released; a share of any other quorum that arrives meanwhile waits for the next one,
    /// where Core removes it.
    // Core: v24.0.0 src/llmq/net_signing.cpp:322-334 WorkThreadCleaning; :300-305 RemoveBannedNodeStates
    pub fn maint_pass(&self) {
        let mut rng = self.h.facts.rng();
        let pre = self.prefetch();
        self.own_share_unsent.store(false, Ordering::Release);
        let (effects, due, sends) = self.locked(&pre, |m, env| {
            let (effects, due, _) =
                cleaning_tick(m, env, |p| env.net.is_banned(p), &mut rng, env.now.ms);
            (effects, due, m.take_concentrated())
        });
        sends.iter().for_each(log_concentrated);
        self.apply(effects);
        if let Some(quorums) = due {
            let gone = gone_quorums(&quorums, &pre);
            let timed_out = self.locked(&pre, |m, env| m.cleanup_sessions(&gone, env));
            timed_out.iter().for_each(|session| log_timed_out(session, &pre));
        }
    }

    /// A `WorkThreadCleaning` pass between two intervals: it sends only our own shares to their
    /// recovery members.
    // Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:341-343 WorkThreadCleaning
    pub(super) fn own_shares_pass(&self) {
        self.own_share_unsent.store(false, Ordering::Release);
        let (effects, sends) =
            self.locked(&self.prefetch(), |m, env| (m.send_own_shares(env), m.take_concentrated()));
        sends.iter().for_each(log_concentrated);
        self.apply(effects);
    }

    /// One `WorkThreadDispatcher` pass without its sleep, its tasks run after it on this
    /// thread. Returns the quorum that stopped collection. The tasks run without the
    /// `sigsh-work` mark, so a fault in one still aborts.
    pub fn dispatch_pass(&self, verifier: &impl ShareVerifier) -> Option<QuorumKey> {
        let mut work = Vec::new();
        let missing = self.dispatcher_pass(true, || false, |w| work.push(w));
        for w in work {
            match w {
                Work::Sign(w) => self.sign_task(w),
                Work::Recover(w) => self.recover_task(w),
                Work::Verify(batch, _in_flight) => self.verify_task(&batch, verifier),
            }
        }
        missing
    }

    /// One `WorkThreadDispatcher` pass without its sleep: each pending sign goes to `spawn`
    /// until `stop`, then each recovery from unverified shares, then, if `collect`, batches are
    /// drained under S and handed to `spawn` while fewer than four are in flight. Returns the
    /// quorum that stopped collection: a missing one, or one without its verification vector.
    // Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:357-423 WorkThreadDispatcher;
    // src/llmq/signing_shares.cpp:592-600 CollectPendingSigSharesToVerify
    pub(super) fn dispatcher_pass(
        &self,
        collect: bool,
        stop: impl Fn() -> bool,
        mut spawn: impl FnMut(Work<L::Quorum>),
    ) -> Option<QuorumKey> {
        let signs = self.shares().dispatch_pending_signs();
        for w in signs {
            if stop() {
                break;
            }
            spawn(Work::Sign(w));
        }
        let recoveries = self.shares().dispatch_optimistic_recoveries();
        for w in recoveries {
            if stop() {
                break;
            }
            spawn(Work::Recover(w));
        }
        if !collect {
            return None;
        }
        let pre = self.prefetch();
        let mut rng = self.h.facts.rng();
        while !stop() && self.in_flight.load(Ordering::Acquire) < MAX_UNVERIFIED_BATCHES {
            let taken = {
                let mut shares = self.shares();
                shares.verify_overdue_deferred(self.steady_ms());
                shares.take_pending(MAX_SHARES_PER_BATCH, &mut rng)
            };
            let Some(taken) = taken else {
                break;
            };
            match taken.resolve(&pre) {
                Ok(Collected::Ready {
                    batch,
                    more_work,
                }) => {
                    spawn(Work::Verify(batch, InFlight::new(&self.in_flight)));
                    if !more_work {
                        break;
                    }
                }
                Ok(Collected::MissingQuorum {
                    key: (t, h),
                }) => {
                    tracing::error!(
                        "CollectPendingSigSharesToVerify: ERROR! Unexpected missing quorum or verification vector with llmqType={t}, quorumHash={h}"
                    );
                    return Some((t, h));
                }
                // A lookup `Err` has already taken the abort path.
                Ok(Collected::Empty) | Err(_) => break,
            }
        }
        None
    }

    /// A read error ends the sign task. Our shares go to their recovery members once no sign
    /// request is left, so the shares of one burst still share their messages.
    // Core: v24.0.6 src/llmq/signing_shares.cpp:666; v24.1.0-rc.3 :1675-1707 SignAndProcessSingleShare
    pub(super) fn sign_task(&self, w: PendingSign<L::Quorum>) {
        let finished = SignFinished {
            unfinished: &self.signs_unfinished,
            own_share_unsent: &self.own_share_unsent,
            send: &self.send_wakeup,
        };
        let effects = self.own_share(&w.quorum, w.id, w.msg_hash).and_then(|share| {
            self.locked(&self.prefetch(), |m, env| {
                let sign_hash = *share.sign_hash().as_bytes();
                let effects = m.process_own_share(share, w.quorum, env).ok()?;
                if m.sends_own_share(&sign_hash) {
                    self.own_share_unsent.store(true, Ordering::Release);
                }
                Some(effects)
            })
        });
        drop(finished);
        if let Some(effects) = effects {
            self.apply(effects);
        }
    }

    /// One recovery from unverified shares. If its signature is invalid, or a read failed, they are
    /// verified.
    // Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:381-387; src/llmq/signing_shares.cpp:1633-1673
    pub(super) fn recover_task(&self, work: OptimisticRecovery<L::Quorum>) {
        let outcome = work.recover(&self.recsigs(), &*self.h.recovery, BlsCtx::BASIC);
        let invalid = matches!(outcome, Ok(OptimisticOutcome::Invalid));
        if invalid {
            tracing::debug!(
                target: "llmq-sigs",
                "CSigSharesManager::RecoverOptimistically -- recovered signature is invalid, verifying {} sig shares. signHash={}",
                work.unverified(),
                hex(&work.sign_hash()),
            );
        }
        let wake = {
            let mut shares = self.shares();
            shares.finish_optimistic(work, invalid || outcome.is_err());
            self.ends_idle_wait(&shares)
        };
        if wake {
            self.dispatch_wakeup.notify();
        }
        if let Ok(OptimisticOutcome::Recovered(rs)) = outcome {
            self.apply(vec![SharesEffect::Recovered(rs)]);
        }
    }

    /// A read error ends the verify task before later sources are processed.
    // Core: v24.0.6 src/llmq/net_signing.cpp:448-461; src/llmq/signing_shares.cpp:666
    pub(super) fn verify_task(&self, batch: &ShareBatch<L::Quorum>, verifier: &impl ShareVerifier) {
        let verdict = match verifier.verify_batch(batch, &self.recsigs(), BlsCtx::BASIC) {
            Ok(verdict) => verdict,
            // A read fault has already been reported through `fault`, unless it was `Stopped`.
            Err(VerifyError::RecSig(_)) => return,
            // An inconsistent batch, an invariant failure. Core: v24.0.6 src/llmq/net_signing.cpp:428-433
            Err(v) => return fatal(&*self.h.abort, &format!("share verification: {v:?}")),
        };
        let mut recovered = BTreeSet::new();
        for (&peer, shares) in &batch.by_source {
            let banned = verdict.bad_sources.contains(&peer);
            if banned {
                tracing::debug!(
                    target: "llmq-sigs",
                    "NetSigning::ProcessPendingSigShares -- invalid sig shares from other node, banning peer={peer}"
                );
            }
            let timer = Instant::now();
            let Ok(effects) = self.locked(&self.prefetch(), |m, env| {
                m.process_verified_source(
                    peer,
                    shares,
                    &batch.quorums,
                    &verdict,
                    env,
                    &mut recovered,
                )
            }) else {
                return;
            };
            if !banned {
                tracing::debug!(
                    target: "llmq-sigs",
                    "CSigSharesManager::ProcessPendingSigShares -- processed sigShare batch. shares={}, time={}s",
                    shares.len(),
                    timer.elapsed().as_millis(),
                );
            }
            if self.apply(effects) {
                return;
            }
        }
    }

    pub(super) fn panicked(&self, thread: &str) {
        fatal(&*self.h.abort, &format!("{thread} panicked"));
    }
}

/// Counts a sign request as finished when it is dropped, so also when its task panics, and wakes
/// the send thread after the last one.
struct SignFinished<'a> {
    unfinished: &'a AtomicUsize,
    own_share_unsent: &'a AtomicBool,
    send: &'a Wakeup,
}

impl Drop for SignFinished<'_> {
    fn drop(&mut self) {
        if self.unfinished.fetch_sub(1, Ordering::AcqRel) == 1
            && self.own_share_unsent.load(Ordering::Acquire)
        {
            self.send.notify();
        }
    }
}

/// Core's `uint256::ToString`: the bytes reversed, in hex.
pub(crate) fn hex(hash: &[u8; 32]) -> String {
    hash.iter().rev().map(|b| format!("{b:02x}")).collect()
}

/// Core's lines for our own share: created, failed to sign, and the early returns that log.
// Core: v24.0.2 src/llmq/signing_shares.cpp:1566-1650 CreateSigShareForSingleMember, CreateSigShare
fn log_own_share<Q: SigningQuorum>(
    q: &Q,
    id: &[u8; 32],
    msg: &[u8; 32],
    made: &Result<SigShare, ShareRefusal>,
    ms: u128,
) {
    let func = if q.params().is_single_member() {
        "CreateSigShareForSingleMember"
    } else {
        "CreateSigShare"
    };
    let quorum = hex(q.quorum_hash().as_bytes());
    match made {
        Ok(share) => tracing::debug!(
            target: "llmq-sigs",
            "CSigSharesManager::{func} -- created sigShare. signHash={}, id={}, msgHash={}, llmqType={}, quorum={quorum}, time={ms}",
            hex(share.sign_hash().as_bytes()),
            hex(id),
            hex(msg),
            q.llmq_type().to_base(),
        ),
        Err(ShareRefusal::InvalidSig {
            sign_hash,
        }) => tracing::info!(
            "CSigSharesManager::{func} -- failed to sign sigShare. signHash={}, id={}, msgHash={}, time={ms}",
            hex(sign_hash),
            hex(id),
            hex(msg),
        ),
        Err(ShareRefusal::NoSkShare) => tracing::debug!(
            target: "llmq-sigs",
            "CSigSharesManager::CreateSigShare -- we don't have our skShare for quorum {quorum}"
        ),
        Err(ShareRefusal::SigningNotAllowed) => tracing::debug!(
            target: "llmq",
            "CreateSigShare -- refusing quorum signature while snapshot background validation is incomplete"
        ),
        Err(ShareRefusal::NotValidMember | ShareRefusal::NoMemberIndex) => {}
    }
}

/// A recovery with Core's line for each outcome.
struct LoggedRecovery<'a, S>(&'a S);

impl<S: ShareRecovery> ShareRecovery for LoggedRecovery<'_, S> {
    // Core: v24.0.7 src/llmq/signing_shares.cpp:704-785 TryRecoverSig
    fn try_recover(
        &self,
        params: &LlmqParams,
        members: &[ProTxHash],
        (id, msg): (&[u8; 32], &[u8; 32]),
        shares: &BTreeMap<u16, BlsSigValue>,
        counter: &mut u32,
    ) -> Recovered {
        let timer = Instant::now();
        let recovered = self.0.try_recover(params, members, (id, msg), shares, counter);
        let ms = timer.elapsed().as_millis();
        match &recovered {
            Recovered::Sig {
                ..
            } if params.is_single_member() => tracing::debug!(
                target: "llmq-sigs",
                "CSigSharesManager::TryRecoverSig -- recover single-node signature. id={}, msgHash={}",
                hex(id),
                hex(msg),
            ),
            Recovered::Sig {
                ..
            } => tracing::debug!(
                target: "llmq-sigs",
                "CSigSharesManager::TryRecoverSig -- recovered signature. id={}, msgHash={}, time={ms}",
                hex(id),
                hex(msg),
            ),
            Recovered::Failed => tracing::debug!(
                target: "llmq-sigs",
                "CSigSharesManager::TryRecoverSig -- failed to recover signature. id={}, msgHash={}, time={ms}",
                hex(id),
                hex(msg),
            ),
            Recovered::NotEnough => {}
        }
        recovered
    }

    fn recovery_member_order(&self, members: &[ProTxHash], id: &[u8; 32]) -> Vec<usize> {
        self.0.recovery_member_order(members, id)
    }
}

/// Core's line for a session that timed out. The missing members are named when `llmq-sigs` is
/// on, and one that never had a share is a debug line.
// Core: v24.1.0-rc.3 src/llmq/signing_shares.cpp:1491-1523 Cleanup
fn log_timed_out(session: &TimedOutSession, lookup: &impl QuorumLookup) {
    let sign_hash = hex(&session.sign_hash);
    let Some(shares) = &session.shares else {
        tracing::debug!(
            target: "llmq-sigs",
            "CSigSharesManager::Cleanup -- signing session timed out. signHash={sign_hash}, sigShareCount=0"
        );
        return;
    };
    let mut missing = String::new();
    if tracing::event_enabled!(target: "llmq-sigs", tracing::Level::DEBUG)
        && let Ok(Some(quorum)) = lookup.get_quorum(shares.llmq_type, &shares.quorum_hash)
    {
        for (i, pro_tx) in quorum.members().iter().enumerate() {
            if !u16::try_from(i).is_ok_and(|i| shares.members.contains(&i)) {
                missing.push_str(&format!("\n  {}", hex(pro_tx.as_bytes())));
            }
        }
    }
    tracing::info!(
        target: "llmq-sigs",
        "CSigSharesManager::Cleanup -- signing session timed out. signHash={sign_hash}, id={}, msgHash={}, sigShareCount={}, missingMembers={missing}",
        hex(&shares.id),
        hex(&shares.msg_hash),
        shares.members.len(),
    );
}

/// Core's lines for a concentrated send.
// Core: v24.0.2 src/llmq/signing_shares.cpp:1053-1075 CollectSigSharesToSendConcentrated
fn log_concentrated(send: &ConcentratedSend) {
    match send {
        ConcentratedSend::Skipped {
            sign_hash,
            count,
        } => tracing::debug!(
            target: "llmq-sigs",
            "CSigSharesManager::CollectSigSharesToSendConcentrated -- signHash={}, skipped {count} unreachable recovery members",
            hex(sign_hash),
        ),
        ConcentratedSend::SendingTo {
            sign_hash,
            pro_tx,
            attempt,
        } => tracing::debug!(
            target: "llmq-sigs",
            "CSigSharesManager::CollectSigSharesToSendConcentrated -- signHash={}, sending to {}, attempt={attempt}",
            hex(sign_hash),
            hex(pro_tx.as_bytes()),
        ),
    }
}

/// A batch counted in Core's `unverified_batches` until dropped.
// Core: v24.0.0 src/llmq/net_signing.cpp:373-378 UnverifiedBatchGuard
pub(super) struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A task the dispatcher hands to `sigsh-work`.
pub(super) enum Work<Q: SigningQuorum> {
    Sign(PendingSign<Q>),
    Recover(OptimisticRecovery<Q>),
    Verify(ShareBatch<Q>, InFlight),
}

impl<L: QuorumLookup, I, N, X, F, S> SignQueue<L::Quorum> for SigSharesRuntime<L, I, N, X, F, S>
where
    Self: Send + Sync,
    F: SharesFacts,
{
    // Core: v24.0.3 src/llmq/signing_shares.cpp:890-902 CSigSharesManager::AsyncSignIfMember;
    // :1684-1708 CSigSharesManager::ForceReAnnouncement
    fn force_reannouncement(&self, q: &Arc<L::Quorum>, t: LlmqType, id: &[u8; 32], msg: &[u8; 32]) {
        debug_assert!(!no_wait_marked(), "sig-share queue call from a no-wait task");
        let sporks = self.h.facts.sporks();
        let now = self.h.facts.now();
        let sign_hash = dash_evo::locks::sign_hash(t, q.quorum_hash(), id, msg);
        let mut shares = self.shares();
        shares.restart_session_timeout(&sign_hash, now);
        shares.force_reannouncement(Arc::clone(q), t, *id, *msg, sporks);
    }

    // Core: v24.1.0-rc.3 src/llmq/signing_shares.cpp:1709-1717 CSigSharesManager::AsyncSign
    fn async_sign(&self, quorum: Arc<L::Quorum>, id: [u8; 32], msg: [u8; 32]) {
        debug_assert!(!no_wait_marked(), "sig-share queue call from a no-wait task");
        let mut shares = self.shares();
        self.signs_unfinished.fetch_add(1, Ordering::AcqRel);
        shares.push_pending_sign(PendingSign {
            quorum,
            id,
            msg_hash: msg,
        });
        drop(shares);
        self.dispatch_wakeup.notify();
    }
}

impl<L: QuorumLookup, I, N, X, F, S> RecoveredSigListener for SigSharesRuntime<L, I, N, X, F, S>
where
    Self: Send + Sync,
{
    // Core: v24.0.0 src/llmq/signing_shares.cpp:1678-1684 CSigSharesManager::HandleNewRecoveredSig
    fn handle_new_recovered_sig(&self, sig: &RecoveredSig) -> RecoveredSigResult {
        self.shares().on_recovered_sig(sig);
        RecoveredSigResult::Nothing
    }
}

#[cfg(test)]
mod tests;
