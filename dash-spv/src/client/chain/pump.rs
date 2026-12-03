//! The masternode request pump (SB15 §2.5): the one budget owner of every key the engine asks
//! for. It sends each request to an eligible peer under the caps, counts its attempts and
//! rounds, and correlates each reply with the request it answers before any engine call.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dash_clock::Clock;
use dash_consensus::primitives::{MnListDiffBls, P2pQrInfo};
use dash_mnlist::{Blame, LlmqConfig, MnChain, MnReject, MnRequest, MnViewError, RequestKey};
use dash_primitives::BlockHash;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_qrinfo::GetQRInfo;
use dashcore::network::message_sml::GetMnListDiff;
use tokio::sync::broadcast::{self, error::RecvError};

use super::mn_owner::MnPayload;
use crate::bridge::headers::block_hash_from_base;
use crate::network::{NetworkEvent, NetworkManager};
use crate::sml_engine::WORK_DIFF_DEPTH;

/// At most this many MN requests in flight in total.
const MAX_INFLIGHT: usize = 20;
/// At most this many MN requests in flight per peer.
const PEER_CAP: usize = 4;
/// At most this many `getqrinfo`s in flight per peer.
const QRINFO_PEER_CAP: usize = 1;
/// A round is spent once this many peers are in `tried`.
const ROUND_PEERS: usize = 3;
/// The wait after a spent round, and before a locally refused request is sent again.
pub(crate) const COOLDOWN: Duration = Duration::from_secs(30);
/// A `getmnlistd`'s deadline.
pub(crate) const DIFF_DEADLINE: Duration = Duration::from_secs(60);
/// A `getqrinfo`'s deadline by the key's attempt count, whichever peer and round it is in, the
/// last one past it.
pub(crate) const QRINFO_DEADLINES: [u64; 3] = [10, 30, 60];
/// `Engine` keys end with `request_failed` after this many spent rounds.
pub(crate) const ENGINE_ROUNDS: u32 = 2;

/// Who owns a key's terminal action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyClass {
    /// Established: after two spent rounds, `request_failed`, then `after_call`.
    Engine,
    /// Candidate: none. Each spent round is a `CoverageRoundSpent`, at most one per 30 s.
    Coverage,
}

/// One key's request and its budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
    pub(crate) req: MnRequest,
    /// The peer of the attempt in flight.
    pub(crate) peer: Option<SocketAddr>,
    /// The peer of the last attempt: while nothing is in flight, its reply still answers.
    pub(crate) last: Option<SocketAddr>,
    pub(crate) tried: Vec<SocketAddr>,
    /// Rounds spent.
    pub(crate) round: u32,
    /// Attempts sent, across rounds.
    pub(crate) attempts: u32,
    pub(crate) deadline: Option<Instant>,
    pub(crate) cooldown_until: Option<Instant>,
    pub(crate) class: KeyClass,
}

impl Sent {
    fn new(req: MnRequest, class: KeyClass) -> Self {
        Sent {
            req,
            peer: None,
            last: None,
            tried: Vec::new(),
            round: 0,
            attempts: 0,
            deadline: None,
            cooldown_until: None,
            class,
        }
    }

    fn given_up(&self) -> bool {
        self.class == KeyClass::Engine && self.round >= ENGINE_ROUNDS
    }

    /// Whether a reply from `peer` is this key's: the attempt in flight, or with none in flight
    /// the last attempt's.
    fn awaits(&self, peer: SocketAddr) -> bool {
        self.peer.or(self.last) == Some(peer)
    }
}

/// What the pump asks its host to do, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PumpOut {
    Send(SocketAddr, MnRequest),
    /// A correlated reply's payload fault, for [`report_mn_misbehaviour`].
    Misbehaved(SocketAddr, MnReject),
    /// A `Coverage` key spent a round over `tried`.
    RoundSpent {
        key: RequestKey,
        tried: Vec<SocketAddr>,
    },
    /// An `Engine` key spent its rounds: `request_failed`, then `after_call`.
    Failed(RequestKey),
}

/// A reply the pump matched with the request it answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Correlated {
    pub(crate) key: RequestKey,
    pub(crate) req: MnRequest,
}

/// The pump's state: `inflight` against the last `wanted`, and the eligible peers.
pub(crate) struct Pump {
    class: KeyClass,
    wanted: BTreeMap<RequestKey, MnRequest>,
    inflight: BTreeMap<RequestKey, Sent>,
    /// The peers whose reply to a key was accepted, while the key is wanted: a key asked again
    /// goes to another eligible peer while one is left.
    answered: BTreeMap<RequestKey, Vec<SocketAddr>>,
    /// Picks among equally loaded peers, so no address is every pump's first choice.
    tie: usize,
    /// Connected and not banned.
    peers: Vec<SocketAddr>,
    banned: BTreeSet<SocketAddr>,
    out: VecDeque<PumpOut>,
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) log: log::MnRequestLog,
}

impl Pump {
    pub(crate) fn new(class: KeyClass) -> Self {
        Pump {
            class,
            wanted: BTreeMap::new(),
            inflight: BTreeMap::new(),
            answered: BTreeMap::new(),
            tie: rand::random::<u32>() as usize,
            peers: Vec::new(),
            banned: BTreeSet::new(),
            out: VecDeque::new(),
            #[cfg(any(test, feature = "test-utils"))]
            log: log::MnRequestLog::default(),
        }
    }

    /// Every key, and every key from now on, in `class`. A key that moves to `Engine` with its
    /// rounds spent keeps one round, whose end is its terminal action.
    pub(crate) fn set_class(&mut self, class: KeyClass) {
        self.class = class;
        for sent in self.inflight.values_mut() {
            sent.class = class;
            if class == KeyClass::Engine {
                sent.round = sent.round.min(ENGINE_ROUNDS - 1);
            }
        }
    }

    pub(crate) fn inflight(&self) -> &BTreeMap<RequestKey, Sent> {
        &self.inflight
    }

    /// Tests: the pick among equally loaded peers; 0 takes the lowest address.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn set_tie(&mut self, tie: usize) {
        self.tie = tie;
    }

    #[cfg(test)]
    pub(crate) fn answered(&self) -> &BTreeMap<RequestKey, Vec<SocketAddr>> {
        &self.answered
    }

    /// The next deadline or cooldown end.
    pub(crate) fn next_wake(&self) -> Option<Instant> {
        self.inflight.values().filter_map(|s| s.deadline.or(s.cooldown_until)).min()
    }

    pub(crate) fn take(&mut self) -> Option<PumpOut> {
        self.out.pop_front()
    }

    /// Against `wanted`, the engine's requests: a key no longer wanted, or wanted with another
    /// request, is cancelled (its late reply is obsolete); one wanted with the same request
    /// keeps its `Sent`; a key no longer wanted forgets which peers answered it; then every
    /// wanted key not in flight is sent if it can be.
    pub(crate) fn reconcile(&mut self, wanted: Vec<MnRequest>, now: Instant) {
        self.wanted = wanted.into_iter().map(|r| (r.key(), r)).collect();
        let wanted = &self.wanted;
        self.inflight.retain(|key, sent| wanted.get(key) == Some(&sent.req));
        self.answered.retain(|key, _| wanted.contains_key(key));
        self.pass(now);
    }

    /// The pump timer: deadlines and cooldowns at `now`.
    pub(crate) fn tick(&mut self, now: Instant) {
        self.pass(now);
    }

    /// `PeersUpdated`: an attempt in flight to a peer no longer connected failed.
    pub(crate) fn peers_updated(&mut self, peers: Vec<SocketAddr>, now: Instant) {
        self.peers = peers.into_iter().filter(|p| !self.banned.contains(p)).collect();
        self.peers.sort_unstable();
        self.peers.dedup();
        let peers = self.peers.clone();
        self.fail_where(|p| !peers.contains(&p), Outcome::Disconnected);
        self.pass(now);
    }

    /// A peer disconnected.
    pub(crate) fn peer_lost(&mut self, peer: SocketAddr, now: Instant) {
        self.peers.retain(|p| *p != peer);
        self.fail_where(|p| p == peer, Outcome::Disconnected);
        self.pass(now);
    }

    /// `send_to` returned `false`: a disconnect for that attempt.
    pub(crate) fn send_failed(&mut self, key: RequestKey, peer: SocketAddr, now: Instant) {
        let mut log = self.log_handle();
        if let Some(sent) = self.inflight.get_mut(&key).filter(|s| s.peer == Some(peer)) {
            fail(sent, Outcome::Disconnected, &mut log);
        }
        self.pass(now);
    }

    fn fail_where(&mut self, f: impl Fn(SocketAddr) -> bool, why: Outcome) {
        let mut log = self.log_handle();
        for sent in self.inflight.values_mut() {
            if sent.peer.is_some_and(&f) {
                fail(sent, why, &mut log);
            }
        }
    }

    /// The key `payload` from `peer` answers, before any engine call: a `getmnlistd` that
    /// [`Sent::awaits`] `peer`'s reply for, for exactly its target and base, or a `getqrinfo`
    /// awaiting `peer`'s reply whose request it answers on `chain` (rules 1 and 2). Anything
    /// else, or any reply from a banned peer, is `Obsolete`.
    pub(crate) fn correlate(
        &mut self,
        peer: SocketAddr,
        payload: &MnPayload,
        chain: &dyn MnChain,
        cfg: &LlmqConfig,
    ) -> Result<Option<Correlated>, MnViewError> {
        let genesis = BlockHash::from(*cfg.params().consensus.hash_genesis_block.as_bytes());
        let banned = self.banned.contains(&peer);
        let to_peer = |s: &&Sent| !banned && s.awaits(peer);
        let found = match payload {
            MnPayload::Diff(d) => {
                let key = RequestKey::MnListDiff(d.block_hash());
                self.inflight.get(&key).filter(to_peer).filter(|s| {
                    matches!(&s.req, MnRequest::MnListDiff { base, .. }
                        if base.unwrap_or_else(null) == d.base_block_hash())
                })
            }
            MnPayload::QrInfo(q) => {
                let mut found = None;
                for sent in self.inflight.values().filter(to_peer) {
                    if let MnRequest::QrInfo {
                        request,
                        request_height,
                        bases,
                    } = &sent.req
                    {
                        let ancestor = |hash, height| on_chain_ancestor(chain, hash, height);
                        let request = (*request, *request_height);
                        if qrinfo_answers(q, request, bases, genesis, ancestor)? {
                            found = Some(sent);
                            break;
                        }
                    }
                }
                found
            }
            MnPayload::Failed(_) => None,
        };
        let found = found.map(|s| Correlated {
            key: s.req.key(),
            req: s.req.clone(),
        });
        if found.is_none() {
            self.log_handle().note(None, Some(peer), self.class, Outcome::Obsolete);
        }
        Ok(found)
    }

    /// A correlated reply's outcome by `MnReject::blame()`, on the attempt that received it. The
    /// host then reconciles against the engine's requests after the apply, which sends what the
    /// engine still wants. `Ok` ends the key's `Sent`, so a key asked again starts afresh, and
    /// notes `peer` as having answered it.
    /// `Payload` spends the attempt in flight, if it is `peer`'s, and reports `peer` to the choke
    /// point. `Local` ends the `Sent` with no attempt spent and the rounds kept: a different
    /// request is sent at once, the same one after the cooldown. `Storage` leaves everything to
    /// the host's fail-stop. A reply to an attempt that already failed spends nothing more.
    pub(crate) fn outcome(
        &mut self,
        c: &Correlated,
        peer: SocketAddr,
        result: Result<(), &MnReject>,
        now: Instant,
    ) {
        let mut log = self.log_handle();
        let same = self.inflight.get_mut(&c.key).filter(|s| s.req == c.req && s.awaits(peer));
        match result.err().map(|r| (r, r.blame())) {
            None => {
                log.note(Some(&c.req), Some(peer), self.class, Outcome::Applied);
                self.inflight.remove(&c.key);
                let answered = self.answered.entry(c.key).or_default();
                if !answered.contains(&peer) {
                    answered.push(peer);
                }
            }
            Some((reject, Blame::Payload)) => {
                let spent = same.is_some_and(|sent| {
                    sent.last = None;
                    fail(sent, Outcome::Payload, &mut log)
                });
                if !spent {
                    log.note(Some(&c.req), Some(peer), self.class, Outcome::Payload);
                }
                self.out.push_back(PumpOut::Misbehaved(peer, reject.clone()));
                if bans(reject) {
                    self.banned.insert(peer);
                    self.peers.retain(|p| *p != peer);
                    self.fail_where(|p| p == peer, Outcome::Disconnected);
                }
            }
            Some((_, Blame::Local)) => {
                log.note(Some(&c.req), Some(peer), self.class, Outcome::Local);
                if let Some(sent) = same {
                    *sent = Sent {
                        cooldown_until: Some(now + COOLDOWN),
                        round: sent.round,
                        attempts: sent.attempts,
                        ..Sent::new(sent.req.clone(), sent.class)
                    };
                }
            }
            Some((_, Blame::Storage)) => {}
        }
    }

    /// Deadlines, then cooldowns, then each wanted key not in flight: sent to its next peer,
    /// or its round spent, or left waiting for a peer or for capacity. The next peer is untried,
    /// and one that has not answered the key while such a peer is left; among those, the least
    /// loaded, a tie picked by `tie`.
    fn pass(&mut self, now: Instant) {
        let mut log = self.log_handle();
        for sent in self.inflight.values_mut() {
            if sent.deadline.is_some_and(|d| d <= now) {
                fail(sent, Outcome::Timeout, &mut log);
            }
            if sent.cooldown_until.is_some_and(|c| c <= now) {
                sent.cooldown_until = None;
                sent.tried.clear();
            }
        }
        let mut load: BTreeMap<SocketAddr, (usize, usize)> =
            self.peers.iter().map(|p| (*p, (0, 0))).collect();
        let mut total = 0;
        for sent in self.inflight.values() {
            if let Some(peer) = sent.peer {
                total += 1;
                let l = load.entry(peer).or_default();
                l.0 += 1;
                l.1 += usize::from(is_qrinfo(&sent.req));
            }
        }
        for (key, req) in &self.wanted {
            let sent =
                self.inflight.entry(*key).or_insert_with(|| Sent::new(req.clone(), self.class));
            if sent.peer.is_some()
                || sent.cooldown_until.is_some()
                || sent.given_up()
                || self.peers.is_empty()
            {
                continue;
            }
            if sent.tried.len() >= ROUND_PEERS || self.peers.iter().all(|p| sent.tried.contains(p))
            {
                sent.round += 1;
                log.note(Some(&sent.req), None, sent.class, Outcome::RoundSpent);
                if sent.given_up() {
                    log.note(Some(&sent.req), None, sent.class, Outcome::Failed);
                    self.out.push_back(PumpOut::Failed(*key));
                    continue;
                }
                sent.cooldown_until = Some(now + COOLDOWN);
                if sent.class == KeyClass::Coverage {
                    self.out.push_back(PumpOut::RoundSpent {
                        key: *key,
                        tried: sent.tried.clone(),
                    });
                }
                continue;
            }
            if total >= MAX_INFLIGHT {
                continue;
            }
            let qrinfo = is_qrinfo(&sent.req);
            let answered = self.answered.get(key).map_or(&[][..], Vec::as_slice);
            let untried = || self.peers.iter().filter(|p| !sent.tried.contains(p));
            let unanswered = untried().any(|p| !answered.contains(p));
            let open: Vec<_> = untried()
                .filter(|p| !unanswered || !answered.contains(p))
                .map(|p| (load[p], *p))
                .filter(|((all, qr), _)| *all < PEER_CAP && !(qrinfo && *qr >= QRINFO_PEER_CAP))
                .collect();
            let Some(least) = open.iter().map(|(l, _)| *l).min() else {
                continue;
            };
            let tied: Vec<_> = open.into_iter().filter(|(l, _)| *l == least).collect();
            let peer = tied[self.tie % tied.len()].1;
            let l = load.get_mut(&peer).expect("an eligible peer");
            l.0 += 1;
            l.1 += usize::from(qrinfo);
            total += 1;
            let deadline = match qrinfo {
                true => Duration::from_secs(
                    QRINFO_DEADLINES[(sent.attempts as usize).min(QRINFO_DEADLINES.len() - 1)],
                ),
                false => DIFF_DEADLINE,
            };
            sent.attempts += 1;
            sent.peer = Some(peer);
            sent.last = Some(peer);
            sent.deadline = Some(now + deadline);
            self.out.push_back(PumpOut::Send(peer, sent.req.clone()));
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn log_handle(&self) -> log::MnRequestLog {
        self.log.clone()
    }

    #[cfg(not(any(test, feature = "test-utils")))]
    fn log_handle(&self) -> log::MnRequestLog {
        log::MnRequestLog
    }
}

/// The null hash: a `getmnlistd` with no base.
fn null() -> BlockHash {
    BlockHash::from([0; 32])
}

/// A failed attempt: the peer joins `tried`. `false` with none in flight.
fn fail(sent: &mut Sent, why: Outcome, log: &mut log::MnRequestLog) -> bool {
    let Some(peer) = sent.peer.take() else {
        return false;
    };
    log.note(Some(&sent.req), Some(peer), sent.class, why);
    sent.deadline = None;
    if !sent.tried.contains(&peer) {
        sent.tried.push(peer);
    }
    true
}

fn is_qrinfo(req: &MnRequest) -> bool {
    matches!(req, MnRequest::QrInfo { .. })
}

/// The ancestor of `hash` at `height` on `chain`: none off it.
fn on_chain_ancestor(
    chain: &dyn MnChain,
    hash: BlockHash,
    height: u32,
) -> Result<Option<BlockHash>, MnViewError> {
    let Some(id) = chain.lookup(&hash)? else {
        return Ok(None);
    };
    let Some(at) = chain.ancestry().ancestor(id, height)? else {
        return Ok(None);
    };
    Ok(Some(chain.ancestry().header(at)?.hash))
}

/// Whether `q` answers `getqrinfo(bases, request)` at the request's height: rule 1, H's work
/// block is the ancestor of the request at its height − `WORK_DIFF_DEPTH`; then rule 2.
pub(crate) fn qrinfo_answers<E>(
    q: &P2pQrInfo,
    (request, request_height): (BlockHash, u32),
    bases: &[BlockHash],
    genesis: BlockHash,
    ancestor: impl Fn(BlockHash, u32) -> Result<Option<BlockHash>, E>,
) -> Result<bool, E> {
    let Some(work) = request_height.checked_sub(WORK_DIFF_DEPTH) else {
        return Ok(false);
    };
    if ancestor(request, work)? != Some(q.diff_h().block_hash()) {
        return Ok(false);
    }
    Ok(qrinfo_bases_fit(q, bases, genesis))
}

/// Rule 2: each diff's base in `q` is null (the zero hash or `genesis`, the empty list), one of
/// `bases`, or the target of a diff earlier in Core's construction order (the extra cycles, the
/// target cycles oldest first, H's work block, the tip).
pub(crate) fn qrinfo_bases_fit(q: &P2pQrInfo, bases: &[BlockHash], genesis: BlockHash) -> bool {
    let diffs: Vec<MnListDiffBls<'_>> = q
        .mn_list_diff_list_bls()
        .chain(q.diff_h_4c_bls())
        .chain([q.diff_h_3c_bls(), q.diff_h_2c_bls(), q.diff_h_c_bls(), q.diff_h_bls()])
        .chain([q.diff_tip_bls()])
        .collect();
    let mut known: Vec<BlockHash> = bases.iter().copied().chain([null(), genesis]).collect();
    for d in diffs {
        if !known.contains(&d.base_block_hash()) {
            return false;
        }
        known.push(d.block_hash());
    }
    true
}

/// Whether the choke point bans for `reject`: a bad coinbase proof only (DEC-2354 Q1).
pub(crate) fn bans(reject: &MnReject) -> bool {
    matches!(reject, MnReject::CbTxProof(_))
}

/// The one choke point for a peer's masternode payload (DEC-2354): weight 100, through
/// `ban_peer`, for the kinds [`bans`] names; every other payload fault is reported with no
/// action. No score is kept.
pub(crate) async fn report_mn_misbehaviour(
    net: &dyn NetworkManager,
    peer: SocketAddr,
    reject: &MnReject,
) {
    if bans(reject) {
        tracing::warn!("banning {peer} for a masternode payload: {reject}");
        net.ban_peer(peer).await;
    } else {
        tracing::info!("{peer} sent a masternode payload that was refused: {reject}");
    }
}

/// The request as the wire message.
pub(crate) fn message(req: &MnRequest) -> NetworkMessage {
    match req {
        MnRequest::MnListDiff {
            base,
            target,
            ..
        } => NetworkMessage::GetMnListD(GetMnListDiff {
            base_block_hash: block_hash_from_base(&base.unwrap_or_else(null)),
            block_hash: block_hash_from_base(target),
        }),
        MnRequest::QrInfo {
            request,
            bases,
            ..
        } => NetworkMessage::GetQRInfo(GetQRInfo {
            base_block_hashes: bases.iter().map(block_hash_from_base).collect(),
            block_request_hash: block_hash_from_base(request),
            extra_share: false,
        }),
    }
}

/// The network and the clock a host's pump runs on.
#[derive(Clone)]
pub(crate) struct MnNet {
    pub(crate) network: Arc<dyn NetworkManager>,
    pub(crate) clock: Arc<dyn Clock>,
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) log: log::MnRequestLog,
    /// Tests: the pump's pick among equally loaded peers; `None` keeps its random one.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) tie: Option<usize>,
}

/// What wakes a host's pump besides an engine call.
#[derive(Clone, Debug)]
pub(crate) enum PumpEvent {
    Peers(Vec<SocketAddr>),
    Lost(SocketAddr),
    Timer,
}

/// A host's pump on its network.
pub(crate) struct HostPump {
    pub(crate) pump: Pump,
    net: MnNet,
    events: Option<broadcast::Receiver<NetworkEvent>>,
}

impl HostPump {
    /// The pump on `net`, its peers the connected ones.
    pub(crate) async fn start(net: MnNet, class: KeyClass) -> Self {
        let events = Some(net.network.events());
        let mut pump = Pump::new(class);
        #[cfg(any(test, feature = "test-utils"))]
        {
            pump.log = net.log.clone();
            if let Some(tie) = net.tie {
                pump.set_tie(tie);
            }
        }
        let peers = net.network.connected_peers().await;
        pump.peers_updated(peers, net.clock.steady());
        HostPump {
            pump,
            net,
            events,
        }
    }

    pub(crate) fn now(&self) -> Instant {
        self.net.clock.steady()
    }

    /// The next network event, or the pump timer.
    pub(crate) async fn next(&mut self) -> PumpEvent {
        let wait = self.pump.next_wake().map(|w| w.saturating_duration_since(self.now()));
        let timer = async move {
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        let events = async {
            match self.events.as_mut() {
                Some(events) => events.recv().await,
                None => std::future::pending().await,
            }
        };
        let event = tokio::select! {
            () = timer => return PumpEvent::Timer,
            event = events => event,
        };
        match event {
            Ok(NetworkEvent::PeersUpdated {
                addresses,
                ..
            }) => PumpEvent::Peers(addresses),
            Ok(NetworkEvent::PeerDisconnected(peer)) => PumpEvent::Lost(peer),
            Ok(NetworkEvent::PeerConnected(_)) | Err(RecvError::Lagged(_)) => {
                PumpEvent::Peers(self.net.network.connected_peers().await)
            }
            Err(RecvError::Closed) => {
                self.events = None;
                PumpEvent::Timer
            }
        }
    }

    pub(crate) fn on(&mut self, event: PumpEvent) {
        let now = self.now();
        match event {
            PumpEvent::Peers(peers) => self.pump.peers_updated(peers, now),
            PumpEvent::Lost(peer) => self.pump.peer_lost(peer, now),
            PumpEvent::Timer => self.pump.tick(now),
        }
    }

    /// Runs the pump's sends and reports; returns the host's own outs, in order.
    pub(crate) async fn flush(&mut self) -> Vec<PumpOut> {
        let mut host = Vec::new();
        while let Some(out) = self.pump.take() {
            match out {
                PumpOut::Send(peer, req) => {
                    if !self.net.network.send_to(peer, message(&req)).await {
                        let now = self.now();
                        self.pump.send_failed(req.key(), peer, now);
                    }
                }
                PumpOut::Misbehaved(peer, reject) => {
                    report_mn_misbehaviour(&*self.net.network, peer, &reject).await
                }
                out => host.push(out),
            }
        }
        host
    }
}

/// [`HostPump::next`] on a host's pump, or never with none.
pub(crate) async fn next_event(pump: &mut Option<HostPump>) -> PumpEvent {
    match pump {
        Some(pump) => pump.next().await,
        None => std::future::pending().await,
    }
}

/// What happened to an attempt or a reply, as [`log::MnRequestLog`] records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Applied,
    Payload,
    Local,
    Obsolete,
    Timeout,
    Disconnected,
    RoundSpent,
    Failed,
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) mod log {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use dash_mnlist::MnRequest;
    use dash_primitives::BlockHash;
    use parking_lot::Mutex;

    use super::KeyClass;
    pub(crate) use super::Outcome;

    /// One entry: the kind (its phase), the target height and base asked, the peer, the
    /// outcome. An obsolete reply names no request.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Entry {
        pub(crate) kind: KeyClass,
        pub(crate) target_height: Option<u32>,
        pub(crate) base: Option<BlockHash>,
        pub(crate) peer: Option<SocketAddr>,
        pub(crate) outcome: Outcome,
    }

    /// Tests: every pump outcome, in order.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct MnRequestLog(Arc<Mutex<Vec<Entry>>>);

    impl MnRequestLog {
        pub(super) fn note(
            &mut self,
            req: Option<&MnRequest>,
            peer: Option<SocketAddr>,
            kind: KeyClass,
            outcome: Outcome,
        ) {
            let (target_height, base) = match req {
                Some(MnRequest::MnListDiff {
                    base,
                    target_height,
                    ..
                }) => (Some(*target_height), *base),
                Some(MnRequest::QrInfo {
                    request_height,
                    bases,
                    ..
                }) => (Some(*request_height), bases.last().copied()),
                None => (None, None),
            };
            self.0.lock().push(Entry {
                kind,
                target_height,
                base,
                peer,
                outcome,
            });
        }

        pub(crate) fn entries(&self) -> Vec<Entry> {
            self.0.lock().clone()
        }

        /// How many entries have `outcome`.
        pub(crate) fn count(&self, outcome: Outcome) -> usize {
            self.0.lock().iter().filter(|e| e.outcome == outcome).count()
        }
    }
}

/// Nothing is recorded outside tests.
#[cfg(not(any(test, feature = "test-utils")))]
mod log {
    pub(super) struct MnRequestLog;

    impl MnRequestLog {
        pub(super) fn note(
            &mut self,
            _: Option<&dash_mnlist::MnRequest>,
            _: Option<std::net::SocketAddr>,
            _: super::KeyClass,
            _: super::Outcome,
        ) {
        }
    }
}
