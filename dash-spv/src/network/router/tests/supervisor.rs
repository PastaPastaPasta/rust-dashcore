//! The router's peer supervisor (SB16 S6d, C6, D10, D11): the bad-lag rule and its last resort,
//! the underserving swap and its cooldown, and DEC-2741 (b)'s two exemptions, with the dial and
//! flow tasks running.

use dash_p2p::OpenError;

use super::dial::{admitted, dialling, gone, known, v1, Cue, Double};
use super::flow::measured;
use super::send::{get_cfheaders, subscription};
use super::*;
use crate::network::manager::{FILL_TICK, FLOW_TICK, SWAP_COOLDOWN};
use crate::network::peer::HANDSHAKE_TIMEOUT;
use std::net::{IpAddr, Ipv4Addr};

const PINNED: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 19999);
const PINNED2: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8)), 19999);
const PINNED3: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(9, 6, 7, 8)), 19999);

/// Answers the router's first ping on `at`'s connection `secs` seconds of node time later, so
/// its first pong's round trip is that, at least 1 ms, and waits until the router has it.
async fn pong(r: &SpvRouter, d: &Double, clock: &Shifted, at: SocketAddr, secs: i64) {
    let (peer, sock) = d.fars.lock()[&at].clone();
    let mut far = Far::new(r, sock);
    until(|| far.count("ping") > 0).await;
    let nonce = far.last("ping").expect("our ping");
    clock.node.fetch_add(secs, Ordering::Relaxed);
    far.send("pong", &nonce);
    until(|| r.shared.conns.lock().get(&peer.id()).is_none_or(|c| c.ping_ms.is_some())).await;
}

/// Gives `peer`'s limiter about `rate` bytes/s of measured service, as after a bulk download,
/// once the flow task lists it, and waits until the router has it. Idle, it keeps that rate.
async fn measure(r: &SpvRouter, peer: &PeerHandle, rate: u64) {
    until(|| r.shared.flow.lock().peers.contains_key(&peer.id())).await;
    let flow = measured(rate);
    let serving = flow.serving_rate();
    r.shared.flow.lock().peers.get_mut(&peer.id()).expect("listed").flow = flow;
    until(|| r.shared.conns.lock().get(&peer.id()).is_some_and(|c| c.serving == serving)).await;
}

/// Whether `at` has a back-off entry of either kind or is discouraged.
fn penalised(r: &SpvRouter, at: SocketAddr) -> bool {
    r.shared.backoff.lock().contains_key(&at)
        || r.shared.dial_backoff.lock().contains_key(&at)
        || r.core.banlist().is_discouraged(&NetAddr::from_ip(at.ip()))
}

type Pair = (SpvRouter, Arc<Double>, Arc<Shifted>, [PeerHandle; 2], [SocketAddr; 2]);

/// A started router dialling `config`'s first two configured peers, the others refused until a
/// test cues them, or two it puts in AddrMan, with `max_peers` 2 and both admitted, and their
/// addresses. AddrMan's own key decides which addresses it takes, so tests use the ones returned.
async fn pair_with(mut config: ClientConfig) -> Pair {
    config.max_peers = 2;
    let (r, d, clock) = dialling(&config);
    for at in config.peers.iter().skip(2) {
        d.cue(*at, Cue::Refuse(OpenError::AlreadyConnected));
    }
    let at = match &config.peers[..] {
        [] => known(&r, 2),
        peers => peers[..2].to_vec(),
    };
    let at: [SocketAddr; 2] = at.try_into().expect("two peers");
    r.start().await;
    let a = admitted(&r, &d, at[0]).await;
    let b = admitted(&r, &d, at[1]).await;
    (r, d, clock, [a, b], at)
}

async fn pair() -> Pair {
    pair_with(v1()).await
}

/// [`pair`], both kept by the bad-lag rule with 1 ms first pongs.
async fn full_pair() -> Pair {
    full_pair_with(v1()).await
}

/// [`pair_with`], both kept by the bad-lag rule with 1 ms first pongs.
async fn full_pair_with(config: ClientConfig) -> Pair {
    let (r, d, clock, peers, at) = pair_with(config).await;
    for at in at {
        pong(&r, &d, &clock, at, 0).await;
    }
    (r, d, clock, peers, at)
}

fn swapped_at(r: &SpvRouter) -> Option<std::time::Instant> {
    r.shared.supervisor.lock().last_swap
}

/// The position of `event` among those sent.
fn sent_at(r: &SpvRouter, event: &NetworkEvent) -> Option<usize> {
    r.shared.sent.lock().iter().position(|(sent, _)| sent == event)
}

async fn stopped(r: &SpvRouter) {
    tokio::time::timeout(Duration::from_secs(60), r.stop()).await.expect("stopped");
}

/// D11, Q4, R-f: a peer whose first pong takes at least three times the best and 1 s is closed
/// at that pong, well inside its 5 s, its address first in the next round as a probed peer
/// (discovery.rs `get`); as the only admitted peer left, the last resort, it is kept.
#[tokio::test(start_paused = true)]
async fn bad_lag_peer_closed_at_its_first_pong_unless_last_resort() {
    let (r, d, clock, [_a, b], [at_a, at_b]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    let others = known(&r, 2);
    let admitted_at =
        r.shared.conns.lock()[&b.id()].judge_at.expect("admitted") - HANDSHAKE_TIMEOUT;
    pong(&r, &d, &clock, at_b, 2).await;
    let ponged = tokio::time::Instant::now();
    until(|| b.disconnect_requested()).await;
    let closed = tokio::time::Instant::now();
    assert!(
        closed - ponged < Duration::from_secs(1),
        "closed {:?} after its pong",
        closed - ponged
    );
    assert!(closed.into_std() < admitted_at + HANDSHAKE_TIMEOUT, "closed at its deadline");
    until(|| d.opened().len() == 2 + 1 + others.len()).await;
    assert_eq!(d.opened()[2], at_b, "the probed peer did not go first");
    stopped(&r).await;

    let (r, d, clock, [a, b], [at_a, at_b]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    d.cue(at_a, Cue::Refuse(OpenError::AlreadyConnected));
    finalized(&r, &a).await;
    pong(&r, &d, &clock, at_b, 2).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!b.disconnect_requested(), "the last resort was closed");
    assert_eq!(r.connected_peers(), [at_b]);
    stopped(&r).await;
}

/// D11, Q4: a peer with no pong 5 s after its admission has lag 0, which is bad: it is closed
/// then unless it is the last resort, which is kept.
#[tokio::test(start_paused = true)]
async fn no_pong_within_five_seconds_counts_as_bad_lag() {
    let (r, d, clock, [_a, b], [at_a, at_b]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    let due = r.shared.conns.lock()[&b.id()].judge_at.expect("admitted");
    tokio::time::sleep_until(tokio::time::Instant::from_std(due) - Duration::from_millis(500))
        .await;
    assert!(!b.disconnect_requested(), "closed before its 5 s");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(b.disconnect_requested(), "silent past its 5 s and kept");
    gone(&r, &b).await;
    assert!(!penalised(&r, at_b), "a bad-lag close penalised it");
    stopped(&r).await;

    let mut config = v1();
    config.max_peers = 1;
    let (r, d, _clock) = dialling(&config);
    let at = known(&r, 1)[0];
    r.start().await;
    let only = admitted(&r, &d, at).await;
    tokio::time::sleep(HANDSHAKE_TIMEOUT * 2).await;
    assert!(!only.disconnect_requested(), "the silent last resort was closed");
    stopped(&r).await;
}

/// R-f, R-h: a bad-lag close gives the address no back-off of either kind and no
/// discouragement, as legacy's stash gives no `Ban`, whether it came from AddrMan or is a
/// configured peer, whose failing streak it leaves alone (DEC-2760: nothing was asked).
#[tokio::test(start_paused = true)]
async fn a_supervisor_close_leaves_no_back_off() {
    let mut config = v1();
    config.peers = vec![PINNED, PINNED2];
    for config in [v1(), config] {
        let (r, d, clock, [_a, b], [first, second]) = pair_with(config).await;
        pong(&r, &d, &clock, first, 0).await;
        d.cue(second, Cue::Refuse(OpenError::AlreadyConnected));
        pong(&r, &d, &clock, second, 2).await;
        gone(&r, &b).await;
        assert!(!penalised(&r, second), "{second}: penalised");
        assert_eq!(r.shared.pinned.lock().get(&second).copied().unwrap_or(0), 0, "{second}");
        let failing = r
            .shared
            .sent
            .lock()
            .iter()
            .any(|(event, _)| matches!(event, NetworkEvent::PinnedPeerFailing { .. }));
        assert!(!failing, "{second}: reported failing");
        stopped(&r).await;
    }
}

/// R-h, DEC-2741 (a): with the set full, one connection measured below a quarter of the best is
/// named and a replacement dialled. The slow one stays while the replacement is admitted, the
/// set one past `max_peers`, and is closed with no back-off once the replacement's first pong
/// judges it good, as legacy swaps only for a replacement whose ping passed (manager.rs
/// `repair_round`). A configured peer swapped out keeps no back-off and no failing streak.
#[tokio::test(start_paused = true)]
async fn underserving_peer_swapped_after_its_replacement_is_judged_good() {
    let mut pinned = v1();
    pinned.peers = vec![PINNED, PINNED2, PINNED3];
    for config in [v1(), pinned] {
        let (r, d, clock, [a, b], [at_a, at_b]) = full_pair_with(config.clone()).await;
        let c = config.peers.get(2).copied().unwrap_or_else(|| known(&r, 1)[0]);
        d.cue(c, Cue::Attach);
        let opens = d.opens_of(c);
        measure(&r, &a, 1_000_000).await;
        measure(&r, &b, 100_000).await;
        until(|| d.opens_of(c) == opens + 1).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!b.disconnect_requested(), "swapped out before its replacement was admitted");
        admitted(&r, &d, c).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!b.disconnect_requested(), "swapped out before its replacement was judged");
        assert_eq!(r.connected_count(), 3, "the pending pair is not both kept");
        assert_eq!(swapped_at(&r), None);
        pong(&r, &d, &clock, c, 0).await;
        until(|| b.disconnect_requested()).await;
        assert!(swapped_at(&r).is_some());
        gone(&r, &b).await;
        let joined = sent_at(&r, &NetworkEvent::PeerConnected(c)).expect("announced");
        let left = sent_at(&r, &NetworkEvent::PeerDisconnected(at_b)).expect("announced");
        assert!(joined < left, "the swap left before its replacement joined");
        let mut peers = r.connected_peers();
        peers.sort();
        let mut want = [at_a, c];
        want.sort();
        assert_eq!(peers, want);
        assert!(!penalised(&r, at_b), "{at_b}: a swap penalised it");
        assert_eq!(r.shared.pinned.lock().get(&at_b).copied().unwrap_or(0), 0, "{at_b}");
        let failing = (r.shared.sent.lock().iter())
            .any(|(event, _)| matches!(event, NetworkEvent::PinnedPeerFailing { .. }));
        assert!(!failing, "{at_b}: reported failing");
        stopped(&r).await;
    }
}

/// R-h, DEC-2741 (a): a replacement whose first pong is bad is closed, with no back-off, and the
/// slow connection stays with no swap spent: legacy's `repair_round` swaps only for a replacement
/// whose ping passed and marks the cooldown only at that swap (manager.rs:1323). Its close leaves
/// the set full, so, as legacy's, nothing dials until the next wake, here the slow connection
/// named underserving again, which tries again at once, the probed replacement first (neon r2).
#[tokio::test(start_paused = true)]
async fn a_bad_lag_replacement_keeps_the_slow_peer() {
    let (r, d, clock, [a, b], _) = full_pair().await;
    let c = known(&r, 1)[0];
    measure(&r, &a, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    let replacement = admitted(&r, &d, c).await;
    pong(&r, &d, &clock, c, 2).await;
    until(|| replacement.disconnect_requested()).await;
    let judged = tokio::time::Instant::now();
    gone(&r, &replacement).await;
    tokio::time::sleep(FILL_TICK * 5).await;
    assert_eq!(d.opens_of(c), 1, "closing the replacement of a full set dialled again");
    assert!(!b.disconnect_requested(), "swapped out for a bad replacement");
    assert_eq!(swapped_at(&r), None, "a failed swap spent the cooldown");
    assert!(!penalised(&r, c), "the bad replacement was penalised");
    measure(&r, &b, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    until(|| d.opens_of(c) == 2).await;
    assert!(judged.elapsed() < SWAP_COOLDOWN, "the next swap waited for a cooldown");
    stopped(&r).await;
}

/// R-h: a second swap waits for [`SWAP_COOLDOWN`] after the first, however soon another
/// connection underserves, as legacy's `repair_round`.
#[tokio::test(start_paused = true)]
async fn a_second_swap_waits_for_the_cooldown() {
    let (r, d, clock, [a, b], _) = full_pair().await;
    let c = known(&r, 1)[0];
    measure(&r, &a, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    let replacement = admitted(&r, &d, c).await;
    pong(&r, &d, &clock, c, 0).await;
    gone(&r, &b).await;
    let first = tokio::time::Instant::from_std(swapped_at(&r).expect("swapped"));
    let next = known(&r, 1)[0];
    measure(&r, &replacement, 100_000).await;
    tokio::time::sleep_until(first + SWAP_COOLDOWN - Duration::from_secs(1)).await;
    assert_eq!(d.opens_of(next), 0, "swapped again within the cooldown");
    tokio::time::sleep_until(first + SWAP_COOLDOWN).await;
    measure(&r, &replacement, 1_000_000).await;
    measure(&r, &replacement, 100_000).await;
    until(|| d.opens_of(next) == 1).await;
    admitted(&r, &d, next).await;
    pong(&r, &d, &clock, next, 0).await;
    until(|| replacement.disconnect_requested()).await;
    stopped(&r).await;
}

/// DEC-2741 (b) (2), D10, router twin of `waiting_peer_is_not_swapped_out` (manager.rs:2160):
/// a read-blocked connection is neither named underserving nor ranked against the others, so
/// nothing is swapped out however long it stays blocked, and once unblocked it can be.
#[tokio::test(start_paused = true)]
async fn read_blocked_peer_is_not_swapped() {
    let (r, d, clock, [a, b], _) = full_pair().await;
    let c = known(&r, 1)[0];
    let id = report(&r, &b).id();
    r.shared.ledger.block(id, BlockReason::Park, r.core.clock().steady());
    measure(&r, &a, 100_000).await;
    measure(&r, &b, 1_000_000).await;
    assert_eq!(r.shared.underserving(), None, "a read-blocked connection was ranked");
    measure(&r, &a, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    assert_eq!(r.shared.underserving(), None, "named while read-blocked");
    for _ in 0..4 {
        r.shared.lost.notify_one();
        tokio::time::sleep(SWAP_COOLDOWN / 2).await;
    }
    assert_eq!(d.opens_of(c), 0, "a replacement was dialled for a read-blocked connection");
    assert!(!b.disconnect_requested(), "swapped out while read-blocked");
    r.shared.ledger.unblock(id, BlockReason::Park, r.core.clock().steady());
    until(|| d.opens_of(c) == 1).await;
    admitted(&r, &d, c).await;
    pong(&r, &d, &clock, c, 0).await;
    until(|| b.disconnect_requested()).await;
    stopped(&r).await;
}

/// DEC-2741 (b) (2), router twin of `swap_recheck_skips_a_peer_that_started_waiting`
/// (manager.rs:2201): the connection named for a swap is checked again at the replacement's
/// admission and once more when the replacement is judged good, so one that became read-blocked
/// before either is kept, and the replacement is closed, unannounced if not yet admitted.
#[tokio::test(start_paused = true)]
async fn swap_recheck_skips_a_peer_that_started_blocking() {
    for judged in [false, true] {
        let (r, d, clock, [a, b], [at_a, at_b]) = full_pair().await;
        let c = known(&r, 1)[0];
        measure(&r, &a, 1_000_000).await;
        measure(&r, &b, 100_000).await;
        until(|| d.fars.lock().contains_key(&c)).await;
        assert_eq!(r.shared.supervisor.lock().swap, Some(b.id()), "not named");
        let block = || {
            r.shared.ledger.block(report(&r, &b).id(), BlockReason::Park, r.core.clock().steady())
        };
        if judged {
            admitted(&r, &d, c).await;
            block();
            pong(&r, &d, &clock, c, 0).await;
        } else {
            block();
            let far = Far::new(&r, d.fars.lock()[&c].1.clone());
            far.send("version", &version_payload(&r, 1));
            far.send("verack", &[]);
        }
        let replacement = d.fars.lock()[&c].0.clone();
        until(|| replacement.disconnect_requested() || b.disconnect_requested()).await;
        assert!(!b.disconnect_requested(), "swapped out after it started blocking ({judged})");
        assert_eq!(swapped_at(&r), None);
        let announced = sent_at(&r, &NetworkEvent::PeerConnected(c)).is_some();
        assert_eq!(announced, judged, "admitted after the slow one started blocking");
        gone(&r, &replacement).await;
        let mut peers = r.connected_peers();
        peers.sort();
        assert_eq!(peers, [at_a, at_b]);
        stopped(&r).await;
    }
}

/// DEC-2741 (b) (1), DEC-2276 (1), with the flow and supervisor tasks running: a connection
/// read-blocked with a request in flight is not kicked by the request timeout however long the
/// block lasts, nor closed by the supervisor; once unblocked, its silence counts again.
#[tokio::test(start_paused = true)]
async fn read_blocked_peer_is_not_kicked_for_a_request_timeout() {
    let (r, d, _clock, [a, b], [at_a, at_b]) = full_pair().await;
    let far = |at| Far::new(&r, d.fars.lock()[&at].1.clone());
    let (mut fa, mut fb) = (far(at_a), far(at_b));
    let sub = subscription(&r, MessageType::CfHeaders);
    sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
    until(|| fa.count("getcfheaders") + fb.count("getcfheaders") == 1).await;
    let (peer, at) = if fa.count("getcfheaders") == 1 {
        (&a, at_a)
    } else {
        (&b, at_b)
    };
    let id = report(&r, peer).id();
    r.shared.ledger.block(id, BlockReason::Park, r.core.clock().steady());
    tokio::time::sleep(TIMEOUT * 6).await;
    assert!(!peer.disconnect_requested(), "kicked while read-blocked");
    assert!(r.connected_peers().contains(&at));
    assert!(!penalised(&r, at));
    r.shared.ledger.unblock(id, BlockReason::Park, r.core.clock().steady());
    tokio::time::sleep(TIMEOUT + Duration::from_secs(2)).await;
    assert!(peer.disconnect_requested(), "silent after the block and kept");
    stopped(&r).await;
}

/// A new session's supervisor starts with no best lag and no swap cooldown, as legacy builds one
/// per session, and keeps the probed peers, as legacy's discoverer does.
#[tokio::test(start_paused = true)]
async fn a_new_session_resets_the_best_lag_and_cooldown_but_keeps_probed_peers() {
    let (r, _d, _clock) = dialling(&v1());
    let probed = SocketAddr::from(([3, 7, 0, 1], 19899));
    {
        let mut sup = r.shared.supervisor.lock();
        (sup.best_ms, sup.last_swap) = (Some(1), Some(r.core.clock().steady()));
        sup.probed.insert(probed, 5);
    }
    r.start().await;
    {
        let sup = r.shared.supervisor.lock();
        assert_eq!((sup.best_ms, sup.last_swap), (None, None));
        assert_eq!(sup.probed.get(&probed), Some(&5));
    }
    stopped(&r).await;
}

/// M-1, DEC-2276 (1): a connection's first pong that arrives while its reader is read-blocked
/// waits unread without costing it the pong window, however long the block lasts and with
/// another judged connection open, as legacy measures the ping before its reader exists; once
/// unblocked, it is judged on the pong's real lag.
#[tokio::test(start_paused = true)]
async fn a_read_blocked_peer_keeps_its_pong_window() {
    let (r, d, clock, [_a, b], [at_a, at_b]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    let mut far = Far::new(&r, d.fars.lock()[&at_b].1.clone());
    until(|| far.count("ping") > 0).await;
    let id = report(&r, &b).id();
    r.shared.ledger.block(id, BlockReason::Park, r.core.clock().steady());
    let nonce = far.last("ping").expect("our ping");
    far.send("pong", &nonce);
    tokio::time::sleep(HANDSHAKE_TIMEOUT * 3).await;
    assert!(!b.disconnect_requested(), "closed for bad lag while read-blocked");
    r.shared.ledger.unblock(id, BlockReason::Park, r.core.clock().steady());
    until(|| r.shared.conns.lock()[&b.id()].ping_ms.is_some()).await;
    assert!(r.shared.conns.lock()[&b.id()].ping_ms < Some(1000), "the block counted as lag");
    tokio::time::sleep(HANDSHAKE_TIMEOUT).await;
    assert!(!b.disconnect_requested(), "closed for its real lag");
    stopped(&r).await;
}

/// m-1: the last resort counts only judged connections, so a bad connection judged while the
/// other still waits for its first pong is kept, and the silent one is closed at its deadline.
#[tokio::test(start_paused = true)]
async fn a_bad_peer_is_not_closed_for_one_still_unjudged() {
    let (r, d, clock, [a, b], [at_a, _]) = pair().await;
    r.shared.supervisor.lock().best_ms = Some(10);
    pong(&r, &d, &clock, at_a, 2).await;
    tokio::time::sleep(FLOW_TICK * 2).await;
    assert!(!a.disconnect_requested(), "closed for a connection still unjudged");
    until(|| b.disconnect_requested()).await;
    assert!(!a.disconnect_requested(), "the judged one was closed for the silent one");
    stopped(&r).await;
}

/// DEC-2773 Q2 (ii): a first pong read after its connection's reader was read-blocked may have
/// waited in dash-p2p's paused socket, so its lag includes our own pause. However far over the
/// bad-lag line, it is never judged bad, the connection is kept as judged, and the sample neither
/// lowers nor raises the best lag. Legacy, which pings before its reader exists, never sees one.
#[tokio::test(start_paused = true)]
async fn a_pong_read_across_a_reader_block_is_never_judged_bad() {
    for best in [None, Some(5000)] {
        let (r, d, clock, [a, b], [at_a, at_b]) = pair().await;
        pong(&r, &d, &clock, at_a, 0).await;
        until(|| r.shared.conns.lock()[&a.id()].judge_at.is_none()).await;
        if best.is_some() {
            r.shared.supervisor.lock().best_ms = best;
        }
        let kept = r.shared.supervisor.lock().best_ms;
        let mut far = Far::new(&r, d.fars.lock()[&at_b].1.clone());
        until(|| far.count("ping") > 0).await;
        let id = report(&r, &b).id();
        r.shared.ledger.block(id, BlockReason::Park, r.core.clock().steady());
        tokio::time::sleep(FLOW_TICK * 2).await;
        let nonce = far.last("ping").expect("our ping");
        clock.node.fetch_add(2, Ordering::Relaxed);
        far.send("pong", &nonce);
        r.shared.ledger.unblock(id, BlockReason::Park, r.core.clock().steady());
        until(|| r.shared.conns.lock()[&b.id()].ping_ms.is_some()).await;
        assert!(r.shared.conns.lock()[&b.id()].ping_ms >= Some(2000), "not over the line");
        tokio::time::sleep(HANDSHAKE_TIMEOUT).await;
        assert!(!b.disconnect_requested(), "closed for a pong read across a block");
        assert_eq!(r.shared.conns.lock()[&b.id()].judge_at, None, "not kept as judged");
        assert_eq!(r.shared.supervisor.lock().best_ms, kept, "the late sample moved the best");
        stopped(&r).await;
    }
}

/// Neon r2 M-1: a `Budget` read-block that starts and ends before a connection's admission
/// spares none of its first pong: with no block since its admission, a bad one read after the
/// flow task's first pass over the connection closes it while another judged one is open.
#[tokio::test(start_paused = true)]
async fn a_block_before_admission_does_not_spare_a_bad_peer() {
    let mut config = v1();
    config.max_peers = 2;
    let (r, d, clock) = dialling(&config);
    let [at_a, at_b]: [SocketAddr; 2] = known(&r, 2).try_into().expect("two peers");
    r.start().await;
    admitted(&r, &d, at_a).await;
    pong(&r, &d, &clock, at_a, 0).await;
    until(|| d.fars.lock().contains_key(&at_b)).await;
    let b = d.fars.lock()[&at_b].0.clone();
    until(|| r.shared.conns.lock().contains_key(&b.id())).await;
    let id = r.shared.conns.lock()[&b.id()].id;
    let _invs = subscribed(&r, &[MessageType::Inv], SubCap::for_kind(MessageType::Inv));
    let room = InboundMessage::new(inv(1)).retained_bytes().expect("hub-eligible");
    let mut locks = subscribed(&r, &[MessageType::ChainLock], SubCap::from(NonZeroUsize::MIN));
    let filler = Arc::new(InboundMessage::new(inv(100)));
    let mock = PeerRef::mock(SocketAddr::from(([9, 9, 9, 9], 1)), 999);
    let offer = r.shared.hub.offer(mock, MessageType::ChainLock, filler, HUB_BYTES - room, None);
    assert_eq!(offer.ok(), Some(Offer::Delivered));
    Far::new(&r, d.fars.lock()[&at_a].1.clone()).msg(inv(1));
    until(|| r.shared.ledger.is_blocked(id)).await;
    ready(&mut locks).expect("the filler");
    until(|| !r.shared.ledger.is_blocked(id)).await;
    assert!(r.shared.conns.lock()[&b.id()].blocks > 0, "no block before its admission");
    admitted(&r, &d, at_b).await;
    until(|| r.shared.flow.lock().peers.contains_key(&b.id())).await;
    pong(&r, &d, &clock, at_b, 2).await;
    tokio::time::sleep(HANDSHAKE_TIMEOUT).await;
    assert!(b.disconnect_requested(), "a block before its admission spared its bad lag");
    stopped(&r).await;
}

/// Neon r2 m-1: a connection read-blocked when its pong deadline passes, before the flow task
/// moves the deadline, is not timed out while blocked.
#[tokio::test(start_paused = true)]
async fn a_read_blocked_peer_is_not_timed_out_at_its_deadline() {
    let (r, d, clock, [_a, b], [at_a, _]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    let (id, now) = (report(&r, &b).id(), r.core.clock().steady());
    r.shared.ledger.block(id, BlockReason::Park, now);
    r.shared.conns.lock().get_mut(&b.id()).expect("admitted").judge_at = Some(now);
    r.shared.judge(&r.core);
    assert!(!b.disconnect_requested(), "timed out while read-blocked");
    stopped(&r).await;
}

/// A full pair whose second connection underserves, and the replacement admitted to swap it out,
/// whose first pong, `secs` late by its socket-read time, is read after a reader block that
/// covered two flow passes, so it is spared (DEC-2773 Q2 (ii)); and that replacement's address.
async fn spared_replacement(secs: i64) -> (SpvRouter, PeerHandle, PeerHandle, SocketAddr) {
    let (r, d, clock, [a, b], _) = full_pair().await;
    let c = known(&r, 1)[0];
    measure(&r, &a, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    let replacement = admitted(&r, &d, c).await;
    let mut far = Far::new(&r, d.fars.lock()[&c].1.clone());
    until(|| far.count("ping") > 0).await;
    let id = report(&r, &replacement).id();
    r.shared.ledger.block(id, BlockReason::Park, r.core.clock().steady());
    tokio::time::sleep(FLOW_TICK * 2).await;
    assert!(r.shared.conns.lock()[&replacement.id()].ping_blocked, "not spared");
    let nonce = far.last("ping").expect("our ping");
    clock.node.fetch_add(secs, Ordering::Relaxed);
    far.send("pong", &nonce);
    r.shared.ledger.unblock(id, BlockReason::Park, r.core.clock().steady());
    until(|| replacement.disconnect_requested() || b.disconnect_requested()).await;
    (r, b, replacement, c)
}

/// DEC-2779 (1), Opus r3 M-1: a spared replacement is never judged bad, but its socket-time sample
/// still decides the swap, as legacy swaps only for a replacement whose ping passed: over the
/// bad-lag line the swap is refused, the replacement closed with no back-off, the slow connection
/// kept and no cooldown spent.
#[tokio::test(start_paused = true)]
async fn a_spared_replacement_over_the_line_refuses_the_swap() {
    let (r, b, replacement, c) = spared_replacement(2).await;
    assert!(!b.disconnect_requested(), "swapped out for a spared replacement over the line");
    assert!(replacement.disconnect_requested(), "the replacement was kept");
    assert_eq!(swapped_at(&r), None, "a refused swap spent the cooldown");
    assert!(!penalised(&r, c), "the refused replacement was penalised");
    stopped(&r).await;
}

/// DEC-2779 (1): the twin, a spared replacement whose sample is under the bad-lag line, completes
/// the swap.
#[tokio::test(start_paused = true)]
async fn a_spared_replacement_under_the_line_completes_the_swap() {
    let (r, b, replacement, c) = spared_replacement(0).await;
    assert!(b.disconnect_requested(), "the slow connection was kept");
    assert!(!replacement.disconnect_requested(), "a spared replacement under the line was closed");
    assert!(swapped_at(&r).is_some(), "the swap spent no cooldown");
    assert!(!penalised(&r, c), "the replacement was penalised");
    stopped(&r).await;
}

/// DEC-2779 (2), Opus r3 M-2: a connection that never answers its first ping, under short reader
/// blocks between every flow pass that keep moving its pong deadline, is timed out for its routed
/// requests before it is judged. Legacy never admits a peer whose handshake ping failed, so it is
/// closed with no kick back-off, no dial back-off and no discouragement.
#[tokio::test(start_paused = true)]
async fn a_silent_peer_timed_out_before_its_pong_is_judged_is_not_penalised() {
    let (r, d, clock, [_a, b], [at_a, at_b]) = pair().await;
    pong(&r, &d, &clock, at_a, 0).await;
    let mut far = Far::new(&r, d.fars.lock()[&at_b].1.clone());
    let sub = subscription(&r, MessageType::CfHeaders);
    for h in 1..=32 {
        let _ = sub.request(h, get_cfheaders(h), Priority::CfHeaders);
    }
    until(|| far.count("getcfheaders") > 0).await;
    tokio::time::sleep(FLOW_TICK / 2).await;
    let start = tokio::time::Instant::now();
    for _ in 0..120 {
        if let Some(c) = r.shared.conns.lock().get_mut(&b.id()) {
            c.blocks += 1;
        }
        tokio::time::sleep(FLOW_TICK).await;
        if b.disconnect_requested() {
            break;
        }
    }
    assert!(b.disconnect_requested(), "never closed");
    assert!(start.elapsed() > HANDSHAKE_TIMEOUT * 2, "closed at its pong deadline, not timed out");
    assert!(!penalised(&r, at_b), "a peer timed out before its pong was judged was penalised");
    drop(sub);
    stopped(&r).await;
}

/// DEC-2779 (3), Opus r3 n-1: connections due in one judge pass are judged in the order their first
/// pongs were read, each against the best lag as it stood then, as legacy's completion order: an
/// earlier 1100 ms pong is judged against itself and kept, though a later 300 ms one read in the
/// same flow pass lowers the line to 1 s, with a third judged connection open.
#[tokio::test(start_paused = true)]
async fn pongs_read_in_one_pass_are_judged_in_read_order() {
    let mut config = v1();
    config.max_peers = 3;
    let (r, d, clock) = dialling(&config);
    let [at_a, at_b, at_c]: [SocketAddr; 3] = known(&r, 3).try_into().expect("three peers");
    r.start().await;
    let a = admitted(&r, &d, at_a).await;
    let b = admitted(&r, &d, at_b).await;
    let c = admitted(&r, &d, at_c).await;
    pong(&r, &d, &clock, at_a, 9).await;
    until(|| r.shared.conns.lock()[&a.id()].judge_at.is_none()).await;
    for (peer, ms, read) in [(&b, 1100, 1), (&c, 300, 2)] {
        let mut conns = r.shared.conns.lock();
        let conn = conns.get_mut(&peer.id()).expect("admitted");
        (conn.ping_ms, conn.pong_us) = (Some(ms), read);
    }
    r.shared.judge(&r.core);
    assert!(!b.disconnect_requested(), "a later, faster pong made an earlier one bad");
    assert!(!c.disconnect_requested(), "the faster pong was closed");
    assert_eq!(r.shared.supervisor.lock().best_ms, Some(300));
    stopped(&r).await;
}
