//! The timer pass (PLAN-r3 §2.5.6): subscriber stalls, ledger deadlines and the generic
//! per-connection rule, which the legacy timeout monitor runs once a second.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use dash_p2p::{NetCore, Why};

use super::drain::TIMER_TICK;
use super::send::Out;
use super::Shared;
use crate::network::ledger::Horizon;
use crate::network::manager::request_timeout;
use crate::network::peer::WRITE_TIMEOUT;
use crate::network::{NetworkEvent, PeerId};

/// The connections' progress, judged at most once per [`TIMER_TICK`].
#[derive(Default)]
pub(super) struct Liveness {
    /// Per connection: bytes received, replies settled, and when it last made progress or was
    /// idle.
    progress: HashMap<PeerId, (u64, u64, Instant)>,
    /// Per connection with sends queued: its bytes sent when they last grew, and when.
    sending: HashMap<PeerId, (u64, Instant)>,
    due: Option<Instant>,
}

impl Liveness {
    /// Reports each subscriber stall once, then kicks every connection the generic rule or
    /// `expire` names: a culprit of a first or second send, or one that left an orphan
    /// unanswered. A kick disconnects with the ten-minute back-off and never discourages, as
    /// the legacy monitor's kick (DEC-2645 (2), (3)). A connection already leaving is neither
    /// judged nor kicked, as legacy's monitor never sees a removed peer; `expire` still frees
    /// its expired slots for the route that follows. Every pass first disconnects, with no
    /// back-off, each connection whose sends were queued with no progress for at least
    /// [`WRITE_TIMEOUT`] since a pass first saw them, culprit or not, as legacy's per-write
    /// close gives none (DEC-2750). A culprit paused on our own sends is disconnected with no
    /// back-off too (DEC-2745 (2)). A stall begun between passes is seen up to a tick late, so
    /// a true write stall can still be kicked for up to one tick past 5 s, at legacy's own
    /// once-a-second resolution (DEC-2748 (D)).
    /// An undecided culprit its round may not keep is closed with no back-off (`Shared::kicks`).
    pub(super) fn check(&mut self, core: &NetCore, shared: &Shared) {
        let now = core.clock().steady();
        if self.due.is_some_and(|due| now < due) {
            return;
        }
        self.due = Some(now + TIMER_TICK);
        for stalled in shared.hub.stalled(tokio::time::Instant::now()) {
            tracing::warn!(target: "dash_spv::network", "subscriber of {:?} stalled", stalled.kinds);
            shared.send(NetworkEvent::SubscriberStalled {
                kinds: stalled.kinds,
            });
        }
        let mut outs = shared.outs(core);
        outs.retain(|out| !out.peer.disconnect_requested());
        self.progress.retain(|id, _| outs.iter().any(|out| out.id == *id));
        self.track_sends(&outs, now);
        outs.retain(|out| {
            let stalled = self.write_stalled(out, now);
            if stalled {
                tracing::warn!(target: "dash_spv::network", "send stalled: disconnecting {}", out.id.addr());
                core.disconnect(out.peer.id(), Why::Processor("send stalled"));
            }
            !stalled
        });
        let mut culprits: HashSet<_> =
            outs.iter().filter(|out| self.stalled(shared, out, now)).map(|out| out.id).collect();
        let expired = shared.ledger.expire();
        culprits.extend(expired.culprits.into_iter().chain(expired.unanswered));
        let mut kicked = HashSet::new();
        let due = |o: &&Out| culprits.contains(&o.id) && !o.peer.disconnect_requested();
        for out in outs.iter().filter(due) {
            tracing::warn!(target: "dash_spv::network", "request timeout: kicking {}", out.id.addr());
            shared.conns.lock().entry(out.peer.id()).and_modify(|conn| conn.timed_out = true);
            if self.send_stalled(out, now) || !shared.kicks(out, &outs, &kicked, now) {
                core.disconnect(out.peer.id(), Why::Processor("request timeout"));
            } else {
                shared.kick(core, &out.peer, out.id.addr(), "request timeout");
                kicked.insert(out.peer.id());
            }
        }
    }

    /// How long the drain may park before the timer pass is due: at most a tick, and a whole
    /// tick when the pass did not run, so a skipped pass never spins the drain.
    pub(super) fn next_sleep(&self, now: Instant) -> Duration {
        match self.due.map(|due| due.saturating_duration_since(now)) {
            Some(left) if !left.is_zero() => left.min(TIMER_TICK),
            _ => TIMER_TICK,
        }
    }

    /// Starts a connection's send onset when a pass first sees its queue not empty, and again
    /// whenever its bytes sent grew; an empty queue or a gone connection has none.
    fn track_sends(&mut self, outs: &[Out], now: Instant) {
        self.sending.retain(|id, _| outs.iter().any(|out| out.id == *id));
        for out in outs {
            if out.peer.send_queue_empty() {
                self.sending.remove(&out.id);
                continue;
            }
            let bytes = out.peer.send_bytes();
            let onset = self.sending.entry(out.id).or_insert((bytes, now));
            if onset.0 != bytes {
                *onset = (bytes, now);
            }
        }
    }

    /// Legacy's write-stall close: queued sends with no progress for [`WRITE_TIMEOUT`] on the
    /// steady clock.
    fn write_stalled(&self, out: &Out, now: Instant) -> bool {
        let stalled = |(_, at): &(u64, Instant)| now.duration_since(*at) >= WRITE_TIMEOUT;
        self.sending.get(&out.id).is_some_and(stalled)
    }

    /// A culprit closed with no back-off: paused on our sends, or write-stalled.
    fn send_stalled(&self, out: &Out, now: Instant) -> bool {
        out.peer.pause_send() || self.write_stalled(out, now)
    }

    /// The legacy monitor's rule: a connection with work in flight that has received no bytes
    /// and settled no reply for its request timeout is stalled. A read-blocked connection is
    /// skipped and its mark reset, as its silence is ours, and one whose ledger deadlines lie
    /// ahead waits for them (D20).
    fn stalled(&mut self, shared: &Shared, out: &Out, now: Instant) -> bool {
        let horizon = shared.ledger.deadline_horizon(out.id);
        let (bytes, settled) = (out.peer.recv_bytes(), out.book.settled());
        let in_flight = out.book.in_flight_bytes();
        let mark = self.progress.entry(out.id).or_insert((bytes, settled, now));
        if bytes > mark.0 || settled > mark.1 || in_flight == 0 || horizon == Horizon::Blocked {
            mark.2 = now;
        }
        (mark.0, mark.1) = (bytes, settled);
        let pending = matches!(horizon, Horizon::At(deadline) if now <= deadline);
        in_flight > 0 && !pending && now.duration_since(mark.2) > request_timeout(out.lag_ms)
    }
}
