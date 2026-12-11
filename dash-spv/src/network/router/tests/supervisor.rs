//! The router's peer supervisor (SB16 S6d, C6, D10, D11): the bad-lag rule and its last resort,
//! the underserving swap and its cooldown, and DEC-2741 (b)'s two exemptions, with the dial and
//! flow tasks running.

use dash_p2p::OpenError;

use super::dial::{admitted, dialling, gone, known, v1, Cue, Double};
use super::flow::measured;
use super::send::{get_cfheaders, subscription};
use super::*;
use crate::network::manager::{request_timeout, FILL_TICK, FLOW_TICK, SWAP_COOLDOWN};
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
        (sup.bests, sup.last_swap) = (vec![(0, 1)], Some(r.core.clock().steady()));
        sup.probed.insert(probed, 5);
    }
    r.start().await;
    {
        let sup = r.shared.supervisor.lock();
        assert_eq!((sup.bests.len(), sup.last_swap), (0, None));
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

/// m-1, Opus r3 n-2: the last resort counts only judged connections, so a bad connection judged
/// while another of its round still waits for its first pong waits too; at the silent one's
/// deadline the worse of the two, the silent one, is closed and the judged one kept.
#[tokio::test(start_paused = true)]
async fn a_bad_peer_is_not_closed_for_one_still_unjudged() {
    let (r, d, clock, [a, b], [at_a, _]) = pair().await;
    r.shared.supervisor.lock().bests = vec![(i64::MIN, 10)];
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
            r.shared.supervisor.lock().bests = best.into_iter().map(|ms| (i64::MIN, ms)).collect();
        }
        let kept = r.shared.supervisor.lock().bests.clone();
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
        assert_eq!(r.shared.supervisor.lock().bests, kept, "the late sample moved the best");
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
/// closed with no kick back-off, no dial back-off and no discouragement. The judged connection
/// times out too, so the pass may kick it first; it still counts as open for the silent one, whose
/// round accepted it (BL-1178 R4-c, DEC-2787).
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
    assert_eq!(r.shared.supervisor.lock().bests, [(1, 1100), (2, 300)]);
    stopped(&r).await;
}

/// Opus r4 n-3: a first pong is rated against the best of the pongs read up to it, whichever
/// judge pass takes it, as legacy's completion order: an 1100 ms pong read before a 300 ms one but
/// judged a pass after it is judged against itself and kept, with a third judged connection open.
#[tokio::test(start_paused = true)]
async fn a_pong_read_first_but_judged_a_pass_later_is_rated_by_its_read_time() {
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
    for (peer, ms, read) in [(&c, 300, 2), (&b, 1100, 1)] {
        let mut conns = r.shared.conns.lock();
        let conn = conns.get_mut(&peer.id()).expect("admitted");
        (conn.ping_ms, conn.pong_us) = (Some(ms), read);
        drop(conns);
        r.shared.judge(&r.core);
    }
    assert!(!b.disconnect_requested(), "a pong read earlier was rated against one read later");
    assert!(!c.disconnect_requested(), "the faster pong was closed");
    stopped(&r).await;
}

/// Opus r4 n-2: a connection's first pong stores the node time its socket read it, which the
/// judge rates it by (DEC-2779 (3)).
#[tokio::test(start_paused = true)]
async fn a_first_pong_stores_its_read_time() {
    let (r, d, clock, [a, b], [at_a, at_b]) = pair().await;
    let mut read = Vec::new();
    for (peer, at, secs) in [(&a, at_a, 3), (&b, at_b, 1)] {
        pong(&r, &d, &clock, at, secs).await;
        let stored = r.shared.conns.lock()[&peer.id()].pong_us;
        let now = r.core.clock().node_now_micros();
        assert_eq!(stored, now, "the first pong's read time was not stored");
        read.push(stored);
    }
    assert!(read[0] < read[1], "the read times are out of order");
    stopped(&r).await;
}

/// Opus r4 m-1: a connection that never answers its first ping, timed out for its routed requests
/// before it is judged while no other connection is open, is legacy's last resort, which legacy
/// admits and its monitor then kicks, so it is kicked with the ten-minute back-off.
#[tokio::test(start_paused = true)]
async fn a_silent_last_resort_timed_out_is_kicked_with_the_back_off() {
    let mut config = v1();
    config.max_peers = 1;
    let (r, d, _clock) = dialling(&config);
    let at = known(&r, 1)[0];
    r.start().await;
    let only = admitted(&r, &d, at).await;
    let mut far = Far::new(&r, d.fars.lock()[&at].1.clone());
    let sub = subscription(&r, MessageType::CfHeaders);
    for h in 1..=32 {
        let _ = sub.request(h, get_cfheaders(h), Priority::CfHeaders);
    }
    until(|| far.count("getcfheaders") > 0).await;
    tokio::time::sleep(FLOW_TICK / 2).await;
    for _ in 0..120 {
        if let Some(c) = r.shared.conns.lock().get_mut(&only.id()) {
            c.blocks += 1;
        }
        tokio::time::sleep(FLOW_TICK).await;
        if only.disconnect_requested() {
            break;
        }
    }
    assert!(only.disconnect_requested(), "never closed");
    assert!(r.shared.conns.lock()[&only.id()].timed_out, "closed at its pong deadline");
    assert!(r.shared.backoff.lock().contains_key(&at), "the last resort lost its kick back-off");
    drop(sub);
    stopped(&r).await;
}

/// Calls its function with each warning this thread logs while the guard is kept.
struct OnWarn(Box<dyn Fn(&str) + Send + Sync>);

impl OnWarn {
    fn capture(on: impl Fn(&str) + Send + Sync + 'static) -> tracing::subscriber::DefaultGuard {
        let guard = tracing::subscriber::set_default(Self(Box::new(on)));
        tracing::callsite::rebuild_interest_cache();
        guard
    }
}

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for OnWarn {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        *meta.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        (self.0)(&message.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Opus r4 n-1: a culprit another task asks to disconnect while the timer pass kicks the culprit
/// before it, as the flow task's bad-lag close can on another worker, is not kicked: its close was
/// not the timeout's, so it takes no back-off, while the culprit kicked first takes one.
#[tokio::test(start_paused = true)]
async fn a_culprit_closed_during_the_timer_pass_is_not_kicked() {
    let (r, d, _clock, [a, b], [at_a, at_b]) = full_pair().await;
    let far = |at| Far::new(&r, d.fars.lock()[&at].1.clone());
    let (mut fa, mut fb) = (far(at_a), far(at_b));
    let sub = subscription(&r, MessageType::CfHeaders);
    for h in 1..=32 {
        let _ = sub.request(h, get_cfheaders(h), Priority::CfHeaders);
    }
    until(|| fa.count("getcfheaders") > 0 && fb.count("getcfheaders") > 0).await;
    let (core, peers) = (r.core.clone(), [(a.clone(), at_a), (b.clone(), at_b)]);
    let closed = Arc::new(Mutex::new(None));
    let first = closed.clone();
    let _warns = OnWarn::capture(move |line| {
        let Some(kicked) = line.strip_prefix("request timeout: kicking ") else {
            return;
        };
        let mut closed = first.lock();
        if closed.is_none() {
            let (other, at) = peers.iter().find(|(_, at)| at.to_string() != kicked).expect("two");
            core.disconnect(other.id(), Why::Processor("bad lag"));
            *closed = Some((kicked.to_string(), *at));
        }
    });
    until(|| a.disconnect_requested() && b.disconnect_requested()).await;
    let (kicked, other) = closed.lock().clone().expect("a culprit was kicked");
    let kicked: SocketAddr = kicked.parse().expect("an address");
    assert!(r.shared.backoff.lock().contains_key(&kicked), "the first culprit was not kicked");
    assert!(!r.shared.backoff.lock().contains_key(&other), "a culprit already closed was kicked");
    drop(sub);
    stopped(&r).await;
}

/// Opus r3 n-3: a wake that comes while a swap is pending, here a different connection newly
/// named underserving, is kept and delivered when the pending swap ends, as legacy's supervisor
/// keeps a wake that comes during its round: once the replacement is closed for bad lag, a new
/// replacement is dialled with no further wake.
#[tokio::test(start_paused = true)]
async fn a_wake_during_a_pending_swap_is_kept_for_when_it_fails() {
    let (r, d, clock, [a, b], _) = full_pair().await;
    let c = known(&r, 1)[0];
    measure(&r, &a, 1_000_000).await;
    measure(&r, &b, 100_000).await;
    let replacement = admitted(&r, &d, c).await;
    let next = known(&r, 1)[0];
    measure(&r, &a, 100_000).await;
    measure(&r, &b, 1_000_000).await;
    assert_eq!(r.shared.underserving(), Some(a.id()), "not named");
    let opened = d.opened().len();
    tokio::time::sleep(FILL_TICK * 2).await;
    assert_eq!(d.opened().len(), opened, "dialled while the swap was pending");
    pong(&r, &d, &clock, c, 2).await;
    until(|| replacement.disconnect_requested()).await;
    tokio::time::sleep(FILL_TICK).await;
    let dialled = d.opened().len() > opened;
    assert!(dialled, "the wake during the pending swap was lost ({next} not dialled)");
    stopped(&r).await;
}

/// Two connections of one fill round, the second admitted a second after the first, whose first
/// pings the test answers as it chooses, and their addresses.
async fn one_round() -> (SpvRouter, Arc<Double>, Arc<Shifted>, [PeerHandle; 2], [SocketAddr; 2]) {
    let mut config = v1();
    config.max_peers = 2;
    let (r, d, clock) = dialling(&config);
    let [at_b, at_c]: [SocketAddr; 2] = known(&r, 2).try_into().expect("two peers");
    r.start().await;
    let b = admitted(&r, &d, at_b).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let c = admitted(&r, &d, at_c).await;
    let round = |conns: &HashMap<_, Conn>| (conns[&b.id()].round, conns[&c.id()].round);
    let (first, second) = round(&r.shared.conns.lock());
    assert_eq!(first, second, "dialled in two rounds");
    (r, d, clock, [b, c], [at_b, at_c])
}

/// Opus r3 n-2: legacy decides the last resort after its whole round, so a bad connection judged
/// while another of its round is unjudged waits for that one: when it passes, the bad one is
/// closed with no back-off, as legacy's stash.
#[tokio::test(start_paused = true)]
async fn a_bad_peer_judged_before_its_round_is_complete_is_closed_when_another_passes() {
    let (r, d, clock, [b, c], [at_b, at_c]) = one_round().await;
    let due = r.shared.conns.lock()[&b.id()].judge_at.expect("admitted");
    tokio::time::sleep_until(tokio::time::Instant::from_std(due) + FLOW_TICK * 2).await;
    assert!(!b.disconnect_requested(), "closed while its round's other was unjudged");
    pong(&r, &d, &clock, at_c, 0).await;
    let closed = within(|| b.disconnect_requested()).await;
    assert!(closed, "kept a bad peer its own round replaced");
    assert!(!c.disconnect_requested(), "the passing one was closed");
    gone(&r, &b).await;
    assert!(!penalised(&r, at_b), "the bad-lag close penalised it");
    stopped(&r).await;
}

/// Opus r3 n-2 (2b): of two connections of one round that never answer their first pings, the
/// earlier one is kept and the later closed, as legacy keeps the earliest of equal lags.
#[tokio::test(start_paused = true)]
async fn of_two_unanswered_the_earlier_is_kept() {
    let (r, _d, _clock, [b, c], _) = one_round().await;
    until(|| b.disconnect_requested() || c.disconnect_requested()).await;
    tokio::time::sleep(HANDSHAKE_TIMEOUT).await;
    assert!(!b.disconnect_requested(), "the earlier unanswered one was closed");
    assert!(c.disconnect_requested(), "the later unanswered one was kept");
    stopped(&r).await;
}

/// Opus r3 n-2 (2c): a connection from a later fill round never decides an earlier round's last
/// resort, as legacy's rounds run one after another: a bad connection, its round's only one, is
/// kept though a later round's connection was judged good before it.
#[tokio::test(start_paused = true)]
async fn a_later_round_does_not_decide_an_earlier_last_resort() {
    let mut config = v1();
    config.max_peers = 2;
    let (r, d, clock) = dialling(&config);
    let at_b = known(&r, 1)[0];
    r.start().await;
    let b = admitted(&r, &d, at_b).await;
    let at_c = known(&r, 1)[0];
    let c = admitted(&r, &d, at_c).await;
    let round = |conns: &HashMap<_, Conn>| (conns[&b.id()].round, conns[&c.id()].round);
    let (first, second) = round(&r.shared.conns.lock());
    assert!(first < second, "dialled in one round");
    pong(&r, &d, &clock, at_c, 0).await;
    until(|| r.shared.conns.lock()[&c.id()].judge_at.is_none()).await;
    assert!(r.shared.conns.lock()[&b.id()].judge_at.is_some(), "judged too soon");
    pong(&r, &d, &clock, at_b, 2).await;
    tokio::time::sleep(HANDSHAKE_TIMEOUT).await;
    assert!(!b.disconnect_requested(), "a later round's connection closed an earlier last resort");
    stopped(&r).await;
}

/// Opus r1 M-1 (DEC-2794, DEC-2795): a first pong read after its connection's deadline passed is
/// legacy's lag 0 and is not stored, so an unanswered connection waiting on its round stays
/// unanswered when a late pong comes, its lag not raised past the request-timeout floor, and is
/// closed with no back-off once its round's other passes.
#[tokio::test(start_paused = true)]
async fn a_first_pong_after_the_deadline_leaves_a_waiting_peer_unanswered() {
    let (r, d, clock, [b, c], [at_b, at_c]) = one_round().await;
    let due = r.shared.conns.lock()[&b.id()].judge_at.expect("admitted");
    tokio::time::sleep_until(tokio::time::Instant::from_std(due) + FLOW_TICK * 2).await;
    assert!(r.shared.conns.lock()[&b.id()].judge_at.is_some(), "not waiting");
    let mut far = Far::new(&r, d.fars.lock()[&at_b].1.clone());
    until(|| far.count("ping") > 0).await;
    let nonce = far.last("ping").expect("our ping");
    clock.node.fetch_add(6, Ordering::Relaxed);
    far.send("pong", &nonce);
    until(|| b.last_ping_us() > 0).await;
    let lag = r.shared.conns.lock()[&b.id()].lag_ms;
    assert_eq!(request_timeout(lag), request_timeout(0), "a late pong raised the request timeout");
    tokio::time::sleep(FLOW_TICK).await;
    assert!(!b.disconnect_requested(), "closed before its round's other was judged");
    pong(&r, &d, &clock, at_c, 0).await;
    let closed = within(|| b.disconnect_requested()).await;
    assert!(closed, "a first pong after the deadline turned an unanswered one good");
    assert!(!c.disconnect_requested(), "the passing one was closed");
    gone(&r, &b).await;
    assert!(!penalised(&r, at_b), "the bad-lag close penalised it");
    stopped(&r).await;
}

/// Opus r1 m-1 (DEC-2794): a connection waiting on its round with a bad first pong, and an
/// unjudged one of that round, time out in one timer pass, the waiting one first. Legacy keeps the
/// waiting one as its round's last resort and kicks it, and never admits the unanswered one, so
/// exactly one is kicked.
#[tokio::test(start_paused = true)]
async fn a_waiting_ponged_peer_kicked_first_still_counts_for_its_unjudged_round_mate() {
    let (r, d, clock, [a, b], [at_a, at_b]) = pair().await;
    let at = |p: &PeerHandle| r.core.peers().iter().position(|q| q.id() == p.id());
    let ((w, at_w), (u, at_u)) = if at(&a) < at(&b) {
        ((a, at_a), (b, at_b))
    } else {
        ((b, at_b), (a, at_a))
    };
    r.shared.supervisor.lock().bests = vec![(i64::MIN, 10)];
    pong(&r, &d, &clock, at_w, 1).await;
    tokio::time::sleep(FLOW_TICK * 2).await;
    assert!(r.shared.conns.lock()[&w.id()].judge_at.is_some(), "not waiting");
    let far = |at| Far::new(&r, d.fars.lock()[&at].1.clone());
    let (mut fw, mut fu) = (far(at_w), far(at_u));
    let sub = subscription(&r, MessageType::CfHeaders);
    for h in 1..=32 {
        let _ = sub.request(h, get_cfheaders(h), Priority::CfHeaders);
    }
    until(|| fw.count("getcfheaders") > 0 && fu.count("getcfheaders") > 0).await;
    for _ in 0..160 {
        if let Some(c) = r.shared.conns.lock().get_mut(&u.id()) {
            c.blocks += 1;
        }
        tokio::time::sleep(FLOW_TICK).await;
        if w.disconnect_requested() && u.disconnect_requested() {
            break;
        }
    }
    assert!(w.disconnect_requested() && u.disconnect_requested(), "not both timed out");
    let kicked = |at| r.shared.backoff.lock().contains_key(&at);
    assert!(kicked(at_w), "the waiting one, legacy's last resort, was not kicked");
    assert!(!kicked(at_u), "both were kicked");
    drop(sub);
    stopped(&r).await;
}
