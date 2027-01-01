//! What a request that waits for the index keeps and costs.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use dash_consensus::BlockId;
use dash_num::Hash256;
use dash_p2p::{CommandString, Permissions};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_primitives::BlockHash;
use parking_lot::Mutex;

use super::INDEX_WAIT;
use crate::fingerprint::{IdentityOptions, local_identity, local_services};
use crate::processing::logic::ProcessorOptions;
use crate::processing::seams::BlockFilterIndex;
use crate::sim::{PeerVersionMsg, SIM_START, Sim, SimChain, SimPeer};
use crate::{Registry, Seams};

/// An index that finds nothing before lookup `hit`, and counts its lookups and the reads of its
/// position, `at` while it is about to take the block.
struct Counting {
    lookups: AtomicU32,
    positions: AtomicU32,
    hit: AtomicU32,
    at: Mutex<Option<BlockHash>>,
}

impl Counting {
    fn counts(&self) -> (u32, u32) {
        (self.lookups.load(Ordering::Relaxed), self.positions.load(Ordering::Relaxed))
    }
}

impl BlockFilterIndex for Counting {
    fn filter(&self, _: BlockId) -> Option<Vec<u8>> {
        None
    }

    fn filter_header(&self, _: BlockId) -> Option<Hash256> {
        None
    }

    fn filters(&self, _: u32, _: BlockId) -> Option<Vec<(BlockHash, Vec<u8>)>> {
        let lookup = self.lookups.fetch_add(1, Ordering::Relaxed) + 1;
        (lookup >= self.hit.load(Ordering::Relaxed)).then(|| vec![(hash(9), vec![1])])
    }

    fn filter_hashes(&self, _: u32, _: BlockId) -> Option<Vec<Hash256>> {
        None
    }

    fn best_height(&self) -> Option<u32> {
        None
    }

    fn about_to_index(&self, _: BlockId) -> Option<BlockHash> {
        self.positions.fetch_add(1, Ordering::Relaxed);
        *self.at.lock()
    }
}

fn hash(n: u8) -> BlockHash {
    BlockHash::from([n; 32])
}

/// A node whose index stands at `at` and has the block from lookup `hit` on, and a peer that has
/// asked for it.
fn node(at: Option<BlockHash>, hit: u32) -> (Sim, Arc<Counting>, SimPeer) {
    let params =
        Arc::new(ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap());
    let opts = IdentityOptions {
        peer_block_filters: true,
        ..IdentityOptions::new()
    };
    let identity = local_identity(&params, &opts).unwrap();
    let chain = SimChain::new(Arc::clone(&params));
    chain.store_genesis_data();
    chain.set_ibd(false);
    let index = Arc::new(Counting {
        lookups: AtomicU32::new(0),
        positions: AtomicU32::new(0),
        hit: AtomicU32::new(hit),
        at: Mutex::new(at),
    });
    let mut sim = Sim::with_chain(
        params,
        identity,
        ProcessorOptions::default(),
        Registry::new(),
        Seams {
            filter_index: Arc::clone(&index) as _,
            ..Seams::default()
        },
        SIM_START,
        |_| chain,
        |cfg| cfg.local_services = local_services(&opts),
    );
    let p = asker(&mut sim, 1);
    (sim, index, p)
}

/// A new peer that asks for the genesis block's filter, with bytes behind its request.
fn asker(sim: &mut Sim, n: u8) -> SimPeer {
    let p = sim.accept(n, Permissions::NONE).unwrap();
    sim.handshake(&p, PeerVersionMsg::v24(SIM_START));
    sim.pass();
    sim.sent(&p);
    ask(sim, &p);
    p
}

fn ask(sim: &mut Sim, p: &SimPeer) {
    let mut request = vec![0; 5];
    request.extend_from_slice(sim.chain.genesis().hash.as_bytes());
    request.resize(100_000, 7);
    sim.deliver(p, &[(CommandString::GETCFILTERS.as_str(), request)]);
    sim.pass();
}

fn kept(sim: &Sim, p: &SimPeer) -> Option<usize> {
    let state = sim.shared.state_of(p.handle.id()).unwrap();
    let state = state.lock();
    state.filter_request.as_ref().map(|r| r.msg.payload.len())
}

fn filters(sim: &Sim, p: &SimPeer) -> usize {
    sim.sent(p).iter().filter(|(cmd, _)| *cmd == CommandString::CFILTER).count()
}

const NEVER: u32 = u32::MAX;

/// The request is kept without the bytes after it, and looks its range up once while it waits.
#[test]
fn a_waiting_request_is_small_and_does_not_repeat_its_lookup() {
    let (mut sim, index, p) = node(Some(hash(1)), NEVER);
    for _ in 0..100 {
        assert!(!sim.pass(), "the loop may sleep");
        assert_eq!(kept(&sim, &p), Some(37));
    }
    assert_eq!(index.counts().0, 1);
    sim.clock.advance(INDEX_WAIT);
    sim.pass();
    assert_eq!(kept(&sim, &p), None);
    assert_eq!(index.counts().0, 3);
}

/// Once the index is not about to take the block any more, the request ends before its time.
#[test]
fn a_waiting_request_ends_when_the_index_will_not_take_the_block() {
    let (mut sim, index, p) = node(Some(hash(1)), NEVER);
    *index.at.lock() = None;
    sim.pass();
    assert_eq!(kept(&sim, &p), None);
    assert_eq!(filters(&sim, &p), 0);
}

/// A request that hits does not read the index's position. One that misses just before the index
/// takes the block is answered by the second lookup, once.
#[test]
fn a_block_taken_just_after_the_lookup_is_served_once() {
    for (hit, counts) in [(1, (1, 0)), (2, (2, 1))] {
        let (mut sim, index, p) = node(None, hit);
        assert_eq!(index.counts(), counts);
        sim.pass();
        assert_eq!(kept(&sim, &p), None);
        assert_eq!(filters(&sim, &p), 1);
    }
}

/// After one request ran out of time, none waits for the index, of whichever peer and also if it
/// waits already, until the index has moved; then they do again, also where it stood before.
#[test]
fn an_index_that_is_stuck_is_waited_for_once() {
    let (mut sim, index, p) = node(Some(hash(1)), NEVER);
    sim.clock.advance(INDEX_WAIT / 2);
    let other = asker(&mut sim, 2);
    assert_eq!(kept(&sim, &other), Some(37));
    sim.clock.advance(INDEX_WAIT / 2);
    sim.pass();
    sim.pass();
    assert_eq!((kept(&sim, &p), kept(&sim, &other)), (None, None));
    ask(&mut sim, &p);
    assert_eq!(kept(&sim, &p), None);
    let third = asker(&mut sim, 3);
    assert_eq!(kept(&sim, &third), None);
    for at in [2, 1] {
        *index.at.lock() = Some(hash(at));
        ask(&mut sim, &p);
        assert_eq!(kept(&sim, &p), Some(37));
        index.hit.store(1, Ordering::Relaxed);
        *index.at.lock() = None;
        sim.pass();
        assert_eq!(filters(&sim, &p), 1);
        index.hit.store(NEVER, Ordering::Relaxed);
    }
}

/// An index that moved while a request waited in vain is slow, not stuck: others wait for it.
#[test]
fn a_slow_index_is_waited_for_again() {
    let (mut sim, index, p) = node(Some(hash(1)), NEVER);
    sim.clock.advance(INDEX_WAIT / 2);
    let other = asker(&mut sim, 2);
    *index.at.lock() = Some(hash(2));
    sim.pass();
    sim.clock.advance(INDEX_WAIT / 2);
    sim.pass();
    assert_eq!((kept(&sim, &p), kept(&sim, &other)), (None, Some(37)));
    ask(&mut sim, &p);
    assert_eq!(kept(&sim, &p), Some(37));
}

/// A waiting request goes with its peer.
#[test]
fn a_waiting_request_goes_with_its_peer() {
    let (mut sim, index, p) = node(Some(hash(1)), NEVER);
    sim.core.disconnect(p.handle.id(), dash_p2p::Why::Gate("test"));
    sim.remove_disconnected();
    assert!(sim.shared.state_of(p.handle.id()).is_none());
    sim.pass();
    assert_eq!(index.counts().0, 1);
}
