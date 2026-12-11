//! The peer supervisor (SB16 S6d, C6): legacy's bad-lag rule, last resort, probed peers and
//! underserving swap (manager.rs `Supervisor`). Its closes leave no back-off entry (R-f, R-h).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::Instant;

use dash_p2p::{NetCore, Why};

use super::Shared;
use crate::network::discovery::MAX_PROBED;
use crate::network::manager::{
    BAD_LAG_FLOOR_MS, BAD_LAG_MULTIPLIER, SLOW_RATE_FRACTION, SWAP_COOLDOWN,
};

#[derive(Default)]
pub(super) struct Supervisor {
    /// First-pong lags by read time, each lower than every one read before it: the bad-lag line.
    pub(super) bests: Vec<(i64, u32)>,
    /// The connection a fill round may swap out for an admission past `max_peers`.
    pub(super) swap: Option<dash_p2p::PeerId>,
    /// A swap's slow connection and its admitted replacement, until the replacement is judged.
    pub(super) pending: Option<(dash_p2p::PeerId, dash_p2p::PeerId)>,
    pub(super) woken: bool,
    /// The fill rounds run, which name each connection's round.
    pub(super) round: u64,
    pub(super) last_swap: Option<Instant>,
    /// Addresses closed for bad lag, by their lowest lag, `u32::MAX` for none, as legacy's.
    pub(super) probed: HashMap<SocketAddr, u32>,
}

impl Supervisor {
    /// Up to `want` probed addresses, the lowest lag first, taken out as legacy's `get` does.
    pub(super) fn probed(&mut self, want: usize) -> Vec<SocketAddr> {
        let mut best: Vec<_> = self.probed.drain().collect();
        best.sort_by_key(|(_, lag)| *lag);
        self.probed.extend(best.split_off(want.min(best.len())));
        best.into_iter().map(|(addr, _)| addr).collect()
    }
}

impl Shared {
    /// Judges each admitted connection at its first pong, or as unmeasured once its
    /// deadline passed with none, by legacy's handshake-ping rule (D11, Q4): unmeasured, or at
    /// least [`BAD_LAG_MULTIPLIER`] times the best and [`BAD_LAG_FLOOR_MS`], is bad. A bad one,
    /// the worst first, of equal lags the latest, is closed and probed if one of its fill round or
    /// an earlier one is judged, waits while one is unjudged, and is else kept (last resort).
    /// Each is rated against the best of the pongs read up to it and judged by then (DEC-2779).
    /// A swap's replacement judged good closes the slow connection if it is still admitted and
    /// not read-blocked, or is closed itself if that one started blocking, as legacy's.
    /// A first pong read after a read-block is never bad nor the best, nor swaps over the line.
    /// One read-blocked at its deadline is not timed out until its reader is free.
    pub(super) fn judge(&self, core: &NetCore) {
        let (now, peers) = (core.clock().steady(), core.peers());
        let mut open: HashSet<_> =
            peers.iter().filter(|p| !p.disconnect_requested()).map(|p| p.id()).collect();
        let mut conns = self.conns.lock();
        let mut due: Vec<_> = (conns.iter_mut().filter(|(id, c)| !c.closing && open.contains(id)))
            .filter_map(|(id, c)| {
                let late = |at: &Instant| now >= *at && !self.ledger.is_blocked(c.id);
                let at = c.judge_at.filter(|at| c.ping_ms.is_some() || late(at))?;
                c.judge_at = None;
                let spared = c.ping_blocked && c.ping_ms.is_some();
                Some((*id, c.id.addr(), spared, (c.pong_us, at), c.ping_ms.unwrap_or(u32::MAX)))
            })
            .collect();
        due.sort_by_key(|&(.., read, lag)| std::cmp::Reverse((lag, read)));
        let mut sup = self.supervisor.lock();
        let best = |s: &Supervisor, read| s.bests.iter().filter(|b| b.0 <= read).map(|b| b.1).min();
        for &(.., spared, (read, _), lag) in &due {
            if !spared && best(&sup, read).is_none_or(|best| best > lag) {
                sup.bests.retain(|&(at, ms)| at < read || ms < lag);
                sup.bests.push((read, lag));
            }
        }
        let due: Vec<_> = (due.into_iter())
            .map(|(id, addr, spared, (read, at), lag)| {
                let bad = best(&sup, read).unwrap_or(u32::MAX).saturating_mul(BAD_LAG_MULTIPLIER);
                (id, addr, spared, lag >= bad.max(BAD_LAG_FLOOR_MS), lag, at)
            })
            .collect();
        sup.pending.take_if(|(_, new)| !open.contains(new));
        for (id, addr, spared, over, lag, at) in due {
            let round = conns[&id].round;
            let other = |(o, c): (&dash_p2p::PeerId, &super::Conn)| {
                *o != id
                    && c.admitted.is_some()
                    && !c.closing
                    && c.round <= round
                    && open.contains(o)
            };
            let others: Vec<_> = conns.iter().filter(|o| other(*o)).map(|o| o.1.judge_at).collect();
            let bad = !spared && over && others.contains(&None);
            if !spared && over && !bad && !others.is_empty() {
                conns.entry(id).and_modify(|c| c.judge_at = Some(at));
                continue;
            }
            let mut refused = false;
            if let Some((slow, _)) = sup.pending.take_if(|(_, new)| *new == id).filter(|_| !bad) {
                let live =
                    |c: &&super::Conn| c.admitted.is_some() && !c.closing && open.contains(&slow);
                match conns.get(&slow).filter(live) {
                    Some(c) if !over && !self.ledger.is_blocked(c.id) => {
                        open.remove(&slow);
                        sup.last_swap = Some(now);
                        core.disconnect(slow, Why::Processor("swapped out"));
                    }
                    Some(_) => refused = true,
                    None => {}
                }
            }
            if !bad && !refused || !open.remove(&id) {
                continue;
            }
            let why = if bad {
                "bad lag"
            } else {
                "swap refused"
            };
            tracing::info!(target: "dash_spv::network", "{addr}: lag {lag} ms, closed: {why}");
            core.disconnect(id, Why::Processor(why));
            let best = sup.probed.entry(addr).or_insert(lag);
            *best = (*best).min(lag);
            if sup.probed.len() > MAX_PROBED {
                let worst = sup.probed.iter().max_by_key(|(_, lag)| **lag).map(|(addr, _)| *addr);
                worst.map(|addr| sup.probed.remove(&addr));
            }
        }
        (sup.pending.is_none() && std::mem::take(&mut sup.woken)).then(|| self.lost.notify_one());
    }

    /// Legacy's `underserving_peer`: the admitted connection serving below
    /// [`SLOW_RATE_FRACTION`] of the best rate, among two or more measured. A read-blocked one
    /// is neither ranked nor named, however long it waits (D10).
    pub(super) fn underserving(&self) -> Option<dash_p2p::PeerId> {
        let conns = self.conns.lock();
        let measured: Vec<_> = (conns.iter())
            .filter(|(_, c)| c.admitted.is_some() && !c.closing && c.serving > 0)
            .filter(|(_, c)| !self.ledger.is_blocked(c.id))
            .map(|(id, c)| (*id, c.serving))
            .collect();
        let best = measured.iter().map(|(_, rate)| *rate).max()?;
        let (id, worst) = measured.iter().copied().min_by_key(|(_, rate)| *rate)?;
        (measured.len() > 1 && (worst as f64) < best as f64 * SLOW_RATE_FRACTION).then_some(id)
    }

    /// An underserving connection a full set may swap out, once [`SWAP_COOLDOWN`] passed since
    /// the last swap, as legacy's `repair_round`. A call while a swap is pending is a wake that
    /// `judge` delivers when the swap ends, as legacy keeps a wake that comes during its round.
    pub(super) fn swap_due(&self, now: Instant) -> Option<dash_p2p::PeerId> {
        let slow = self.underserving();
        let mut sup = self.supervisor.lock();
        sup.woken |= sup.pending.is_some();
        let cooled = sup.last_swap.is_none_or(|at| now >= at + SWAP_COOLDOWN);
        (sup.pending.is_none() && cooled).then_some(slow?)
    }
}
