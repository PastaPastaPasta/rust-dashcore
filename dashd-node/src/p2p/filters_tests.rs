//! [`FilterSlot`] under the processor's compact-filter handlers, over `MemFilterIndex` filled
//! from the filters `SimFilterIndex` builds.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dash_consensus::BlockId;
use dash_p2p::{CommandString, Permissions};
use dash_params::{ChainParamsBuilder, Network as CoreNetwork, Release};
use dash_primitives::BlockHash;
use dashd_indexes::api::{
    Ancestry, BlockFilter, BlockRef, FilterHash, FilterHeader, FilterIndexReader, IndexError,
    IndexStatus, IndexSummary,
};
use dashd_indexes::testing::MemFilterIndex;
use dashd_p2p::fingerprint::{IdentityOptions, local_identity, local_services};
use dashd_p2p::processing::seams::{BlockFilterIndex, ChainAccess, EntryFacts, TreeRead};
use dashd_p2p::processing::serve_filters::INDEX_WAIT;
use dashd_p2p::sim::filters::SimFilterIndex;
use dashd_p2p::sim::transcript::Hooks;
use dashd_p2p::sim::{PeerVersionMsg, SIM_START, Sim, SimChain, SimPeer};
use dashd_p2p::{ProcessorOptions, Registry, Seams};

use super::FilterSlot;
use super::filters::MAX_LAG;

fn chain() -> Arc<SimChain> {
    let params =
        Arc::new(ChainParamsBuilder::new(CoreNetwork::Regtest, Release::V24_0).build().unwrap());
    let chain = SimChain::new(params);
    chain.store_genesis_data();
    chain
}

fn extend(chain: &SimChain, base: &EntryFacts, n: usize, salt: u8) -> Vec<EntryFacts> {
    let blocks = SimChain::build_blocks(base, n, 1, salt);
    chain.store_blocks(&blocks);
    std::iter::once(*base).chain(blocks.iter().map(|b| chain.by_hash(&b.hash()).unwrap())).collect()
}

/// Copies `built`'s entries on `tip`'s ancestry into `entries`, by block hash.
fn mirror(
    chain: &SimChain,
    built: &SimFilterIndex,
    entries: &mut HashMap<BlockHash, (BlockFilter, FilterHeader)>,
    tip: BlockId,
) {
    built.index_coinbase_chain(tip);
    let mut next = Some(tip);
    while let Some(entry) = next.and_then(|id| chain.entry(id)) {
        if entries.contains_key(&entry.hash) {
            break;
        }
        let encoded = built.filter(entry.id).unwrap();
        let filter = BlockFilter::from_encoded(&entry.hash, encoded, false).unwrap();
        entries.insert(entry.hash, (filter, built.filter_header(entry.id).unwrap()));
        next = entry.prev;
    }
}

fn mem(entries: &HashMap<BlockHash, (BlockFilter, FilterHeader)>, best: u32) -> MemFilterIndex {
    let mut index = MemFilterIndex {
        entries: entries.clone(),
        ..MemFilterIndex::default()
    };
    index.status.best_block_height = best;
    index
}

fn node(chain: &Arc<SimChain>, slot: &Arc<FilterSlot>) -> Sim {
    let params = Arc::clone(chain.params());
    let opts = IdentityOptions {
        peer_block_filters: true,
        ..IdentityOptions::new()
    };
    let identity = local_identity(&params, &opts).unwrap();
    slot.bind_chain(Arc::clone(chain) as _);
    let chain = Arc::clone(chain);
    Sim::with_chain(
        params,
        identity,
        ProcessorOptions::default(),
        Registry::new(),
        Seams {
            filter_index: Arc::clone(slot) as _,
            ..Seams::default()
        },
        SIM_START,
        |_| chain,
        |cfg| {
            cfg.peer_timeout = 60;
            cfg.local_services = local_services(&opts);
        },
    )
}

struct Mirror {
    built: SimFilterIndex,
    entries: HashMap<BlockHash, (BlockFilter, FilterHeader)>,
    slot: Arc<FilterSlot>,
}

impl Hooks for Mirror {
    fn settled(&mut self, sim: &mut Sim) {
        let tip = sim.chain.snapshot().tip;
        mirror(&sim.chain, &self.built, &mut self.entries, tip.tip);
        self.slot.attach(Arc::new(mem(&self.entries, tip.tip_height)));
    }
}

/// Core v24.0.0's recorded cfilter, cfheaders and cfcheckpt bytes, served through the slot.
#[test]
fn slot_replays_core_serve_cfilters_transcript() {
    let chain = chain();
    let slot = Arc::new(FilterSlot::default());
    let sim = node(&chain, &slot);
    let mut hooks = Mirror {
        built: SimFilterIndex::new(Arc::clone(&chain)),
        entries: HashMap::new(),
        slot,
    };
    let name = "serve-cfilters";
    let path =
        format!("{}/../dashd-p2p/tests/fixtures/dashd-v24/{name}.txt", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    dashd_p2p::sim::transcript::replay(name, &text, sim, &mut hooks);
}

/// Every seam read through the slot equals `SimFilterIndex`'s, on the active and a stale branch.
#[test]
fn slot_reads_equal_built_index_on_both_branches() {
    let chain = chain();
    let main = extend(&chain, &chain.genesis(), 1001, 0x11);
    let side = extend(&chain, &main[999], 3, 0x22);
    let built = SimFilterIndex::new(Arc::clone(&chain));
    let mut entries = HashMap::new();
    mirror(&chain, &built, &mut entries, side[3].id);
    mirror(&chain, &built, &mut entries, main[1001].id);
    chain.set_tip(main[1001].id);
    let slot = FilterSlot::default();
    slot.bind_chain(Arc::clone(&chain) as _);
    assert!(!slot.available());
    assert_eq!(slot.filters(0, main[1].id), None);
    slot.attach(Arc::new(mem(&entries, 1001)));
    assert!(slot.available());
    for stop in [main[0], main[1000], main[1001], side[1], side[3]] {
        for start in [0, 1, 999, 1000, 1001, 1002] {
            assert_eq!(slot.filters(start, stop.id), built.filters(start, stop.id));
            assert_eq!(slot.filter_hashes(start, stop.id), built.filter_hashes(start, stop.id));
        }
        assert_eq!(slot.filter(stop.id), built.filter(stop.id));
        assert_eq!(slot.filter_header(stop.id), built.filter_header(stop.id));
    }
    assert_eq!(slot.filters(1000, side[3].id).unwrap()[1].0, side[2].hash);
    assert_eq!(slot.best_height(), Some(1001));
    slot.attach(Arc::new(mem(&entries, 1002)));
    assert_eq!(slot.best_height(), Some(1001));
    slot.attach(Arc::new(mem(&HashMap::new(), 0)));
    assert_eq!(slot.best_height(), None);
    slot.attach(Arc::new(mem(&entries, 0)));
    assert_eq!(slot.best_height(), Some(0));
    slot.detach();
    assert!(!slot.available());
    assert_eq!(slot.filter(main[0].id), None);
}

fn peer(sim: &mut Sim, n: u8) -> SimPeer {
    let p = sim.accept(n, Permissions::NONE).unwrap();
    sim.handshake(&p, PeerVersionMsg::v24(SIM_START));
    sim.pass();
    sim.sent(&p);
    p
}

/// Each request for a valid stop: the replies sent, and whether the peer was disconnected.
fn ask_all(sim: &mut Sim, stop: BlockHash) -> Vec<(usize, bool)> {
    [("getcfilters", Some(1)), ("getcfheaders", Some(1)), ("getcfcheckpt", None)]
        .into_iter()
        .enumerate()
        .map(|(i, (cmd, start))| {
            let p = peer(sim, i as u8 + 1);
            let mut data = vec![0];
            if let Some(start) = start {
                data.extend_from_slice(&u32::to_le_bytes(start));
            }
            data.extend_from_slice(stop.as_bytes());
            sim.deliver(&p, &[(cmd, data)]);
            sim.pass();
            let replies = sim
                .sent(&p)
                .into_iter()
                .filter(|(c, _)| {
                    [CommandString::CFILTER, CommandString::CFHEADERS, CommandString::CFCHECKPT]
                        .contains(c)
                })
                .count();
            assert_eq!(sim.shared.misbehavior(p.handle.id()).unwrap().0, 0);
            (replies, p.handle.disconnect_requested())
        })
        .collect()
}

/// Core's `Filter index for supported type basic not found`: ignored, the peer kept.
// Core: net_processing.cpp:3480-3483 at v24.0.0
#[test]
fn no_attached_reader_ignores_requests() {
    let chain = chain();
    let c = extend(&chain, &chain.genesis(), 1000, 0x11);
    chain.set_tip(c[1000].id);
    chain.set_ibd(false);
    let slot = Arc::new(FilterSlot::default());
    let mut sim = node(&chain, &slot);
    assert_eq!(ask_all(&mut sim, c[1000].hash), [(0, false); 3]);
}

struct Failing;

impl IndexStatus for Failing {
    fn summary(&self) -> IndexSummary {
        MemFilterIndex::default().summary()
    }

    fn block_until_synced(&self) -> bool {
        false
    }
}

fn io<T>() -> Result<T, IndexError> {
    Err(IndexError::Io("unreadable".to_owned()))
}

impl FilterIndexReader for Failing {
    fn filter(&self, _: &BlockRef) -> Result<Option<BlockFilter>, IndexError> {
        io()
    }

    fn filter_header(&self, _: &BlockRef) -> Result<Option<FilterHeader>, IndexError> {
        io()
    }

    fn filter_range(
        &self,
        _: u32,
        _: &BlockRef,
        _: &dyn Ancestry,
    ) -> Result<Option<Vec<BlockFilter>>, IndexError> {
        io()
    }

    fn filter_hash_range(
        &self,
        _: u32,
        _: &BlockRef,
        _: &dyn Ancestry,
    ) -> Result<Option<Vec<FilterHash>>, IndexError> {
        io()
    }
}

/// A failed lookup: Core's `Failed to find block filter ...` and an ignored request, the peer
/// kept; a working reader attached later serves.
// Core: net_processing.cpp:3507, :3541, :3549, :3589 at v24.0.0
#[test]
fn reader_error_ignores_requests() {
    let chain = chain();
    let c = extend(&chain, &chain.genesis(), 1000, 0x11);
    chain.set_tip(c[1000].id);
    chain.set_ibd(false);
    let slot = Arc::new(FilterSlot::default());
    let mut sim = node(&chain, &slot);
    slot.attach(Arc::new(Failing));
    assert_eq!(ask_all(&mut sim, c[1000].hash), [(0, false); 3]);
    assert_eq!(slot.best_height(), None);
    let built = SimFilterIndex::new(Arc::clone(&chain));
    let mut entries = HashMap::new();
    mirror(&chain, &built, &mut entries, c[1000].id);
    slot.attach(Arc::new(mem(&entries, 1000)));
    assert_eq!(ask_all(&mut sim, c[1000].hash), [(1000, false), (1, false), (1, false)]);
}

const REQUESTS: [(&str, Option<u32>, usize); 3] =
    [("getcfilters", Some(1), 1000), ("getcfheaders", Some(1), 1), ("getcfcheckpt", None, 1)];

fn frame(cmd: &'static str, start: Option<u32>, stop: BlockHash) -> (&'static str, Vec<u8>) {
    let mut data = vec![0];
    data.extend(start.iter().flat_map(|start| start.to_le_bytes()));
    data.extend_from_slice(stop.as_bytes());
    (cmd, data)
}

fn ping(nonce: u64) -> (&'static str, Vec<u8>) {
    ("ping", nonce.to_le_bytes().to_vec())
}

/// Passes until the processor has no more work, as its thread runs them without a pause.
fn settle(sim: &mut Sim) {
    while sim.pass() {}
}

/// The filter replies and the pongs sent to `p` since the last call.
fn replies(sim: &Sim, p: &SimPeer) -> (usize, usize) {
    let sent = sim.sent(p);
    let count = |cmds: &[CommandString]| sent.iter().filter(|(c, _)| cmds.contains(c)).count();
    (
        count(&[CommandString::CFILTER, CommandString::CFHEADERS, CommandString::CFCHECKPT]),
        count(&[CommandString::PONG]),
    )
}

/// An index that tells which block it stands at, and whose reads may fail.
struct Following {
    index: MemFilterIndex,
    best: BlockHash,
    fails: bool,
    hurried: Arc<AtomicUsize>,
}

impl Following {
    fn reads(&self) -> &dyn FilterIndexReader {
        if self.fails {
            &Failing
        } else {
            &self.index
        }
    }
}

impl IndexStatus for Following {
    fn summary(&self) -> IndexSummary {
        self.index.summary()
    }

    fn block_until_synced(&self) -> bool {
        unreachable!("the thread that serves every peer never waits")
    }

    fn best_block(&self) -> Option<(u32, BlockHash)> {
        Some((self.index.status.best_block_height, self.best))
    }

    fn hurry(&self) {
        self.hurried.fetch_add(1, Ordering::Relaxed);
    }
}

impl FilterIndexReader for Following {
    fn filter(&self, block: &BlockRef) -> Result<Option<BlockFilter>, IndexError> {
        self.reads().filter(block)
    }

    fn filter_header(&self, block: &BlockRef) -> Result<Option<FilterHeader>, IndexError> {
        self.reads().filter_header(block)
    }

    fn filter_range(
        &self,
        start: u32,
        stop: &BlockRef,
        ancestry: &dyn Ancestry,
    ) -> Result<Option<Vec<BlockFilter>>, IndexError> {
        self.reads().filter_range(start, stop, ancestry)
    }

    fn filter_hash_range(
        &self,
        start: u32,
        stop: &BlockRef,
        ancestry: &dyn Ancestry,
    ) -> Result<Option<Vec<FilterHash>>, IndexError> {
        self.reads().filter_hash_range(start, stop, ancestry)
    }
}

/// A node with 1,000 blocks, and the filters of them all.
struct Lagging {
    sim: Sim,
    slot: Arc<FilterSlot>,
    c: Vec<EntryFacts>,
    entries: HashMap<BlockHash, (BlockFilter, FilterHeader)>,
    /// How often a request asked the index for the blocks it has not read.
    hurried: Arc<AtomicUsize>,
}

impl Lagging {
    fn new() -> Self {
        let chain = chain();
        let c = extend(&chain, &chain.genesis(), 1000, 0x11);
        chain.set_tip(c[1000].id);
        chain.set_ibd(false);
        let built = SimFilterIndex::new(Arc::clone(&chain));
        let mut entries = HashMap::new();
        mirror(&chain, &built, &mut entries, c[1000].id);
        let slot = Arc::new(FilterSlot::default());
        let sim = node(&chain, &slot);
        Self {
            sim,
            slot,
            c,
            entries,
            hurried: Arc::default(),
        }
    }

    /// The index has taken the blocks up to `best`.
    fn index_at(&self, best: u32, synced: bool) {
        self.attach(best, synced, false);
    }

    fn attach(&self, best: u32, synced: bool, fails: bool) {
        let mut entries = self.entries.clone();
        for entry in &self.c[best as usize + 1..] {
            entries.remove(&entry.hash);
        }
        let mut index = mem(&entries, best);
        index.status.synced = synced;
        self.slot.attach(Arc::new(Following {
            index,
            best: self.c[best as usize].hash,
            fails,
            hurried: Arc::clone(&self.hurried),
        }));
    }
}

/// A request for a block the index has not taken yet is answered once it has, and the peer's
/// next message after it (BL-1525). Other peers are served meanwhile.
#[test]
fn a_request_ahead_of_the_index_is_answered_when_it_has_the_block() {
    let mut n = Lagging::new();
    let other = peer(&mut n.sim, 9);
    for (i, (cmd, start, count)) in REQUESTS.into_iter().enumerate() {
        n.index_at(999, true);
        let p = peer(&mut n.sim, i as u8 + 1);
        n.hurried.store(0, Ordering::Relaxed);
        n.sim.deliver(&p, &[frame(cmd, start, n.c[1000].hash), ping(1)]);
        n.sim.deliver(&other, &[frame("getcfheaders", Some(1), n.c[999].hash), ping(2)]);
        settle(&mut n.sim);
        assert!(n.hurried.load(Ordering::Relaxed) > 0, "{cmd}: V may have left the index asleep");
        assert_eq!(replies(&n.sim, &p), (0, 0), "{cmd}");
        assert_eq!(replies(&n.sim, &other), (1, 1), "{cmd}");
        n.index_at(1000, true);
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (count, 1), "{cmd}");
        assert!(!p.handle.disconnect_requested());
    }
}

/// An index that stays behind costs the asking peer its wait and nobody else anything: the
/// request ends unanswered, as a miss always did.
#[test]
fn a_request_ends_when_the_index_stays_behind() {
    for (cmd, start, _) in REQUESTS {
        // A node each: an index that was waited for in vain is not waited for again.
        let mut n = Lagging::new();
        n.index_at(999, true);
        let (p, other) = (peer(&mut n.sim, 1), peer(&mut n.sim, 2));
        n.sim.deliver(&p, &[frame(cmd, start, n.c[1000].hash), ping(1)]);
        settle(&mut n.sim);
        n.sim.clock.advance(INDEX_WAIT - Duration::from_millis(1));
        n.sim.deliver(&other, &[frame("getcfheaders", Some(1), n.c[999].hash), ping(2)]);
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (0, 0), "{cmd}");
        assert_eq!(replies(&n.sim, &other), (1, 1), "{cmd}");
        n.sim.clock.advance(Duration::from_millis(1));
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (0, 1), "{cmd}");
        assert!(!p.handle.disconnect_requested());
        n.index_at(1000, true);
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (0, 0), "{cmd}: ended, not only silent");
    }
}

/// Any other miss ends the request at once: an index that is syncing or far behind, one that
/// lost a block it had, a failing one, and a block off the active chain.
#[test]
fn other_misses_do_not_wait() {
    let mut n = Lagging::new();
    let side = extend(&n.sim.chain, &n.c[999], 1, 0x22)[1];
    n.sim.chain.set_tip(side.id);
    n.sim.chain.set_tip(n.c[1000].id);
    let p = peer(&mut n.sim, 1);
    let miss = |n: &mut Lagging, stop: BlockHash, what: &str| {
        for (cmd, start, _) in REQUESTS {
            n.sim.deliver(&p, &[frame(cmd, start, stop), ping(1)]);
            settle(&mut n.sim);
            assert_eq!(replies(&n.sim, &p), (0, 1), "{cmd}: {what}");
        }
    };
    let tip = n.c[1000].hash;
    n.index_at(999, false);
    miss(&mut n, tip, "syncing");
    n.index_at(1000 - MAX_LAG - 1, true);
    miss(&mut n, tip, "far behind");
    n.attach(999, true, true);
    miss(&mut n, tip, "a failing index");
    n.index_at(999, true);
    miss(&mut n, side.hash, "a side block");
    let entry = n.entries.remove(&tip).unwrap();
    n.index_at(1000, true);
    miss(&mut n, tip, "its own best block lost");
    n.entries.insert(tip, entry);
    let next = extend(&n.sim.chain, &n.c[1000], 1, 0x11)[1];
    n.sim.chain.set_tip(next.id);
    let built = SimFilterIndex::new(Arc::clone(&n.sim.chain));
    mirror(&n.sim.chain, &built, &mut n.entries, next.id);
    n.entries.remove(&tip);
    n.c.push(next);
    n.index_at(1001, true);
    miss(&mut n, tip, "a lost block");
}

/// A checkpoint request waits for its last checkpoint, not for its stop block, also when only
/// the checkpoint is on the active chain.
#[test]
fn a_checkpoint_request_waits_for_its_last_checkpoint_only() {
    for on_active_chain in [true, false] {
        // A node each: the checkpoint headers served are cached.
        let mut n = Lagging::new();
        let next = extend(&n.sim.chain, &n.c[1000], 1, 0x11)[1];
        let side = extend(&n.sim.chain, &n.c[1000], 1, 0x22)[1];
        n.sim.chain.set_tip(side.id);
        n.sim.chain.set_tip(next.id);
        let stop = if on_active_chain {
            next.hash
        } else {
            side.hash
        };
        let p = peer(&mut n.sim, 1);
        n.index_at(999, true);
        n.sim.deliver(&p, &[frame("getcfcheckpt", None, stop), ping(1)]);
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (0, 0));
        n.index_at(1000, true);
        settle(&mut n.sim);
        assert_eq!(replies(&n.sim, &p), (1, 1));
    }
}

/// The farthest an index may be behind, and two requests of one peer: both are answered, in
/// order.
#[test]
fn two_requests_wait_for_an_index_at_the_lag_limit() {
    let mut n = Lagging::new();
    n.index_at(1000 - MAX_LAG, true);
    let p = peer(&mut n.sim, 1);
    let tip = n.c[1000].hash;
    n.sim.deliver(
        &p,
        &[frame("getcfheaders", Some(1), tip), frame("getcfilters", Some(991), tip), ping(1)],
    );
    settle(&mut n.sim);
    assert_eq!(replies(&n.sim, &p), (0, 0));
    n.index_at(1000, true);
    settle(&mut n.sim);
    let sent = n.sim.sent(&p).into_iter().map(|(cmd, _)| cmd);
    let filters = [CommandString::CFHEADERS, CommandString::CFILTER, CommandString::PONG];
    let sent: Vec<_> = sent.filter(|cmd| filters.contains(cmd)).collect();
    assert_eq!(sent.len(), 12);
    assert_eq!((sent[0], sent[1], sent[11]), (filters[0], filters[1], filters[2]));
}

/// A reorganization the index has not followed yet: the new block at its own best height is
/// waited for too.
#[test]
fn a_request_waits_while_the_index_is_on_the_old_branch() {
    let mut n = Lagging::new();
    let new = extend(&n.sim.chain, &n.c[999], 1, 0x22)[1];
    n.index_at(1000, true);
    n.sim.chain.set_tip(new.id);
    let p = peer(&mut n.sim, 1);
    n.sim.deliver(&p, &[frame("getcfheaders", Some(1), new.hash), ping(1)]);
    settle(&mut n.sim);
    assert_eq!(replies(&n.sim, &p), (0, 0));
    let built = SimFilterIndex::new(Arc::clone(&n.sim.chain));
    mirror(&n.sim.chain, &built, &mut n.entries, new.id);
    n.c[1000] = new;
    n.index_at(1000, true);
    settle(&mut n.sim);
    assert_eq!(replies(&n.sim, &p), (1, 1));
}
