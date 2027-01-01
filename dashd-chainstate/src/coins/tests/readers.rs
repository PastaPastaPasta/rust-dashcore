//! [`CoinReaders`] (BL-1529): a block's first slow read hands the readers what the block still
//! needs from the database, a fast one never does, a reader's failed read changes nothing for V, and
//! the drop waits for the read a reader is in.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dash_consensus::primitives::{OutPoint, Tx, TxRef};
use dashd_store::ErrorKind;

use super::*;
use crate::chain::spawn_thread;
use crate::coins::model::spending;
use crate::coins::{BlockOverlay, CoinReaders};
use crate::store::CHAINSTATE_SCHEMA;

/// Far more than a read of the tests' database takes, on a loaded box too.
const NEVER: Duration = Duration::from_secs(3_600);
const SLOW: Duration = Duration::from_millis(5);

fn block_of(txs: impl IntoIterator<Item = Tx>) -> Vec<TxRef> {
    txs.into_iter().map(Arc::new).collect()
}

/// A world with `n` coins in its database, and their keys.
fn world(n: u32) -> (World, Vec<OutPointKey>) {
    let w = World::with_dbcache(16);
    let mut r = Rng::new(1529);
    let keys: Vec<_> = (0..n).map(|i| random_key(&mut r, i)).collect();
    for (i, k) in keys.iter().enumerate() {
        w.db_set(k, Some(&p2pkh(i as u64)));
    }
    (w, keys)
}

fn db_key(k: &OutPointKey) -> Vec<u8> {
    let mut buf = [0; super::super::key::DB_KEY_MAX];
    let n = k.db_key(&mut buf);
    buf[..n].to_vec()
}

#[track_caller]
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Makes the next read of `db` take longer than [`SLOW`].
fn slow_read(db: &Db) {
    db.inner().before_next_read(|| std::thread::sleep(2 * SLOW));
}

#[test]
fn the_first_slow_read_hands_out_what_the_block_still_needs() {
    let (mut w, ks) = world(5);
    w.cache.fetch(&ks[4]).unwrap().expect("in the database");
    let parent = spending(&ks[..1]);
    let own = OutPointKey::new(&OutPoint::new(parent.txid(), 0));
    let txs = block_of([parent, spending(&[own, ks[1], ks[4]]), spending(&ks[2..4])]);
    let readers = CoinReaders::with_limit(&w.db, SLOW).unwrap();
    let coins = CHAINSTATE_SCHEMA.cf("coins").unwrap();

    w.db.inner().watch_rows(coins);
    let before = w.db_reads();
    let mut overlay = BlockOverlay::new(&mut w.cache);
    let mut reads = readers.block();
    slow_read(&w.db);
    assert!(overlay.have_inputs_ahead(&txs, 0, &mut reads).unwrap());
    assert_eq!(readers.handed_out.load(Ordering::Relaxed), 1);
    let db = Arc::clone(&w.db);
    wait_until("the readers read three coins", || db.inner().reads() == before + 4);

    let mut read: Vec<_> = db.inner().take_row_reads().into_iter().map(|r| r.key).collect();
    assert_eq!(read.remove(0), db_key(&ks[0]), "V's own read");
    let mut want: Vec<_> = ks[1..4].iter().map(db_key).collect();
    read.sort();
    want.sort();
    assert_eq!(read, want, "without the block's own output and the cached coin");

    // V still reads each coin itself, and hands out one list a block.
    slow_read(&db);
    assert!(overlay.have_inputs_ahead(&txs, 2, &mut reads).unwrap());
    assert_eq!(db.inner().reads(), before + 6);
    assert_eq!(readers.handed_out.load(Ordering::Relaxed), 1);
}

#[test]
fn reads_within_the_limit_wake_no_reader() {
    let (mut w, ks) = world(3);
    let txs = block_of([spending(&ks[..1]), spending(&ks[1..])]);
    let readers = CoinReaders::with_limit(&w.db, NEVER).unwrap();
    let handed_out = Arc::clone(&readers.handed_out);
    let before = w.db_reads();
    let mut overlay = BlockOverlay::new(&mut w.cache);
    let mut reads = readers.block();
    for i in 0..txs.len() {
        assert!(overlay.have_inputs_ahead(&txs, i, &mut reads).unwrap());
    }
    drop(reads);
    drop(readers);
    drop(overlay);
    assert_eq!(w.db_reads(), before + 3, "V's own");
    assert_eq!(handed_out.load(Ordering::Relaxed), 0);
}

/// The answers are `have_inputs`' own: a missing coin, a spent one and an error of V's read.
#[test]
fn the_answers_are_have_inputs_own() {
    for limit in [Duration::ZERO, NEVER] {
        let (mut w, ks) = world(3);
        let missing = OutPointKey([9; 36]);
        let txs = block_of([spending(&ks[..1]), spending(&[ks[1], missing]), spending(&ks[2..])]);
        let readers = CoinReaders::with_limit(&w.db, limit).unwrap();
        assert!(w.cache.spend(&ks[0]).unwrap());
        let mut overlay = BlockOverlay::new(&mut w.cache);
        {
            let mut reads = readers.block();
            assert!(!overlay.have_inputs_ahead(&txs, 0, &mut reads).unwrap(), "spent");
            assert!(!overlay.have_inputs_ahead(&txs, 1, &mut reads).unwrap(), "missing");
        }
        drop(readers);
        assert!(w.db.latch().tripped_now().is_none());
        let readers = CoinReaders::with_limit(&w.db, limit).unwrap();
        w.db.inner().fail_reads(Some(ErrorKind::Io));
        assert!(overlay.have_inputs_ahead(&txs, 2, &mut readers.block()).is_err());
        assert!(w.db.latch().tripped_now().is_some(), "V's failed read trips the latch");
    }
}

#[test]
fn a_reader_s_failed_read_is_ignored() {
    let (mut w, ks) = world(2);
    let txs = block_of([spending(&ks[..1]), spending(&ks[1..])]);
    let readers = CoinReaders::with_limit(&w.db, SLOW).unwrap();
    let coins = CHAINSTATE_SCHEMA.cf("coins").unwrap();
    w.db.inner().fail_row_once(coins, &db_key(&ks[1]), ErrorKind::Io);
    let before = w.db_reads();
    slow_read(&w.db);
    let db = Arc::clone(&w.db);
    let mut overlay = BlockOverlay::new(&mut w.cache);
    let mut reads = readers.block();
    assert!(overlay.have_inputs_ahead(&txs, 0, &mut reads).unwrap());
    wait_until("a reader comes to the failing row", || db.inner().reads() == before + 2);
    drop(reads);
    drop(readers);
    assert!(!db.inner().disarm_row(), "a reader met the failure");
    assert!(db.latch().tripped_now().is_none());
    assert!(overlay.have_inputs(&txs[1]).unwrap(), "V's read works");
}

#[test]
fn the_drop_waits_for_the_read_a_reader_is_in() {
    let (mut w, ks) = world(2);
    let txs = block_of([spending(&ks[..1]), spending(&ks[1..])]);
    let readers = CoinReaders::with_limit(&w.db, SLOW).unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    let leave = Arc::new(AtomicBool::new(false));
    let (db, enters, leaves) = (Arc::clone(&w.db), Arc::clone(&entered), Arc::clone(&leave));
    w.db.inner().before_next_read(move || {
        // The read after V's is the reader's.
        db.inner().before_next_read(move || {
            enters.store(true, Ordering::Relaxed);
            wait_until("the test lets the read go on", || leaves.load(Ordering::Relaxed));
        });
        std::thread::sleep(2 * SLOW);
    });
    let mut overlay = BlockOverlay::new(&mut w.cache);
    let mut reads = readers.block();
    assert!(overlay.have_inputs_ahead(&txs, 0, &mut reads).unwrap());
    wait_until("a reader reads the second coin", || entered.load(Ordering::Relaxed));
    // The block ends without waiting for it.
    drop(reads);
    drop(overlay);
    let dropping = spawn_thread("dropping", move || drop(readers)).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(!dropping.is_finished(), "the reader is still in its read");
    leave.store(true, Ordering::Relaxed);
    dropping.join().unwrap().unwrap();
    drop(w.cache);
    assert_eq!(Arc::strong_count(&w.db), 1, "no reader holds the database");
}
