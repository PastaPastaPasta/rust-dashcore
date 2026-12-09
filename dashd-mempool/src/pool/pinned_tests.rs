//! The entries an InstantSend lock pins and their usage (`m_pinned_usage`).

use std::collections::BTreeSet;
use std::sync::Arc;

use dash_consensus::{Tx, TxRef};
use dash_dml::MnList;
use dash_primitives::{OutPoint, Transaction, TxHash, TxIn, TxOut, TxType};

use super::usage::entry_usage;
use crate::api::RelayRead;
use crate::is::IsAcceptHooks;
use crate::options::MemPoolOptions;
use crate::pool::{EntryMetadata, PoolState};
use crate::types::IsConflict;
use crate::types::MemPoolRemovalReason;

fn tx(n: u32, inputs: &[OutPoint]) -> TxRef {
    Arc::new(Tx::new(Transaction::new(
        2,
        TxType::new(0),
        inputs.iter().map(|p| TxIn::new(*p, vec![].into(), u32::MAX)).collect(),
        vec![TxOut::from_duffs(1, vec![0x51].into()); 2],
        n,
        vec![],
    )))
}

fn external(n: u8) -> OutPoint {
    OutPoint::new(TxHash::from([n; 32]), 0)
}

fn add(pool: &mut PoolState, tx: &TxRef) {
    let entry = pool.new_entry(
        tx.clone(),
        EntryMetadata {
            fee: 1_000,
            ..Default::default()
        },
    );
    pool.add_unchecked(entry, &MnList::default_pre_dip3());
    pool.check();
}

/// InstantSend with `IsLocked` true for `locked` and `IsWaitingForTx` true for `waiting`.
struct Hooks {
    locked: BTreeSet<TxHash>,
    waiting: BTreeSet<TxHash>,
}

impl IsAcceptHooks for Hooks {
    fn is_enabled(&self) -> bool {
        true
    }
    fn conflicting_lock(&self, _: &Tx) -> Option<IsConflict> {
        None
    }
    fn is_waiting_for_tx(&self, txid: &TxHash) -> bool {
        self.waiting.contains(txid)
    }
    fn is_locked(&self, txid: &TxHash) -> bool {
        self.locked.contains(txid)
    }
}

fn usage_of(pool: &PoolState, tx: &TxRef) -> usize {
    entry_usage(&pool.entries()[&tx.txid()])
}

/// An entry that is locked, or whose lock waits for it, is pinned when added, and the pinned
/// usage counts it; an entry with neither is not. The pinned usage is above the pinned entries'
/// own usage and at most the pool's. Removing a pinned entry takes its usage out again.
// Core: v24.0.5 src/txmempool.cpp:444-446, :745, :2016-2030; src/test/mempool_tests.cpp:595-598
#[test]
fn a_locked_or_awaited_entry_is_pinned_on_add_and_counted_until_removed() {
    let mut pool = PoolState::new(MemPoolOptions::default());
    let (locked, waited, plain) =
        (tx(1, &[external(1)]), tx(2, &[external(2)]), tx(3, &[external(3)]));
    pool.is_hooks = Arc::new(Hooks {
        locked: BTreeSet::from([locked.txid()]),
        waiting: BTreeSet::from([waited.txid()]),
    });
    for t in [&locked, &waited, &plain] {
        add(&mut pool, t);
    }
    let pinned = |pool: &PoolState, t: &TxRef| pool.entries()[&t.txid()].is_instant_send_pinned();
    assert!(pinned(&pool, &locked) && pinned(&pool, &waited) && !pinned(&pool, &plain));
    let both = usage_of(&pool, &locked) + usage_of(&pool, &waited);
    assert_eq!(pool.pinned_usage(), both as u64);
    let own: usize =
        [&locked, &waited].iter().map(|t| pool.entries()[&t.txid()].dynamic_memory_usage()).sum();
    assert!(pool.pinned_usage() > own as u64);
    assert!(pool.pinned_usage() <= pool.dynamic_memory_usage() as u64);

    let waited_usage = usage_of(&pool, &waited);
    pool.remove_recursive(&locked, MemPoolRemovalReason::Manual);
    pool.check();
    assert_eq!(pool.pinned_usage(), waited_usage as u64);
    pool.remove_recursive(&waited, MemPoolRemovalReason::Manual);
    pool.check();
    assert_eq!(pool.pinned_usage(), 0);
}

/// `PinInstantSendLocked` pins a resident entry once, counting its usage once however often it
/// is asked, and reports it present; an absent txid pins nothing and reports absent.
// Core: v24.0.5 src/txmempool.cpp:2024-2030, :2039-2043
#[test]
fn pinning_a_resident_entry_counts_it_once_and_an_absent_one_reports_absent() {
    let mut pool = PoolState::new(MemPoolOptions::default());
    let resident = tx(1, &[external(1)]);
    add(&mut pool, &resident);
    assert_eq!(pool.pinned_usage(), 0);

    assert!(pool.pin_instant_send_locked(&resident.txid()));
    let once = usage_of(&pool, &resident) as u64;
    assert_eq!(pool.pinned_usage(), once);
    assert!(pool.pin_instant_send_locked(&resident.txid()));
    assert_eq!(pool.pinned_usage(), once);
    pool.check();

    assert!(!pool.pin_instant_send_locked(&TxHash::from([9; 32])));
    assert_eq!(pool.pinned_usage(), once);
}

/// A relay reader sees the pool's pinned usage, the InstantSend fee floor it sets and
/// `-maxmempool`.
// Core: v24.0.5 src/txmempool.h:476, :691-695; src/txmempool.cpp:2032-2037
#[test]
fn a_relay_reader_sees_the_pinned_usage_its_lock_fee_and_the_pool_size() {
    let mut pool = PoolState::new(MemPoolOptions {
        lock_fee_start_bytes: 1,
        ..Default::default()
    });
    let resident = tx(1, &[external(1)]);
    add(&mut pool, &resident);
    let floor = pool.options().min_relay_feerate;
    let read = |pool: &PoolState| {
        let r: &dyn RelayRead = pool;
        (r.pinned_usage(), r.instant_send_min_fee(), r.max_size_bytes())
    };
    let max = pool.options().max_size_bytes;
    assert_eq!(read(&pool), (0, floor, max));

    assert!(pool.pin_instant_send_locked(&resident.txid()));
    let (pinned, fee, size) = read(&pool);
    assert_eq!(pinned, usage_of(&pool, &resident) as u64);
    assert!(fee > floor);
    assert_eq!(fee, pool.instant_send_min_fee());
    assert_eq!(size, max);
}
