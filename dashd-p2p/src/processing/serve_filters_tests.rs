//! What a request that waits for the index keeps and costs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use dash_consensus::BlockId;
use dash_num::Hash256;
use dash_p2p::{CommandString, Permissions};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_primitives::BlockHash;

use super::INDEX_WAIT;
use crate::fingerprint::{IdentityOptions, local_identity, local_services};
use crate::processing::logic::ProcessorOptions;
use crate::processing::seams::BlockFilterIndex;
use crate::sim::{PeerVersionMsg, SIM_START, Sim, SimChain, SimPeer};
use crate::{Registry, Seams};

/// An index without any filter, which counts its lookups.
#[derive(Default)]
struct Counting {
    lookups: AtomicU32,
    behind: AtomicBool,
}

impl BlockFilterIndex for Counting {
    fn filter(&self, _: BlockId) -> Option<Vec<u8>> {
        None
    }

    fn filter_header(&self, _: BlockId) -> Option<Hash256> {
        None
    }

    fn filters(&self, _: u32, _: BlockId) -> Option<Vec<(BlockHash, Vec<u8>)>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn filter_hashes(&self, _: u32, _: BlockId) -> Option<Vec<Hash256>> {
        None
    }

    fn best_height(&self) -> Option<u32> {
        None
    }

    fn about_to_index(&self, _: BlockId) -> bool {
        self.behind.load(Ordering::Relaxed)
    }
}

fn node() -> (Sim, Arc<Counting>, SimPeer) {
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
    let index = Arc::new(Counting::default());
    index.behind.store(true, Ordering::Relaxed);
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
    let p = sim.accept(1, Permissions::NONE).unwrap();
    sim.handshake(&p, PeerVersionMsg::v24(SIM_START));
    sim.pass();
    let mut request = vec![0; 5];
    request.extend_from_slice(sim.chain.genesis().hash.as_bytes());
    request.resize(100_000, 7);
    sim.deliver(&p, &[(CommandString::GETCFILTERS.as_str(), request)]);
    sim.pass();
    (sim, index, p)
}

fn kept(sim: &Sim, p: &SimPeer) -> Option<usize> {
    let state = sim.shared.state_of(p.handle.id()).unwrap();
    let state = state.lock();
    state.filter_request.as_ref().map(|r| r.msg.payload.len())
}

/// The request is kept without the bytes after it, and looks its range up once while it waits.
#[test]
fn a_waiting_request_is_small_and_does_not_repeat_its_lookup() {
    let (mut sim, index, p) = node();
    for _ in 0..100 {
        assert!(!sim.pass(), "the loop may sleep");
        assert_eq!(kept(&sim, &p), Some(37));
    }
    assert_eq!(index.lookups.load(Ordering::Relaxed), 1);
    sim.clock.advance(INDEX_WAIT);
    sim.pass();
    assert_eq!(kept(&sim, &p), None);
    assert_eq!(index.lookups.load(Ordering::Relaxed), 3);
}

/// Once the index is not about to take the block any more, the request ends before its time.
#[test]
fn a_waiting_request_ends_with_its_reason() {
    let (mut sim, index, p) = node();
    index.behind.store(false, Ordering::Relaxed);
    sim.pass();
    assert_eq!(kept(&sim, &p), None);
}

/// A waiting request goes with its peer.
#[test]
fn a_waiting_request_goes_with_its_peer() {
    let (mut sim, index, p) = node();
    sim.core.disconnect(p.handle.id(), dash_p2p::Why::Gate("test"));
    sim.remove_disconnected();
    assert!(sim.shared.state_of(p.handle.id()).is_none());
    sim.pass();
    assert_eq!(index.lookups.load(Ordering::Relaxed), 1);
}
