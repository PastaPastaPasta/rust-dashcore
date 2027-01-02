//! A quorum whose members are all connected recovers from shares that were not verified: a
//! member's own share waits until its session has enough of them, then the recovered signature is
//! verified instead. If it is invalid, or a share waited too long, the shares go through the
//! usual verification.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_evo::locks::sign_hash;
use dash_evo::locks::wire::RecoveredSig;

use crate::dkg::bls::{self, BlsCtx};
use crate::dkg::wire::SigShare;
use crate::sigenv::{CapturedShare, PeerId, RecSigReads, Recovered, ShareRecovery, SigningQuorum};

use super::inbound::{MAX_PENDING_PER_NODE, MAX_PENDING_TOTAL, id_bytes, msg_bytes, sig_value};
use super::manager::SigSharesManager;
use super::state::sig_share_key;

/// How long a member's own share may wait unverified, in milliseconds.
// Core: v24.1.0-rc.3 l/signing_shares.cpp:40-43 MAX_SIG_SHARE_DEFERRAL
pub const MAX_SIG_SHARE_DEFERRAL_MS: i64 = 1_000;
/// Past this many recoveries queued or running, a session's shares stay deferred.
// Core: v24.1.0-rc.3 l/signing_shares.cpp:44-46 MAX_OPTIMISTIC_RECOVERIES_IN_FLIGHT
pub const MAX_OPTIMISTIC_RECOVERIES_IN_FLIGHT: usize = 64;

/// A member's own share that waits unverified, and since when on the monotonic clock.
pub(crate) struct DeferredShare {
    pub(crate) captured: CapturedShare,
    pub(crate) since_ms: i64,
}

/// The shares of a session that reached the threshold while some were still unverified.
// Core: v24.1.0-rc.3 l/signing_shares.h:525-533 OptimisticRecovery
pub struct OptimisticRecovery<Q: SigningQuorum> {
    quorum: Arc<Q>,
    verified: Vec<CapturedShare>,
    unverified: Vec<(PeerId, CapturedShare)>,
    /// Counts it as in flight until it is dropped, on whatever way.
    _in_flight: Arc<()>,
}

/// How a recovery from unverified shares ended.
pub enum OptimisticOutcome {
    /// The signature had been recovered meanwhile.
    AlreadyRecovered,
    Recovered(RecoveredSig),
    /// No signature, or an invalid one: the shares need verification.
    Invalid,
}

/// The recoveries of a manager and the sessions that had theirs.
pub(crate) struct OptimisticState<Q: SigningQuorum> {
    pub(crate) started: BTreeSet<[u8; 32]>,
    queued: Vec<OptimisticRecovery<Q>>,
    /// One more reference per recovery queued or running.
    in_flight: Arc<()>,
    /// False only when no peer has a deferred share.
    maybe_deferred: bool,
}

impl<Q: SigningQuorum> Default for OptimisticState<Q> {
    fn default() -> Self {
        Self {
            started: BTreeSet::new(),
            queued: Vec::new(),
            in_flight: Arc::new(()),
            maybe_deferred: false,
        }
    }
}

impl<Q: SigningQuorum> OptimisticState<Q> {
    fn in_flight(&self) -> usize {
        Arc::strong_count(&self.in_flight) - 1
    }
}

impl<Q: SigningQuorum> OptimisticRecovery<Q> {
    /// How many shares it recovers from unverified.
    pub fn unverified(&self) -> usize {
        self.unverified.len()
    }

    pub fn sign_hash(&self) -> [u8; 32] {
        let share = self.session();
        sign_hash(share.llmq_type(), &share.quorum_hash(), &id_bytes(share), &msg_bytes(share))
    }

    fn session(&self) -> &SigShare {
        &self.unverified[0].1.share
    }

    /// Recovers from the first threshold of shares, the verified ones first, and verifies the
    /// signature under the quorum's public key. [`SigSharesManager::finish_optimistic`] takes the
    /// outcome.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:1633-1658 CSigSharesManager::RecoverOptimistically
    pub fn recover<R: RecSigReads>(
        &self,
        recsigs: &R,
        recovery: &impl ShareRecovery,
        bls: BlsCtx,
    ) -> Result<OptimisticOutcome, R::Error> {
        let quorum = &*self.quorum;
        let session = self.session();
        let (id, msg) = (id_bytes(session), msg_bytes(session));
        if recsigs.has_for_signing(session.llmq_type(), &id, &msg)? {
            return Ok(OptimisticOutcome::AlreadyRecovered);
        }
        let shares = self.verified.iter().chain(self.unverified.iter().map(|(_, share)| share));
        let mut selected = BTreeMap::new();
        for captured in shares.take(usize::from(quorum.params().threshold)) {
            let Some(sig) = sig_value(&captured.share, captured.read) else {
                return Ok(OptimisticOutcome::Invalid);
            };
            selected.insert(captured.share.quorum_member(), sig);
        }
        let recovered =
            recovery.try_recover(quorum.params(), quorum.members(), (&id, &msg), &selected, &mut 0);
        let Recovered::Sig {
            sig,
            ..
        } = recovered
        else {
            return Ok(OptimisticOutcome::Invalid);
        };
        let rs = RecoveredSig {
            llmq_type: session.llmq_type(),
            quorum_hash: *quorum.quorum_hash(),
            id,
            msg_hash: msg,
            sig: sig.to_bytes(bls.scheme()),
        };
        let key = quorum.quorum_public_key();
        Ok(if bls::verify_insecure(&sig, key, &rs.sign_hash(), bls.scheme()) {
            OptimisticOutcome::Recovered(rs)
        } else {
            OptimisticOutcome::Invalid
        })
    }
}

impl<Q: SigningQuorum> SigSharesManager<Q> {
    /// Whether the caps on unverified shares, deferred ones included, let `peer` add one.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:541-562 CSigSharesManager::HasRoomForIncomingSigShare
    pub(super) fn has_room_for_incoming(&self, peer: PeerId) -> bool {
        let unverified = |s: &super::state::SigSharesNodeState<Q>| {
            s.pending_incoming_sig_shares.size() + s.deferred_sig_shares.size()
        };
        self.node_states.get(&peer).map_or(0, unverified) < MAX_PENDING_PER_NODE
            && self.node_states.values().map(unverified).sum::<usize>() < MAX_PENDING_TOTAL
    }

    /// Keeps a member's own share unverified and starts its session's recovery once there are
    /// enough of them.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:527-533 CSigSharesManager::ProcessMessageSigShare
    pub(super) fn defer_share(
        &mut self,
        peer: PeerId,
        captured: CapturedShare,
        quorum: &Arc<Q>,
        steady_ms: i64,
        now_secs: i64,
    ) {
        let key = sig_share_key(&captured.share);
        if self.node_states.entry(peer).or_default().banned || !self.has_room_for_incoming(peer) {
            return;
        }
        let deferred = DeferredShare {
            captured,
            since_ms: steady_ms,
        };
        let state = self.node_states.entry(peer).or_default();
        if state.deferred_sig_shares.add(&key, deferred) {
            self.optimistic.maybe_deferred = true;
            self.maybe_start_optimistic(quorum, &key.0, now_secs);
        }
    }

    /// Moves the shares that waited [`MAX_SIG_SHARE_DEFERRAL_MS`] to verification. Core runs it at
    /// the start of every collection.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:573-589 CSigSharesManager::VerifyOverdueDeferredSigShares
    pub fn verify_overdue_deferred(&mut self, steady_ms: i64) {
        if !std::mem::take(&mut self.optimistic.maybe_deferred) {
            return;
        }
        for (&peer, state) in &mut self.node_states {
            let pending = &mut state.pending_incoming_sig_shares;
            let reads = &mut self.pending_reads;
            state.deferred_sig_shares.erase_if(|key, deferred| {
                if steady_ms - deferred.since_ms < MAX_SIG_SHARE_DEFERRAL_MS {
                    return false;
                }
                if pending.add(key, deferred.captured.share.clone()) {
                    reads.insert((peer, *key), deferred.captured.read);
                }
                true
            });
            self.optimistic.maybe_deferred |= !state.deferred_sig_shares.is_empty();
        }
    }

    /// Queues the recovery of a session whose verified and deferred shares reach the threshold.
    /// A session gets one: a share that is sent again must not start another.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:591-627 CSigSharesManager::MaybeStartOptimisticRecovery
    pub(super) fn maybe_start_optimistic(
        &mut self,
        quorum: &Arc<Q>,
        sign_hash: &[u8; 32],
        now_secs: i64,
    ) {
        let threshold = usize::from(quorum.params().threshold);
        let verified = self.sig_shares.get_all_for_sign_hash(sign_hash);
        let have = verified.map_or(0, BTreeMap::len);
        if have >= threshold {
            return;
        }
        let mut unverified = BTreeMap::new();
        for (&peer, state) in &self.node_states {
            let Some(deferred) = state.deferred_sig_shares.get_all_for_sign_hash(sign_hash) else {
                continue;
            };
            for &member in deferred.keys() {
                if !verified.is_some_and(|v| v.contains_key(&member)) {
                    unverified.entry(member).or_insert(peer);
                }
            }
        }
        if unverified.is_empty()
            || have + unverified.len() < threshold
            || self.optimistic.in_flight() >= MAX_OPTIMISTIC_RECOVERIES_IN_FLIGHT
        {
            return;
        }
        self.time_seen_for_sessions.entry(*sign_hash).or_insert(now_secs);
        if !self.optimistic.started.insert(*sign_hash) {
            return;
        }
        let read = |key| self.share_reads.get(&key).copied().unwrap_or(BlsCtx::BASIC);
        let verified = verified
            .into_iter()
            .flat_map(BTreeMap::values)
            .map(|share| CapturedShare {
                share: share.clone(),
                read: read(sig_share_key(share)),
            })
            .collect();
        let mut taken = Vec::with_capacity(unverified.len());
        for (member, peer) in unverified {
            let key = (*sign_hash, member);
            let Some(state) = self.node_states.get_mut(&peer) else {
                continue;
            };
            if let Some(deferred) = state.deferred_sig_shares.get(&key) {
                taken.push((peer, deferred.captured.clone()));
                state.deferred_sig_shares.erase(&key);
            }
        }
        self.optimistic.queued.push(OptimisticRecovery {
            quorum: Arc::clone(quorum),
            verified,
            unverified: taken,
            _in_flight: Arc::clone(&self.optimistic.in_flight),
        });
    }

    /// Whether a recovery waits for [`Self::dispatch_optimistic_recoveries`], for which the
    /// dispatcher is woken.
    pub fn has_optimistic_recovery(&self) -> bool {
        !self.optimistic.queued.is_empty()
    }

    /// Whether a dispatcher pass, now or once a deferred share is due, has anything to do.
    pub fn has_dispatcher_work(&self) -> bool {
        !self.pending_signs.is_empty()
            || self.has_optimistic_recovery()
            || self.optimistic.maybe_deferred
            || self.node_states.values().any(|s| !s.pending_incoming_sig_shares.is_empty())
    }

    /// The queued recoveries; each is followed by one [`Self::finish_optimistic`].
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:1626-1631 CSigSharesManager::DispatchOptimisticRecoveries
    pub fn dispatch_optimistic_recoveries(&mut self) -> Vec<OptimisticRecovery<Q>> {
        std::mem::take(&mut self.optimistic.queued)
    }

    /// Ends a recovery. With `verify`, its unverified shares go to verification without another
    /// look at the caps, which they passed before.
    // Core: v24.1.0-rc.3 l/signing_shares.cpp:1660-1673 CSigSharesManager::RecoverOptimistically
    pub fn finish_optimistic(&mut self, work: OptimisticRecovery<Q>, verify: bool) {
        if !verify {
            return;
        }
        for (peer, captured) in work.unverified {
            let key = sig_share_key(&captured.share);
            if let Some(state) = self.node_states.get_mut(&peer)
                && !state.banned
                && state.pending_incoming_sig_shares.add(&key, captured.share)
            {
                self.pending_reads.insert((peer, key), captured.read);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use dash_params::{ChainParamsBuilder, ChainSetup, LlmqType, Network, Release};
    use dash_types::Numeric;

    use super::*;
    use crate::dkg::bls::BlsSigValue;
    use crate::dkg::rng::SeededRng;
    use crate::dkg::wire::SigShareBytes;
    use crate::sigenv::fakes::{FakeLookup, FakeNet, FakeOperatorSigner, FakeQuorum, FakeRecSigs};
    use crate::sigenv::{Now, PeerFacts, SharesEffect, SharesEnv, SignerFacts, SporkFacts};
    use crate::sigshares::recovery::LlmqRecovery;
    use crate::sigshares::recovery::tests::{R2Request, r2_requests};
    use crate::sigshares::ticks::dispatcher_tick;
    use crate::sigshares::verify::ReferenceVerifier;

    static CHAIN: LazyLock<ChainSetup> = LazyLock::new(|| {
        ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap()
    });
    /// SPORK_21's value while it is off.
    const OFF: i64 = 4_070_908_800;

    /// A recorded request whose quorum recovers from more than one share, with a share more than
    /// it needs. Member `i` is peer `i`.
    struct Fixture {
        quorum: Arc<FakeQuorum>,
        request: R2Request,
        lookup: FakeLookup,
        recsigs: FakeRecSigs,
        net: FakeNet,
        signer: SignerFacts,
    }

    impl Fixture {
        fn new() -> Self {
            let request = r2_requests()
                .into_iter()
                .find(|r| {
                    let threshold = usize::from(r.quorum.params.threshold);
                    threshold > 1 && r.shares.len() > threshold
                })
                .expect("a request with a share to spare");
            let quorum = Arc::new(FakeQuorum {
                members: request.quorum.members.clone(),
                valid_members: request.quorum.valid_members.clone(),
                quorum_public_key: request.quorum.quorum_public_key.clone(),
                pk_shares: request.quorum.pk_shares.clone(),
                sk_share: None,
                ..request.quorum
            });
            let key = (quorum.llmq_type.to_base(), quorum.quorum_hash);
            let connected = quorum.members.iter().zip(0..).map(|(&pro_tx, id)| PeerFacts {
                id,
                verified_pro_tx: Some(pro_tx),
                common_version: 70_242,
            });
            Self {
                lookup: FakeLookup {
                    quorums: [(key, Arc::clone(&quorum))].into(),
                    active: [key].into(),
                    ..FakeLookup::default()
                },
                recsigs: FakeRecSigs::default(),
                net: FakeNet {
                    connected: connected.collect(),
                    ..FakeNet::default()
                },
                signer: SignerFacts {
                    my_pro_tx: Some(quorum.members[0]),
                    signing_allowed: true,
                },
                quorum,
                request,
            }
        }

        fn threshold(&self) -> usize {
            usize::from(self.quorum.params.threshold)
        }

        /// The members that signed.
        fn signers(&self) -> Vec<u16> {
            self.request.shares.keys().copied().collect()
        }

        fn sign_hash(&self) -> [u8; 32] {
            let q = &self.quorum;
            sign_hash(q.llmq_type, &q.quorum_hash, &self.request.id, &self.request.msg_hash)
        }

        fn share_with(&self, member: u16, sig: &BlsSigValue) -> SigShare {
            SigShare::new(
                self.quorum.llmq_type,
                self.quorum.quorum_hash,
                member,
                self.request.id.into(),
                self.request.msg_hash.into(),
                SigShareBytes::from_bytes(sig.to_bytes(BlsCtx::BASIC.scheme())),
            )
        }

        fn share(&self, member: u16) -> SigShare {
            self.share_with(member, &self.request.shares[&member])
        }

        fn env(&self, spork21: i64, steady_ms: i64) -> Env<'_> {
            self.env_with(&self.recsigs, spork21, steady_ms)
        }

        fn env_with<'a, R: RecSigReads>(
            &'a self,
            recsigs: &'a R,
            spork21: i64,
            steady_ms: i64,
        ) -> Env<'a, R> {
            SharesEnv {
                lookup: &self.lookup,
                recsigs,
                net: &self.net,
                recovery: &LlmqRecovery,
                signer: &self.signer,
                sporks: SporkFacts {
                    spork21_active: true,
                    spork21_value: spork21,
                },
                now: Now {
                    ms: 42_000,
                },
                steady_ms,
                bls: BlsCtx::BASIC,
                chain: &CHAIN,
            }
        }

        fn recover(&self, work: &OptimisticRecovery<FakeQuorum>) -> OptimisticOutcome {
            work.recover(&self.recsigs, &LlmqRecovery, BlsCtx::BASIC).unwrap()
        }
    }

    type Env<'a, R = FakeRecSigs> = SharesEnv<'a, FakeLookup, R, FakeNet, LlmqRecovery>;
    type Manager = SigSharesManager<FakeQuorum>;

    fn deferred(m: &Manager) -> usize {
        m.node_states.values().map(|s| s.deferred_sig_shares.size()).sum()
    }

    fn send(m: &mut Manager, f: &Fixture, peer: PeerId, share: SigShare) {
        assert!(m.on_sig_share(peer, vec![share], &f.env(0, 0)).is_empty());
    }

    /// Core's path without a fault: no share is verified, the recovered signature is.
    #[test]
    fn a_threshold_of_own_shares_starts_one_recovery() {
        let f = Fixture::new();
        let mut m = Manager::new();
        let signers = f.signers();
        for (n, &member) in signers[..f.threshold()].iter().enumerate() {
            assert!(m.dispatch_optimistic_recoveries().is_empty(), "{n} shares");
            send(&mut m, &f, member.into(), f.share(member));
        }
        assert_eq!((deferred(&m), m.pending_incoming_count()), (0, 0));
        assert_eq!(m.time_seen_for_sessions[&f.sign_hash()], 42);
        let mut work = m.dispatch_optimistic_recoveries();
        let work = work.pop().expect("one recovery");
        assert_eq!((work.unverified(), work.sign_hash()), (f.threshold(), f.sign_hash()));
        let OptimisticOutcome::Recovered(sig) = f.recover(&work) else {
            panic!("the recorded shares recover");
        };
        assert_eq!(sig.sig, f.request.recsig.to_bytes(BlsCtx::BASIC.scheme()));
        assert_eq!((sig.id, sig.msg_hash), (f.request.id, f.request.msg_hash));
        assert_eq!(m.optimistic.in_flight(), 1);
        m.finish_optimistic(work, false);
        assert_eq!(m.optimistic.in_flight(), 0);
        assert_eq!(m.pending_incoming_count(), 0);

        // The session had its recovery: a further share is verified on arrival until the
        // recovered signature ends the session.
        let last = signers[f.threshold()];
        send(&mut m, &f, last.into(), f.share(last));
        assert_eq!((deferred(&m), m.pending_incoming_count()), (0, 1));
        m.on_recovered_sig(&sig);
        assert_eq!(m.pending_incoming_count(), 0);
        assert!(m.optimistic.started.is_empty());
    }

    /// With a bad share among them the signature is invalid, and every unverified share goes to
    /// verification under its own sender, unless that was banned or left meanwhile.
    #[test]
    fn an_invalid_signature_sends_the_shares_to_verification() {
        let f = Fixture::new();
        let signers = &f.signers()[..f.threshold()];
        let (&bad, good) = signers.split_last().unwrap();
        let wrong = f.request.shares[&good[0]].clone();
        for (what, share) in [
            ("another member's signature", f.share_with(bad, &wrong)),
            (
                "bytes that are no signature",
                SigShare::new(
                    f.quorum.llmq_type,
                    f.quorum.quorum_hash,
                    bad,
                    f.request.id.into(),
                    f.request.msg_hash.into(),
                    SigShareBytes::from_bytes([0xff; 96]),
                ),
            ),
        ] {
            for sender in ["here", "banned", "gone"] {
                let mut m = Manager::new();
                for &member in good {
                    send(&mut m, &f, member.into(), f.share(member));
                }
                send(&mut m, &f, bad.into(), share.clone());
                let work = m.dispatch_optimistic_recoveries().pop().expect("one recovery");
                assert!(matches!(f.recover(&work), OptimisticOutcome::Invalid), "{what}");
                match sender {
                    "banned" => m.mark_banned(bad.into()),
                    "gone" => drop(m.node_states.remove(&bad.into())),
                    _ => {}
                }
                m.finish_optimistic(work, true);
                let pending = |p: u16| {
                    m.node_states.get(&p.into()).map_or(0, |s| s.pending_incoming_sig_shares.size())
                };
                assert!(good.iter().all(|&p| pending(p) == 1), "{what}");
                assert_eq!(pending(bad), usize::from(sender == "here"), "{what}, {sender}");
                assert_eq!(m.pending_reads.len(), m.pending_incoming_count());

                send(&mut m, &f, bad.into(), f.share(bad));
                assert_eq!(deferred(&m), 0, "one recovery for a session");
                assert!(m.dispatch_optimistic_recoveries().is_empty());
            }
        }
    }

    /// Verified shares count towards the threshold and come first, and a verified share can
    /// complete it.
    #[test]
    fn verified_shares_count_towards_the_threshold() {
        let f = Fixture::new();
        let signers = &f.signers()[..f.threshold()];
        let (&own, others) = signers.split_last().unwrap();
        let mut m = Manager::new();
        for &member in others {
            send(&mut m, &f, member.into(), f.share(member));
        }
        assert_eq!(deferred(&m), others.len());
        let effects =
            m.process_own_share(f.share(own), Arc::clone(&f.quorum), &f.env(0, 0)).unwrap();
        assert!(effects.is_empty());
        let work = m.dispatch_optimistic_recoveries().pop().expect("one recovery");
        assert_eq!((work.verified.len(), work.unverified()), (1, others.len()));
        assert!(matches!(f.recover(&work), OptimisticOutcome::Recovered(_)));
    }

    /// Verified at once: a share of another member, one of a peer without MNAUTH, and any share
    /// of a quorum that announces its shares.
    #[test]
    fn only_a_members_own_share_is_deferred() {
        let mut f = Fixture::new();
        let [first, second, ..] = f.signers()[..] else {
            panic!("two signers");
        };
        let count = |f: &Fixture, peer: PeerId, member, spork21| {
            let mut m = Manager::new();
            assert!(m.on_sig_share(peer, vec![f.share(member)], &f.env(spork21, 0)).is_empty());
            (deferred(&m), m.pending_incoming_count())
        };
        assert_eq!(count(&f, first.into(), first, 0), (1, 0));
        assert_eq!(count(&f, first.into(), second, 0), (0, 1));
        assert_eq!(count(&f, first.into(), first, OFF), (0, 1));
        f.net.connected.iter_mut().for_each(|p| p.verified_pro_tx = None);
        assert_eq!(count(&f, first.into(), first, 0), (0, 1));

        let mut f = Fixture::new();
        f.lookup.quorums.clear();
        let q = Arc::get_mut(&mut f.quorum).unwrap();
        q.params.size = 1;
        let key = (q.llmq_type.to_base(), q.quorum_hash);
        f.lookup.quorums.insert(key, Arc::clone(&f.quorum));
        assert_eq!(count(&f, first.into(), first, 0), (0, 1), "a single-member quorum");
    }

    /// A share that waited a second goes to verification.
    #[test]
    fn a_share_waits_a_second_at_most() {
        let f = Fixture::new();
        let member = f.signers()[0];
        let mut m = Manager::new();
        assert!(m.on_sig_share(member.into(), vec![f.share(member)], &f.env(0, 500)).is_empty());
        m.verify_overdue_deferred(1_499);
        assert_eq!((deferred(&m), m.pending_incoming_count()), (1, 0));
        assert!(m.has_dispatcher_work(), "the share is due in 1 ms");
        m.verify_overdue_deferred(1_500);
        assert_eq!((deferred(&m), m.pending_incoming_count()), (0, 1));
        assert!(!m.optimistic.maybe_deferred && m.has_dispatcher_work());
        assert_eq!(m.pending_reads.len(), 1);
    }

    /// 64 recoveries at a time; past them the shares stay deferred until a later share finds
    /// room.
    #[test]
    fn recoveries_in_flight_are_bounded() {
        let f = Fixture::new();
        let signers = f.signers();
        let mut m = Manager::new();
        let mut running =
            vec![Arc::clone(&m.optimistic.in_flight); MAX_OPTIMISTIC_RECOVERIES_IN_FLIGHT];
        for &member in &signers[..f.threshold()] {
            send(&mut m, &f, member.into(), f.share(member));
        }
        assert!(m.dispatch_optimistic_recoveries().is_empty());
        assert_eq!(deferred(&m), f.threshold());
        assert!(m.optimistic.started.is_empty());
        running.pop();
        let last = signers[f.threshold()];
        send(&mut m, &f, last.into(), f.share(last));
        let work = m.dispatch_optimistic_recoveries().pop().expect("one recovery");
        assert_eq!(work.unverified(), f.threshold() + 1);
        assert_eq!(m.optimistic.in_flight(), MAX_OPTIMISTIC_RECOVERIES_IN_FLIGHT);
        drop(work);
        assert_eq!(m.optimistic.in_flight(), running.len(), "dropped without an end");
    }

    /// Two peers with one member's identity: its share is taken from the first of them.
    #[test]
    fn a_member_connected_twice_counts_once() {
        let mut f = Fixture::new();
        let signers = f.signers();
        let twin = PeerId::from(u16::MAX);
        f.net.connected.push(PeerFacts {
            id: twin,
            verified_pro_tx: Some(f.quorum.members[usize::from(signers[0])]),
            common_version: 70_242,
        });
        let mut m = Manager::new();
        send(&mut m, &f, twin, f.share(signers[0]));
        for &member in &signers[..f.threshold() - 1] {
            send(&mut m, &f, member.into(), f.share(member));
        }
        assert!(m.dispatch_optimistic_recoveries().is_empty());
        let last = signers[f.threshold() - 1];
        send(&mut m, &f, last.into(), f.share(last));
        let work = m.dispatch_optimistic_recoveries().pop().expect("one recovery");
        assert_eq!((work.unverified(), deferred(&m)), (f.threshold(), 1));
        assert!(matches!(f.recover(&work), OptimisticOutcome::Recovered(_)));
    }

    /// Reads that always fail.
    struct Broken;

    impl RecSigReads for Broken {
        type Error = ();
        fn has_for_session(&self, _: &[u8; 32]) -> Result<bool, ()> {
            Err(())
        }
        fn has_for_signing(&self, _: LlmqType, _: &[u8; 32], _: &[u8; 32]) -> Result<bool, ()> {
            Err(())
        }
    }

    /// The reference tick runs the recovery and, if it was invalid, verifies the shares at once.
    #[test]
    fn the_tick_recovers_from_unverified_shares() {
        let f = Fixture::new();
        let signers = &f.signers()[..f.threshold()];
        let (&bad, good) = signers.split_last().unwrap();
        let wrong = f.share_with(bad, &f.request.shares[&good[0]]);
        let started = |last: SigShare| {
            let mut m = Manager::new();
            for &member in good {
                send(&mut m, &f, member.into(), f.share(member));
            }
            send(&mut m, &f, bad.into(), last);
            m
        };
        fn tick<R: RecSigReads>(m: &mut Manager, env: &Env<'_, R>) -> Option<Vec<SharesEffect>> {
            let op = FakeOperatorSigner::default();
            let mut rng = SeededRng::new(1);
            let (bls, facts) = (env.bls, env.signer);
            dispatcher_tick(m, env, &ReferenceVerifier, facts, &op, bls, bls, &mut rng, 0, 0)
                .ok()
                .map(|out| out.effects)
        }

        let mut m = started(f.share(bad));
        let effects = tick(&mut m, &f.env(0, 0)).unwrap();
        let [SharesEffect::Recovered(sig)] = &effects[..] else {
            panic!("one recovered signature");
        };
        assert_eq!(sig.sig, f.request.recsig.to_bytes(BlsCtx::BASIC.scheme()));

        let mut m = started(wrong);
        let effects = tick(&mut m, &f.env(0, 0)).unwrap();
        assert!(
            matches!(effects[..], [SharesEffect::Ban { peer, .. }] if peer == PeerId::from(bad))
        );
        assert_eq!(m.sig_shares.count_for_sign_hash(&f.sign_hash()), good.len());

        let mut m = started(f.share(bad));
        for &member in signers {
            let first = f.share(member);
            let second = SigShare::new(
                first.llmq_type(),
                first.quorum_hash(),
                member,
                [2; 32].into(),
                first.msg_hash(),
                first.sig_share(),
            );
            send(&mut m, &f, member.into(), second);
        }
        assert_eq!(m.optimistic.in_flight(), 2);
        assert!(tick(&mut m, &f.env_with(&Broken, 0, 0)).is_none());
        for &member in signers {
            let state = &m.node_states[&PeerId::from(member)];
            assert_eq!(state.pending_incoming_sig_shares.size(), 2, "member {member}");
        }
        assert_eq!(m.optimistic.in_flight(), 0);
    }

    /// Deferred shares count towards a peer's cap, and go with its session and its ban.
    #[test]
    fn deferred_shares_are_capped_and_removed() {
        let f = Fixture::new();
        let member = f.signers()[0];
        let peer = PeerId::from(member);
        let numbered = |n: u32| {
            let mut id = [0; 32];
            id[..4].copy_from_slice(&n.to_le_bytes());
            SigShare::new(
                f.quorum.llmq_type,
                f.quorum.quorum_hash,
                member,
                id.into(),
                [1; 32].into(),
                SigShareBytes::from_bytes([0; 96]),
            )
        };
        let mut m = Manager::new();
        for n in 0..=MAX_PENDING_PER_NODE as u32 {
            send(&mut m, &f, peer, numbered(n));
        }
        assert_eq!((deferred(&m), m.pending_incoming_count()), (MAX_PENDING_PER_NODE, 0));
        send(&mut m, &f, peer, f.share(f.signers()[1]));
        assert_eq!(m.pending_incoming_count(), 0, "one cap for both kinds");
        m.remove_session(numbered(0).sign_hash().as_bytes());
        assert_eq!(deferred(&m), MAX_PENDING_PER_NODE - 1);
        m.mark_banned(peer);
        assert_eq!(deferred(&m), 0);
        send(&mut m, &f, peer, numbered(1));
        assert_eq!(deferred(&m), 0, "a banned peer's share is dropped");

        let other = PeerId::from(f.signers()[1]);
        for n in 0..MAX_PENDING_TOTAL {
            assert!(m.has_room_for_incoming(other), "{n} shares");
            let state = m.node_states.entry(10_000 + (n / MAX_PENDING_PER_NODE) as PeerId);
            let captured = CapturedShare {
                share: numbered(n as u32),
                read: BlsCtx::BASIC,
            };
            let share = DeferredShare {
                captured,
                since_ms: 0,
            };
            state.or_default().deferred_sig_shares.add(&([0; 32], n as u16), share);
        }
        assert!(!m.has_room_for_incoming(other), "one cap for all peers");
    }

    /// A signature that arrived meanwhile ends the recovery without another look at the shares.
    #[test]
    fn a_signature_that_arrived_meanwhile_is_enough() {
        let mut f = Fixture::new();
        let mut m = Manager::new();
        for &member in &f.signers()[..f.threshold()] {
            send(&mut m, &f, member.into(), f.share(member));
        }
        let work = m.dispatch_optimistic_recoveries().pop().expect("one recovery");
        let key = (f.quorum.llmq_type.to_base(), f.request.id, f.request.msg_hash);
        f.recsigs.signatures.insert(key);
        assert!(matches!(f.recover(&work), OptimisticOutcome::AlreadyRecovered));
    }
}
