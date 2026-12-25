use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use dash_llmq::dkg::bls::{BlsPkValue, BlsSchemeKind, BlsSigValue};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_pkc::bls::{BlsEagerPk, BlsEagerSig};
use dash_primitives::{DynBitset, QuorumHash, QuorumVvecHash};

use super::*;

const T: LlmqType = LlmqType::LlmqTest;

fn who(n: u8) -> ProTxHash {
    ProTxHash::from([n; 32])
}

fn block(height: i32) -> BaseFacts {
    let mut hash = [0xb0; 32];
    hash[..4].copy_from_slice(&height.to_le_bytes());
    BaseFacts {
        height,
        hash: hash.into(),
    }
}

fn record(quorum_height: i32, signed: bool) -> SigningRecord {
    SigningRecord {
        quorum_height,
        signed,
    }
}

/// A chain whose quorums have the members 1 to 3, of which 3 is not valid and 2 did not sign.
struct Chain {
    /// The base heights, oldest first.
    quorums: Vec<i32>,
    /// The bits of each bitset.
    bits: u64,
    active: AtomicBool,
    /// The turns of [`HistoryReads::commitments`] served before a reorg makes them fail.
    turns: AtomicUsize,
    block_reads: AtomicUsize,
    gatherings: AtomicUsize,
    commitment_reads: Mutex<Vec<usize>>,
    member_reads: Mutex<Vec<i32>>,
}

impl Chain {
    fn new(quorums: Vec<i32>) -> Self {
        Self {
            quorums,
            bits: 3,
            active: AtomicBool::new(true),
            turns: AtomicUsize::new(usize::MAX),
            block_reads: AtomicUsize::new(0),
            gatherings: AtomicUsize::new(0),
            commitment_reads: Mutex::default(),
            member_reads: Mutex::default(),
        }
    }

    fn commitment(&self, quorum: &HistoryQuorum) -> P2pCommitment {
        let bits = |set: u8| DynBitset::new(self.bits, vec![set]).expect("in range");
        let sig = || BlsEagerSig::new(BlsSigValue::invalid(), BlsSchemeKind::Basic);
        P2pCommitment::with_objects(
            3,
            quorum.llmq_type,
            QuorumHash::from(*quorum.base.hash.as_bytes()),
            None,
            bits(0b01),
            bits(0b11),
            BlsEagerPk::new(BlsPkValue::invalid(), BlsSchemeKind::Basic),
            QuorumVvecHash::from([1; 32]),
            sig(),
            sig(),
        )
    }
}

impl HistoryReads for Arc<Chain> {
    fn gather_block(&self, _: &BaseFacts, height: i32) -> Option<BaseFacts> {
        self.block_reads.fetch_add(1, Ordering::Relaxed);
        self.active.load(Ordering::Relaxed).then(|| block(height))
    }

    fn quorums(&self, at: &BaseFacts, window: i32) -> Option<Vec<HistoryQuorum>> {
        assert_eq!(window, SIGNING_HISTORY_WINDOW);
        self.gatherings.fetch_add(1, Ordering::Relaxed);
        let mined = self.quorums.iter().filter(|h| **h < at.height);
        let quorum = |h: &i32| HistoryQuorum {
            llmq_type: T,
            base: block(*h),
        };
        Some(mined.map(quorum).collect())
    }

    fn commitments(
        &self,
        _: &BaseFacts,
        quorums: &[HistoryQuorum],
    ) -> Option<Vec<Arc<P2pCommitment>>> {
        let mut reads = self.commitment_reads.lock().unwrap();
        if reads.len() >= self.turns.load(Ordering::Relaxed) {
            return None;
        }
        reads.push(quorums.len());
        Some(quorums.iter().map(|q| Arc::new(self.commitment(q))).collect())
    }

    fn members(&self, quorum: &HistoryQuorum) -> Option<Vec<ProTxHash>> {
        self.member_reads.lock().unwrap().push(quorum.base.height);
        Some((1..=3).map(who).collect())
    }

    fn since(&self, base: &BaseFacts, members: &[ProTxHash]) -> Option<BTreeMap<ProTxHash, i32>> {
        Some(members.iter().map(|m| (*m, base.height)).collect())
    }
}

fn params() -> LlmqParams {
    let setup = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().expect("regtest");
    setup.consensus.llmq(T).copied().expect("regtest runs llmq_test")
}

fn ask(histories: &SigningHistories<Arc<Chain>>, base: i32) -> Option<SigningHistory> {
    histories.signing_history(&params(), &block(base), &[who(1), who(2)])
}

#[test]
fn valid_members_get_a_record_per_commitment_of_the_window() {
    // Mutants: the base at the window's end kept; the invalid member 3 recorded.
    let at = SIGNING_HISTORY_WINDOW + 48;
    let chain = Arc::new(Chain::new(vec![24, 48, 72, 96]));
    let histories = SigningHistories::new(Arc::clone(&chain));
    let got = ask(&histories, at + 1).expect("a history");
    let all = |signed| vec![record(72, signed), record(96, signed)];
    assert_eq!(*got.records, BTreeMap::from([(who(1), all(true)), (who(2), all(false))]));
    assert_eq!(got.since, BTreeMap::from([(who(1), at + 1), (who(2), at + 1)]));
}

#[test]
fn sessions_of_an_interval_gather_once_and_later_ones_read_new_members_only() {
    let chain = Arc::new(Chain::new((1..=40).map(|i| i * 24).collect()));
    let histories = SigningHistories::new(Arc::clone(&chain));
    let first = ask(&histories, 960).expect("a history");
    // The next index of a rotated quorum, whose base is one block later.
    let second = ask(&histories, 961).expect("a history");
    assert!(Arc::ptr_eq(&first.records, &second.records));
    assert_eq!(chain.gatherings.load(Ordering::Relaxed), 1);
    assert_eq!(*chain.commitment_reads.lock().unwrap(), [8, 8, 8, 8, 7]);
    let heights: Vec<i32> = (1..40).map(|i| i * 24).collect();
    assert_eq!(*chain.member_reads.lock().unwrap(), heights, "oldest first");

    chain.member_reads.lock().unwrap().clear();
    let third = ask(&histories, 984).expect("a history");
    assert_eq!(*chain.member_reads.lock().unwrap(), [960]);
    assert_eq!(third.records[&who(1)].len(), 40);
}

#[test]
fn a_block_off_the_active_chain_has_no_history_even_when_gathered_before() {
    let chain = Arc::new(Chain::new(vec![24]));
    let histories = SigningHistories::new(Arc::clone(&chain));
    assert!(ask(&histories, 48).is_some());
    chain.active.store(false, Ordering::Relaxed);
    assert!(ask(&histories, 48).is_none());
    chain.active.store(true, Ordering::Relaxed);
    assert!(ask(&histories, 48).is_some());
    assert_eq!(chain.gatherings.load(Ordering::Relaxed), 1);
}

#[test]
fn a_block_reorged_while_another_session_gathers_has_no_history() {
    // Mutant: the active chain tested before the lock.
    let chain = Arc::new(Chain::new(vec![24]));
    let histories = SigningHistories::new(Arc::clone(&chain));
    assert!(ask(&histories, 48).is_some());
    let gathering = histories.caches.lock().unwrap();
    std::thread::scope(|s| {
        let waiting = s.spawn(|| ask(&histories, 48));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(chain.block_reads.load(Ordering::Relaxed), 1, "waits before it reads");
        chain.active.store(false, Ordering::Relaxed);
        drop(gathering);
        assert!(waiting.join().unwrap().is_none());
    });
}

#[test]
fn a_reorg_between_two_turns_makes_the_history_unavailable_and_keeps_nothing() {
    // Mutant: a turn that reads nothing skipped.
    let chain = Arc::new(Chain::new((1..=12).map(|i| i * 24).collect()));
    let histories = SigningHistories::new(Arc::clone(&chain));
    chain.turns.store(1, Ordering::Relaxed);
    assert!(ask(&histories, 312).is_none());
    chain.turns.store(usize::MAX, Ordering::Relaxed);
    let got = ask(&histories, 312).expect("a history");
    assert_eq!(chain.gatherings.load(Ordering::Relaxed), 2, "not cached");
    assert_eq!(got.records[&who(1)].len(), 12);
}

#[test]
fn a_commitment_with_fewer_bits_than_members_makes_the_history_unavailable() {
    let mut chain = Chain::new(vec![24]);
    chain.bits = 2;
    let chain = Arc::new(chain);
    let histories = SigningHistories::new(Arc::clone(&chain));
    assert!(ask(&histories, 48).is_none());
    assert!(ask(&histories, 48).is_none());
    assert_eq!(chain.gatherings.load(Ordering::Relaxed), 2, "not cached");
}

#[test]
fn the_four_most_recently_used_results_are_kept() {
    let chain = Arc::new(Chain::new(Vec::new()));
    let histories = SigningHistories::new(Arc::clone(&chain));
    let gatherings = || chain.gatherings.load(Ordering::Relaxed);
    for base in [24, 48, 72, 96, 24, 120] {
        assert!(ask(&histories, base).is_some());
    }
    assert_eq!(gatherings(), 5);
    assert!(ask(&histories, 24).is_some());
    assert_eq!(gatherings(), 5, "used after 48");
    assert!(ask(&histories, 48).is_some());
    assert_eq!(gatherings(), 6, "48 made room for 120");
}

#[test]
fn a_quorums_members_are_dropped_a_window_after_its_records() {
    let chain = Arc::new(Chain::new(vec![48, 72]));
    let histories = SigningHistories::new(chain);
    let kept = |histories: &SigningHistories<Arc<Chain>>| {
        let caches = histories.caches.lock().unwrap();
        let mut heights: Vec<i32> = caches.signers.values().map(|(h, _)| *h).collect();
        heights.sort_unstable();
        heights
    };
    ask(&histories, 96).expect("a history");
    assert_eq!(kept(&histories), [48, 72]);
    ask(&histories, 2 * SIGNING_HISTORY_WINDOW + 48).expect("a history");
    assert_eq!(kept(&histories), [72]);
}
