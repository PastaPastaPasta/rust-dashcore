//! The drain: SPV's message handler over dash-p2p's receive queues (PLAN-r3 §2.5.1, §2.5.2).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dash_p2p::addr::on_addr;
use dash_p2p::gates::{self, Gate};
use dash_p2p::handshake::{on_sendaddrv2, on_verack, on_version, PeerNet};
use dash_p2p::ping::{maybe_send_ping, on_ping, on_pong};
use dash_p2p::{NetCore, PeerHandle, RawMsg, ServiceFlags, Step};

use super::{RouterHost, Shared};
use crate::network::ledger::Horizon;
use crate::network::registry::{Registry, SpvRoute};
use crate::network::PeerId;

/// Messages one pass takes, one per connection per round, before the drain yields.
pub(super) const DRAIN_BUDGET: usize = 64;
/// The timer wake: pings fall due and time out on it.
pub(super) const TIMER_TICK: Duration = Duration::from_secs(1);

/// Messages the drain counted and dropped: the registry's ignored and unknown commands, and the
/// ledger and subscriber kinds, which the inbound path takes from SB16 S5c.
#[derive(Default)]
pub(super) struct Counts {
    pub ignored: AtomicU64,
    pub unknown: AtomicU64,
    pub deferred: AtomicU64,
}

/// A live connection and the per-peer state dash-p2p's handlers keep for SPV.
struct Link {
    peer: PeerHandle,
    id: PeerId,
    our_services: ServiceFlags,
    net: PeerNet,
}

pub(super) struct Drain {
    core: Arc<NetCore>,
    shared: Arc<Shared>,
    registry: Registry,
    links: BTreeMap<dash_p2p::PeerId, Link>,
    /// Connections to take a message from, in round-robin order.
    runnable: VecDeque<dash_p2p::PeerId>,
}

impl Drain {
    pub(super) fn new(core: Arc<NetCore>, shared: Arc<Shared>) -> Self {
        let (registry, links, runnable) = Default::default();
        Self {
            core,
            shared,
            registry,
            links,
            runnable,
        }
    }

    /// Runs passes until the router aborts it. It registers for wakes before its final scan, so
    /// a wake that comes between the scan and the park ends the park.
    pub(super) async fn run(mut self) {
        let shared = self.shared.clone();
        loop {
            let woken = shared.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            self.scan();
            while self.pass() == DRAIN_BUDGET {
                tokio::task::yield_now().await;
                self.scan();
            }
            #[cfg(test)]
            tokio::task::yield_now().await;
            tokio::select! {
                () = woken => {}
                () = tokio::time::sleep(TIMER_TICK) => {}
            }
        }
    }

    /// Makes every live connection runnable: a wake does not say which connection it is for.
    fn scan(&mut self) {
        let now_us = self.core.clock().node_now_micros();
        let peers = self.core.peers();
        let conns = self.shared.conns.lock();
        self.links.retain(|key, _| conns.get(key).is_some_and(|c| !c.closing));
        for peer in peers.iter() {
            if let Some(conn) = conns.get(&peer.id()).filter(|c| !c.closing) {
                self.links.entry(peer.id()).or_insert_with(|| Link {
                    peer: peer.clone(),
                    id: conn.id,
                    our_services: conn.our_services,
                    net: PeerNet::new(now_us),
                });
            }
        }
        drop(conns);
        for &key in self.links.keys() {
            if !self.runnable.contains(&key) {
                self.runnable.push_back(key);
            }
        }
    }

    /// Takes one message per runnable connection per round until none is runnable or the budget
    /// is spent, then pings every handshaken connection, read-blocked ones included, as Core's
    /// `SendMessages` follows `ProcessMessages`. Returns how many messages it took.
    fn pass(&mut self) -> usize {
        let mut taken = 0;
        while taken < DRAIN_BUDGET {
            let Some(key) = self.runnable.pop_front() else {
                break;
            };
            let Some(link) = self.links.get_mut(&key) else {
                continue;
            };
            let peer = &link.peer;
            if peer.disconnect_requested()
                || peer.pause_send()
                || self.shared.ledger.deadline_horizon(link.id) == Horizon::Blocked
            {
                continue;
            }
            let Some(polled) = self.core.pop(peer) else {
                continue;
            };
            taken += 1;
            #[cfg(test)]
            self.shared.popped.lock().push(key);
            dispatch(&self.core, &self.shared, &mut self.registry, link, polled.msg);
            if polled.more {
                self.runnable.push_back(key);
            }
        }
        let now_us = self.core.clock().node_now_micros();
        for link in self.links.values_mut() {
            if link.peer.successfully_connected() && !link.peer.disconnect_requested() {
                maybe_send_ping(&self.core, &link.peer, &mut link.net.ping, now_us);
            }
        }
        taken
    }
}

/// Runs one message through Core's gates, never refusing transactions (B1/R5), then the
/// branch the registry names.
fn dispatch(
    core: &NetCore,
    shared: &Shared,
    registry: &mut Registry,
    link: &mut Link,
    msg: RawMsg,
) {
    let (peer, now_us) = (&link.peer, core.clock().node_now_micros());
    if gates::admit(peer, &msg.cmd, now_us.div_euclid(1_000_000), false) != Gate::Admit {
        return;
    }
    let counts = &shared.counts;
    let step = match registry.route(&msg.cmd) {
        SpvRoute::Handshake => match msg.cmd.as_str() {
            "version" => {
                let inputs = shared.inputs(core, link.our_services);
                let id = &shared.identity;
                on_version(core, peer, id, &inputs, &mut link.net, &msg.payload, &mut RouterHost)
            }
            "verack" => {
                let step = on_verack(core, peer, &shared.identity, &link.net, &mut RouterHost);
                if step == Step::Done {
                    shared.admit(peer, link.net.starting_height);
                }
                step
            }
            _ => on_sendaddrv2(core, peer, &mut link.net),
        },
        SpvRoute::Ping => on_ping(core, peer, &msg.payload),
        SpvRoute::Pong => on_pong(peer, &mut link.net.ping, &msg.payload, msg.recv_us),
        SpvRoute::Addr => {
            let v2 = msg.cmd.as_str() == "addrv2";
            let intake = on_addr(core, peer, &mut link.net.addr, &msg.payload, v2, now_us);
            // SPV relays no addresses and keeps no score (DEC-2645 Q10).
            if let Some((score, why)) = intake.misbehaving {
                tracing::debug!(target: "dash_spv::network", "peer={} scored {score}: {why}", peer.id());
            }
            intake.step.unwrap_or(Step::Done)
        }
        SpvRoute::LedgerThen(_) | SpvRoute::Subscribed(_) => count(&counts.deferred),
        SpvRoute::Ignore => count(&counts.ignored),
        SpvRoute::Unknown => count(&counts.unknown),
    };
    if let Step::Throw(throw) = step {
        tracing::debug!(target: "dash_spv::network", "{}", throw.log_line(&msg.cmd, msg.payload.len()));
    }
}

fn count(n: &AtomicU64) -> Step {
    n.fetch_add(1, Ordering::Relaxed);
    Step::Ignored
}
