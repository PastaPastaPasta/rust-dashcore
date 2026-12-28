//! RP3a-P1's package tests: `ProcessNewPackage` over the stage-B kit's real pool and fake V. Each
//! test cites the Core v24.0.2 lines it pins (`v:` is validation.cpp, `p:` policy/packages.cpp,
//! `tm:` txmempool.cpp); the scenarios marked `rpc_packages` follow
//! test/functional/rpc_packages.py at v24.0.2 at the mempool API.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dash_consensus::TxRef;
use dash_consensus::script::ScriptFlags;
use dash_consensus::validation::{TxValidationError, TxValidationResult};
use dash_primitives::{OutPoint, TxHash, TxType};
use dashd_chainstate::chain::AdmissionFault;

use super::StatelessRecord;
use super::finalize::FEE_ESTIMATION_CALLS;
use super::package::{check_package, process_new_package};
use super::single::{fee_rate, mempool_tx, success};
use super::stage_b_tests::{
    ACCEPT_TIME, Ev, Fx, NO_LIST, SIG_TRUE, TEST_ACCEPT, TIP, out, p2sh_true, pay, signalled,
    tx_of, unlock,
};
use super::tests::outpoint;
use crate::is::IsReadFault;
use crate::options::{MemPoolLimits, MemPoolOptions};
use crate::policy::dust::get_fee;
use crate::testkit::FakeIsHooks;
use crate::types::{
    MemPoolRemovalReason, MempoolAcceptResult, MempoolAcceptResultType, PackageMempoolAcceptResult,
    PackageValidationResult, PackageValidationState,
};

const OP_TRUE: u8 = 0x51;
const OP_NOP: u8 = 0x61;
const OP_NOP1: u8 = 0xb0;

impl Fx {
    /// `ProcessNewPackage(txns, test_accept)` at [`ACCEPT_TIME`], the reply run as MP1a-4's
    /// dispatch runs it: the result and the completion's uncache list.
    fn package(
        &mut self,
        txns: &[TxRef],
        test_accept: bool,
    ) -> (PackageMempoolAcceptResult, Vec<OutPoint>) {
        self.package_with(txns, test_accept, IsReadFault::Report)
    }

    fn package_with(
        &mut self,
        txns: &[TxRef],
        test_accept: bool,
        is_reads: IsReadFault,
    ) -> (PackageMempoolAcceptResult, Vec<OutPoint>) {
        let records: Vec<StatelessRecord> = {
            let state = self.pool.pool.read();
            txns.iter().map(|tx| StatelessRecord::new(tx, state.options())).collect()
        };
        let got = Arc::new(Mutex::new(None));
        let sink = got.clone();
        let completion = process_new_package(
            &self.pool,
            &mut self.chain,
            txns,
            &records,
            ACCEPT_TIME,
            test_accept,
            is_reads,
            Box::new(move |result| *sink.lock().expect("unpoisoned") = Some(result)),
        )
        .expect("no fault");
        assert!(got.lock().expect("unpoisoned").is_none(), "the reply waits for the dispatch");
        (completion.reply)();
        let result = got.lock().expect("unpoisoned").take().expect("replied");
        (result, completion.uncache)
    }

    fn sequence(&self) -> u64 {
        self.pool.pool.read().sequence()
    }

    fn entry_sequence(&self, tx: &TxRef) -> u64 {
        self.pool.pool.read().get_iter(&tx.txid()).expect("in the pool").metadata().entry_sequence
    }
}

fn state(result: PackageValidationResult, reason: &str, debug: &str) -> PackageValidationState {
    PackageValidationState {
        result,
        reason: reason.to_owned(),
        debug_message: debug.to_owned(),
    }
}

fn policy(reason: &str) -> PackageValidationState {
    state(PackageValidationResult::Policy, reason, "")
}

fn tx_failed() -> PackageValidationState {
    state(PackageValidationResult::Tx, "transaction failed", "")
}

/// A package-wide refusal: its state, no transaction results.
fn refused(reason: PackageValidationState) -> PackageMempoolAcceptResult {
    PackageMempoolAcceptResult {
        unavailable: None,
        state: reason,
        tx_results: BTreeMap::new(),
    }
}

fn results(rows: &[(&TxRef, MempoolAcceptResult)]) -> BTreeMap<TxHash, MempoolAcceptResult> {
    rows.iter().map(|(tx, result)| (tx.txid(), result.clone())).collect()
}

/// `Success(vsize, fees, CFeeRate(modified fees, vsize), {txid})`: a transaction's own feerate.
fn own(tx: &TxRef, fees: i64, modified_fees: i64) -> MempoolAcceptResult {
    let vsize = i64::from(tx.size());
    success(vsize, fees, fee_rate(modified_fees, vsize), tx.txid())
}

/// `FeeFailure(state, effective_feerate, txids)`: no size and no fee.
fn fee_failed(
    reject: &TxValidationError,
    effective_feerate: i64,
    txids: Vec<TxHash>,
) -> MempoolAcceptResult {
    MempoolAcceptResult {
        result_type: MempoolAcceptResultType::Invalid,
        validation_result: reject.result(),
        reason: reject.reject_reason().to_owned(),
        debug_message: reject.debug_message().to_owned(),
        vsize: None,
        base_fee: None,
        effective_feerate: Some(effective_feerate),
        txids_fee_calculations: Some(txids),
    }
}

/// `Success` with the package feerate over `package` (`v:1351-1356`).
fn at_package_rate(
    tx: &TxRef,
    fees: i64,
    package: &[&TxRef],
    package_fees: i64,
) -> MempoolAcceptResult {
    let size: i64 = package.iter().map(|tx| i64::from(tx.size())).sum();
    MempoolAcceptResult {
        txids_fee_calculations: Some(package.iter().map(|tx| tx.txid()).collect()),
        ..success(i64::from(tx.size()), fees, fee_rate(package_fees, size), tx.txid())
    }
}

/// A chain of `n` spends from `from` (worth `value`), each paying 1,000 in fees.
fn chain_of(from: OutPoint, value: i64, n: usize) -> Vec<TxRef> {
    let mut txs: Vec<TxRef> = Vec::new();
    let (mut prev, mut value) = (from, value);
    for _ in 0..n {
        value -= 1_000;
        let tx = pay(&[prev], &[value]);
        prev = out(&tx, 0);
        txs.push(tx);
    }
    txs
}

/// Each of `txns` test-accepted alone, then admitted: rpc_packages' `testres_single`.
fn one_by_one(fx: &mut Fx, txns: &[TxRef]) -> Vec<MempoolAcceptResult> {
    txns.iter()
        .map(|tx| {
            let (result, _) = fx.submit(tx, TEST_ACCEPT);
            fx.accept(tx);
            result
        })
        .collect()
}

fn in_order(result: &PackageMempoolAcceptResult, txns: &[TxRef]) -> Vec<MempoolAcceptResult> {
    txns.iter().map(|tx| result.tx_results[&tx.txid()].clone()).collect()
}

/// `CheckPackage` (`p:18-66`) through `AcceptMultipleTransactions` (`v:1487`) and `AcceptPackage`
/// (`v:1575`): more than 25 transactions, more than 101 kvB for more than one transaction (one
/// alone passes on to its own size checks), a child before its parent, and two transactions
/// spending one input are `PCKG_POLICY` refusals with no transaction result and no coin read; so is
/// the same transaction twice (`v24.1.0-rc.3 p:18-70`).
#[test]
fn check_package_reasons() {
    let mut fx = Fx::new();
    let many: Vec<TxRef> = (0..26).map(|n| pay(&[outpoint(n, 0)], &[90_000])).collect();
    let big = |byte| {
        let script = vec![OP_TRUE; 60_000];
        tx_of(
            2,
            TxType::Spend,
            &[(outpoint(byte, 0), &SIG_TRUE[..], u32::MAX)],
            &[(1_000, &script)],
            0,
            vec![],
        )
    };
    let chain = chain_of(fx.fund(1), 100_000, 2);
    let coin = fx.fund(2);
    let (tx1, tx2) = (pay(&[coin], &[90_000]), pay(&[coin], &[80_000]));
    let claim = unlock(1, 5, 150, 1);
    let cases: [(Vec<TxRef>, &str); 6] = [
        (many.clone(), "package-too-many-transactions"),
        (vec![big(3), big(4)], "package-too-large"),
        (vec![chain[1].clone(), chain[0].clone()], "package-not-sorted"),
        (vec![tx1.clone(), tx1.clone()], "package-contains-duplicates"),
        (vec![claim.clone(), claim], "package-contains-duplicates"),
        (vec![tx1.clone(), tx2.clone()], "conflict-in-package"),
    ];
    for (txns, reason) in cases {
        assert_eq!(check_package(&txns), Err(reason));
        for test_accept in [true, false] {
            assert_eq!(
                fx.package(&txns, test_accept),
                (refused(policy(reason)), vec![]),
                "{reason}"
            );
        }
    }
    assert_eq!(check_package(&many[..25]), Ok(()));
    assert_eq!(check_package(&[big(3)]), Ok(()));
    assert!(fx.chain.coins.cached.is_empty());
    assert_eq!(fx.take_events(), vec![]);
}

/// `AcceptPackage`'s shape checks (`v:1577-1608`): anything but one child after some of its
/// parents is `package-not-child-with-parents`; a child input neither from a package parent nor
/// confirmed is `package-not-child-with-unconfirmed-parents`. Every child input CoinsTip had not
/// cached is listed for uncaching first, package-internal ones included (`v:1593-1597`); the
/// confirmed-input reads then stop at the first miss (`v:1601-1603`).
#[test]
fn child_with_parents_reasons() {
    let mut fx = Fx::new();
    let (a, b) = (pay(&[fx.fund(1)], &[90_000]), pay(&[fx.fund(2)], &[90_000]));
    let chain = chain_of(fx.fund(3), 100_000, 3);
    for txns in [vec![a.clone(), b.clone()], vec![a.clone()], chain.clone()] {
        assert_eq!(
            fx.package(&txns, false),
            (refused(policy("package-not-child-with-parents")), vec![])
        );
    }

    let confirmed = fx.fund(4);
    let missing = outpoint(5, 0);
    let child = pay(&[out(&a, 0), missing, confirmed], &[150_000]);
    let (result, uncache) = fx.package(&[a.clone(), child.clone()], false);
    assert_eq!(result, refused(policy("package-not-child-with-unconfirmed-parents")));
    assert_eq!(uncache, vec![out(&a, 0), missing, confirmed]);
    assert!(fx.chain.coins.cached.is_empty(), "no read past the missing input");

    let child = pay(&[out(&a, 0), confirmed, missing], &[150_000]);
    let (result, uncache) = fx.package(&[a.clone(), child], false);
    assert_eq!(result, refused(policy("package-not-child-with-unconfirmed-parents")));
    assert_eq!(uncache, vec![out(&a, 0), confirmed, missing]);
    assert!(fx.chain.coins.cached.contains(&confirmed));
    assert!(!fx.held(&a));
}

/// MN0 (1): a test accept (`PackageTestAccept`, `v:1775-1776`) of a child whose only input is its
/// parent's output, which only the package overlay holds (`PackageAddTransaction`, `v:1503`,
/// `tm:1977-1982`): each transaction is reported at its own feerate with its own txid
/// (`v:1546-1552`), the pool and CoinsTip never see the overlay, nothing is signalled, and every
/// input CoinsTip had not cached is uncached. The overlay coin is at MEMPOOL_HEIGHT, so a child's
/// one-block relative lock on it is `non-BIP68-final`, which ends the package as `PCKG_TX` with
/// only that result (`v:1498-1502`).
#[test]
fn test_accept_reads_package_parents_from_the_overlay() {
    let mut fx = Fx::new();
    let coin = fx.fund(1);
    let parent = pay(&[coin], &[90_000]);
    let child = pay(&[out(&parent, 0)], &[80_000]);
    let (alone, _) = fx.submit(&child, TEST_ACCEPT);
    assert_eq!(alone.validation_result, TxValidationResult::MissingInputs);
    fx.chain.coins.cached.clear();

    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], true);
    let want = PackageMempoolAcceptResult {
        unavailable: None,
        state: PackageValidationState::default(),
        tx_results: results(&[
            (&parent, own(&parent, 10_000, 10_000)),
            (&child, own(&child, 10_000, 10_000)),
        ]),
    };
    assert_eq!(result, want);
    assert_eq!(uncache, vec![coin, out(&parent, 0)]);
    assert!(!fx.held(&parent) && !fx.held(&child));
    assert_eq!(fx.take_events(), vec![]);
    assert!(!fx.chain.coins.cached.contains(&out(&parent, 0)));
    assert!(!fx.chain.coins.coins.contains_key(&out(&parent, 0)));

    let locked = tx_of(
        2,
        TxType::Spend,
        &[(out(&parent, 0), &SIG_TRUE[..], 1)],
        &[(80_000, &p2sh_true())],
        0,
        vec![],
    );
    let (result, _) = fx.package(&[parent.clone(), locked.clone()], true);
    assert_eq!(result.state, tx_failed());
    assert_eq!(result.tx_results.len(), 1);
    let failed = &result.tx_results[&locked.txid()];
    assert_eq!(
        (failed.validation_result, failed.reason.as_str()),
        (TxValidationResult::PrematureSpend, "non-BIP68-final")
    );
}

/// MN0 (2): a submission refused as `PCKG_TX` after its parent was admitted on its own
/// (`v:1659-1679`): the result keeps the parent's success and the child's failure, the parent
/// stays (a partial submission, signalled), and `coins_to_uncache` is Core's, in Core's order with
/// its repeats: the child's uncached inputs (`v:1593-1597`), the parent's input (its `PreChecks`),
/// then the child's package input again (its own `PreChecks`); the confirmed input was cached by
/// `AcceptPackage`'s read and is not listed twice. The dispatch uncaches them all (`v:1781-1786`).
#[test]
fn refused_submission_uncaches_cores_list() {
    let mut fx = Fx::new();
    let coin = fx.fund(1);
    let nonstandard = fx.fund_with(2, 100_000, 100, &[OP_NOP1, OP_TRUE]);
    let parent = pay(&[coin], &[90_000]);
    let child = tx_of(
        2,
        TxType::Spend,
        &[(out(&parent, 0), &SIG_TRUE[..], u32::MAX), (nonstandard, &[][..], u32::MAX)],
        &[(150_000, &p2sh_true())],
        0,
        vec![],
    );
    let sequence = fx.sequence();
    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], false);
    assert_eq!(result.state, tx_failed());
    let failed = &result.tx_results[&child.txid()];
    assert_eq!(
        (failed.validation_result, failed.reason.as_str()),
        (TxValidationResult::InputsNotStandard, "bad-txns-nonstandard-inputs")
    );
    assert_eq!(result.tx_results[&parent.txid()], own(&parent, 10_000, 10_000));
    assert_eq!(result.tx_results.len(), 2);
    assert_eq!(uncache, vec![out(&parent, 0), nonstandard, coin, out(&parent, 0)]);
    assert!(fx.held(&parent) && !fx.held(&child));
    assert_eq!(
        fx.take_events(),
        vec![Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence)]
    );
}

/// The pool usage after admitting `txs` in order (each funded by [`Fx::fund`] from `funds`), less
/// `removed` once removed.
fn usage_of(txs: &[&TxRef], removed: Option<&TxRef>, funds: &[u8]) -> usize {
    let mut fx = Fx::new();
    funds.iter().for_each(|byte| {
        fx.fund(*byte);
    });
    txs.iter().for_each(|tx| fx.accept(tx));
    if let Some(tx) = removed {
        fx.pool.pool.write().remove_recursive(tx, MemPoolRemovalReason::Manual);
    }
    fx.pool.pool.read().dynamic_memory_usage()
}

/// MN0 (3): a submission is trimmed once, at its end: a pool that has room for only one of the
/// parent and a cheaper resident entry takes the parent and its child, each on its own, and then
/// gives up the resident. Both admissions are signalled before the removal, each with its
/// sequence; the evicted entry's coin is uncached and the completion uncaches nothing.
// Core: v24.1.0-rc.3 src/validation.cpp:1766-1808
#[test]
fn package_trim_comes_after_every_admission() {
    let other = pay(&[outpoint(3, 0)], &[1_000; 40]);
    let parent = pay(&[outpoint(1, 0)], &[99_850]);
    let child = pay(&[out(&parent, 0)], &[9_850]);
    let with_other = usage_of(&[&other, &parent], None, &[1, 3]);
    let package_only = usage_of(&[&other, &parent, &child], Some(&other), &[1, 3]);
    assert!(package_only < with_other);
    let mut fx = Fx::with_options(MemPoolOptions {
        max_size_bytes: with_other as i64 - 1,
        ..MemPoolOptions::default()
    });
    fx.fund(1);
    let other_coin = fx.fund(3);
    fx.accept(&other);
    fx.take_events();
    let sequence = fx.sequence();

    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], false);
    let want = PackageMempoolAcceptResult {
        unavailable: None,
        state: PackageValidationState::default(),
        tx_results: results(&[
            (&parent, own(&parent, 150, 150)),
            (&child, own(&child, 90_000, 90_000)),
        ]),
    };
    assert_eq!(result, want);
    assert_eq!(uncache, vec![]);
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Added(child.txid(), child.instance_hash(), ACCEPT_TIME, sequence + 1),
            Ev::Removed(other.txid(), MemPoolRemovalReason::SizeLimit, sequence + 2),
        ]
    );
    assert!(fx.held(&parent) && fx.held(&child) && !fx.held(&other));
    // Each paid for itself, so the parent was signalled before the child's checks.
    assert_eq!(fx.entry_sequence(&parent), sequence);
    assert_eq!(fx.entry_sequence(&child), sequence + 1);
    assert!(!fx.chain.coins.cached.contains(&other_coin));
    let other_rate = fee_rate(60_000, i64::from(other.size()));
    assert_eq!(fx.pool.pool.read().get_min_fee(), other_rate + 1_000);
    fx.pool.pool.read().check();
}

/// m1: a submission whose own transactions the closing trim evicts. Parents `a` and `b` and the
/// child are each admitted on their own, and the trim takes `b` (the lowest descendant score)
/// with the child: both are `mempool full` and the package `PCKG_TX`, after an admission and a
/// removal signalled for each, while `a` stays admitted (a partial submission). The result is
/// invalid, so the completion uncaches all of Core's list: the child's uncached inputs, then each
/// `PreChecks`' in order (`a`, `b`, the child); the trim uncached `b`'s coin.
// Core: v24.1.0-rc.3 src/validation.cpp:1689-1693, :1804-1842
#[test]
fn package_evicted_by_its_closing_trim_is_mempool_full() {
    let a = pay(&[outpoint(1, 0)], &[50_000]);
    let b = pay(&[outpoint(2, 0)], &[99_850]);
    let child = pay(&[out(&a, 0), out(&b, 0)], &[144_850]);
    let with_b = usage_of(&[&a, &b], None, &[1, 2]);
    assert!(usage_of(&[&a, &b, &child], Some(&b), &[1, 2]) < with_b);
    let mut fx = Fx::with_options(MemPoolOptions {
        max_size_bytes: with_b as i64 - 1,
        ..MemPoolOptions::default()
    });
    let (coin_a, coin_b) = (fx.fund(1), fx.fund(2));
    let sequence = fx.sequence();

    let (result, uncache) = fx.package(&[a.clone(), b.clone(), child.clone()], false);
    let full = |tx: &TxRef| {
        let failed = &result.tx_results[&tx.txid()];
        (failed.result_type, failed.validation_result, failed.reason.clone())
    };
    let mempool_full = (
        MempoolAcceptResultType::Invalid,
        TxValidationResult::MempoolPolicy,
        "mempool full".to_owned(),
    );
    assert_eq!(result.state, tx_failed());
    assert_eq!(result.tx_results[&a.txid()], own(&a, 50_000, 50_000));
    assert_eq!((full(&b), full(&child)), (mempool_full.clone(), mempool_full));
    assert_eq!(result.tx_results.len(), 3);
    let (a0, b0) = (out(&a, 0), out(&b, 0));
    assert_eq!(uncache, vec![a0, b0, coin_a, coin_b, a0, b0]);

    let mut trimmed = [&b, &child];
    trimmed.sort_by_key(|tx| tx.txid());
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(a.txid(), a.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Added(b.txid(), b.instance_hash(), ACCEPT_TIME, sequence + 1),
            Ev::Added(child.txid(), child.instance_hash(), ACCEPT_TIME, sequence + 2),
            Ev::Removed(trimmed[0].txid(), MemPoolRemovalReason::SizeLimit, sequence + 3),
            Ev::Removed(trimmed[1].txid(), MemPoolRemovalReason::SizeLimit, sequence + 4),
        ]
    );
    assert!(fx.held(&a) && !fx.held(&b) && !fx.held(&child));
    assert!(fx.chain.coins.cached.contains(&coin_a) && !fx.chain.coins.cached.contains(&coin_b));
    let package_rate = fee_rate(5_150, i64::from(b.size() + child.size()));
    assert_eq!(fx.pool.pool.read().get_min_fee(), package_rate + 1_000);
    fx.pool.pool.read().check();
}

/// The closing trim takes a member the pool had before the package: its entry's result becomes
/// `mempool full`, though the package had already failed for its child, and the other parent stays.
// Core: v24.1.0-rc.3 src/validation.cpp:1821-1836
#[test]
fn a_member_already_in_the_pool_can_be_trimmed() {
    let a = pay(&[outpoint(1, 0)], &[99_850]);
    let b = pay(&[outpoint(2, 0)], &[50_000]);
    let child = pay(&[out(&a, 0), out(&b, 0)], &[149_850]);
    let mut fx = Fx::with_options(MemPoolOptions {
        max_size_bytes: usage_of(&[&a, &b], None, &[1, 2]) as i64 - 1,
        ..MemPoolOptions::default()
    });
    fx.fund(1);
    fx.fund(2);
    fx.accept(&a);
    fx.take_events();
    let sequence = fx.sequence();

    let (result, _) = fx.package(&[a.clone(), b.clone(), child.clone()], false);
    assert_eq!(result.state, tx_failed());
    let failed = |tx: &TxRef| {
        let failed = &result.tx_results[&tx.txid()];
        (failed.validation_result, failed.reason.as_str())
    };
    assert_eq!(failed(&a), (TxValidationResult::MempoolPolicy, "mempool full"));
    assert_eq!(failed(&child), (TxValidationResult::MempoolPolicy, "min relay fee not met"));
    assert_eq!(result.tx_results[&b.txid()], own(&b, 50_000, 50_000));
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(b.txid(), b.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Removed(a.txid(), MemPoolRemovalReason::SizeLimit, sequence + 1),
        ]
    );
    assert!(!fx.held(&a) && fx.held(&b) && !fx.held(&child));
}

/// m1: `Finalize` leaves a package submission out of fee estimation (`v:1250-1256`): with the tip
/// current, a single accept reaches `processTransaction` valid, and every member of a package
/// reaches it invalid, admitted on its own or at the package feerate, though the parent spends no
/// pool entry. A test accept reaches it not at all.
#[test]
fn package_submission_is_left_out_of_fee_estimation() {
    let (mut fx, _) = raised_minimum(MemPoolOptions::default());
    fx.chain.current_for_fee_estimation = true;
    let calls = || FEE_ESTIMATION_CALLS.take();
    calls();
    let single = pay(&[fx.fund(2)], &[90_000]);
    fx.accept(&single);
    assert_eq!(calls(), vec![(single.txid(), true)]);

    let parent = pay(&[fx.fund(1)], &[99_500]);
    let rich = pay(&[out(&parent, 0)], &[89_500]);
    let package = [parent.clone(), rich.clone()];
    assert_eq!(fx.package(&package, true).0.state, tx_failed());
    assert_eq!(calls(), vec![]);
    assert_eq!(fx.package(&package, false).0.state, PackageValidationState::default());
    assert_eq!(calls(), vec![(parent.txid(), false), (rich.txid(), false)]);

    let alone = pay(&[fx.fund(3)], &[90_000]);
    let kid = pay(&[out(&alone, 0)], &[80_000]);
    assert_eq!(
        fx.package(&[alone.clone(), kid.clone()], false).0.state,
        PackageValidationState::default()
    );
    assert_eq!(calls(), vec![(alone.txid(), false), (kid.txid(), false)]);
}

/// The accept hook: `addUnchecked`'s `processTransaction` reaches the pool's estimator, which
/// tracks a valid entry at its best height and leaves a package member untracked.
#[test]
fn accepted_entries_reach_the_estimator() {
    let (mut fx, _) = raised_minimum(MemPoolOptions::default());
    fx.chain.current_for_fee_estimation = true;
    let estimator = Arc::new(crate::fee::FeeEstimator::default());
    estimator.process_block(TIP, &[]);
    fx.pool.pool.set_fee_estimator(Some(Arc::clone(&estimator)));
    let single = pay(&[fx.fund(2)], &[90_000]);
    fx.accept(&single);
    let parent = pay(&[fx.fund(1)], &[99_500]);
    let child = pay(&[out(&parent, 0)], &[89_500]);
    assert_eq!(
        fx.package(&[parent.clone(), child.clone()], false).0.state,
        PackageValidationState::default()
    );
    assert!(estimator.remove_tx(&single.txid(), false), "tracked");
    assert!(!estimator.remove_tx(&parent.txid(), false), "a package member is not");
    assert!(!estimator.remove_tx(&child.txid(), false));
}

/// A pool of `options` whose rolling minimum is a trimmed 1,000-duff 85-byte spend's feerate plus
/// the incremental relay feerate (`tm:2089-2125`), with no entry left.
fn raised_minimum(options: MemPoolOptions) -> (Fx, i64) {
    let mut fx = Fx::with_options(options);
    let seed = pay(&[fx.fund(9)], &[99_000]);
    fx.accept(&seed);
    {
        let mut state = fx.pool.pool.write();
        state.trim_to_size(0);
        state.take_pending_events();
    }
    fx.take_events();
    let minimum = fee_rate(1_000, 85) + 1_000;
    assert_eq!(fx.pool.pool.read().get_min_fee(), minimum);
    (fx, minimum)
}

/// `CheckFeeRate`'s refusal of `fees` under the pool's minimum of `least`.
fn below_minimum(fees: i64, least: i64) -> TxValidationError {
    TxValidationError::new(TxValidationResult::Reconsiderable, "mempool min fee not met")
        .with_debug(format!("{fees} < {least}"))
}

/// `package` refused together for `fees` under `minimum`: its last transaction has the refusal,
/// at the feerate and with the txids of them all.
// Core: v24.1.0-rc.3 src/validation.cpp:1575-1580
fn package_below_minimum(
    package: &[&TxRef],
    fees: i64,
    minimum: i64,
) -> PackageMempoolAcceptResult {
    let size: u32 = package.iter().map(|tx| tx.size()).sum();
    let last = package.last().expect("not empty");
    let failed = fee_failed(
        &below_minimum(fees, get_fee(minimum, size)),
        fee_rate(fees, size.into()),
        package.iter().map(|tx| tx.txid()).collect(),
    );
    PackageMempoolAcceptResult {
        unavailable: None,
        state: tx_failed(),
        tx_results: results(&[(last, failed)]),
    }
}

/// A transaction left alone after the others went in is tried once more on its own, so its
/// refusal is at its own feerate and its input is listed for uncaching once more.
// Core: v24.1.0-rc.3 src/validation.cpp:1644-1670, :1799-1800
#[test]
fn a_lone_remaining_transaction_is_tried_again_on_its_own() {
    let (mut fx, minimum) = raised_minimum(MemPoolOptions::default());
    let coin = fx.fund(1);
    let parent = pay(&[coin], &[90_000]);
    let child = pay(&[out(&parent, 0)], &[89_500]);
    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], false);
    let refusal = below_minimum(500, get_fee(minimum, 85));
    let want = PackageMempoolAcceptResult {
        unavailable: None,
        state: tx_failed(),
        tx_results: results(&[
            (&parent, own(&parent, 10_000, 10_000)),
            (&child, fee_failed(&refusal, 5_882, vec![child.txid()])),
        ]),
    };
    assert_eq!(result, want);
    let input = out(&parent, 0);
    assert_eq!(uncache, vec![input, coin, input, input]);
    assert!(fx.held(&parent) && !fx.held(&child));
}

/// CPFP (`v:1062-1076`, `:1506-1518`): a parent above the relay floor but below the pool's
/// minimum is refused alone (`mempool min fee not met`). A test accept checks each transaction at
/// its own feerate, so the parent ends it; a submission skips the per-transaction minimum under
/// `package_feerates` and checks the package's: with a child paying too little the package fails
/// with the parent's own refusal and the child's at the package feerate, and one paying enough
/// carries the parent in, both reporting the package feerate over both txids.
#[test]
fn cpfp_by_package_feerate() {
    let (mut fx, minimum) = raised_minimum(MemPoolOptions::default());
    let parent = pay(&[fx.fund(1)], &[99_500]);
    assert!(get_fee(1_000, 85) < 500 && 500 < get_fee(minimum, 85));
    let poor = pay(&[out(&parent, 0)], &[99_100]);
    let rich = pay(&[out(&parent, 0)], &[89_500]);

    let (result, _) = fx.package(&[parent.clone(), rich.clone()], true);
    assert_eq!(result.state, tx_failed());
    let failed = &result.tx_results[&parent.txid()];
    assert_eq!(failed.reason, "mempool min fee not met");
    assert_eq!((failed.effective_feerate, &failed.txids_fee_calculations), (None, &None));
    assert_eq!(result.tx_results.len(), 1);

    assert!(900 < get_fee(minimum, 170));
    let (result, _) = fx.package(&[parent.clone(), poor.clone()], false);
    let alone = fee_failed(&below_minimum(500, get_fee(minimum, 85)), 5_882, vec![parent.txid()]);
    let want = package_below_minimum(&[&parent, &poor], 900, minimum);
    assert_eq!(result.tx_results[&poor.txid()].effective_feerate, Some(5_294), "of both");
    assert_eq!(result.state, want.state);
    assert_eq!(result.tx_results[&parent.txid()], alone);
    assert_eq!(result.tx_results[&poor.txid()], want.tx_results[&poor.txid()]);
    assert_eq!(result.tx_results.len(), 2);
    assert!(!fx.held(&parent));
    assert_eq!(fx.take_events(), vec![]);

    let sequence = fx.sequence();
    let (result, uncache) = fx.package(&[parent.clone(), rich.clone()], false);
    let package = [&parent, &rich];
    let want = PackageMempoolAcceptResult {
        unavailable: None,
        state: PackageValidationState::default(),
        tx_results: results(&[
            (&parent, at_package_rate(&parent, 500, &package, 10_500)),
            (&rich, at_package_rate(&rich, 10_000, &package, 10_500)),
        ]),
    };
    assert_eq!(result, want);
    assert_eq!(uncache, vec![]);
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Added(rich.txid(), rich.instance_hash(), ACCEPT_TIME, sequence + 1),
        ]
    );
    // They went in together: both were checked before the first one was signalled.
    assert_eq!([&parent, &rich].map(|tx| fx.entry_sequence(tx)), [sequence; 2]);
    fx.pool.pool.read().check();
}

/// `PackageMempoolChecks` (`v:1141-1157`, `CheckPackageLimits` `tm:205-232`): limits each
/// transaction meets alone, the package together exceeds; the debug message is CheckPackageLimits'
/// error, "possibly" prefixed past the parent count.
#[test]
fn package_mempool_limits() {
    let limited = |limits: MemPoolLimits| {
        let mut fx = Fx::with_options(MemPoolOptions {
            limits,
            ..MemPoolOptions::default()
        });
        let grandparent = pay(&[fx.fund(1)], &[90_000]);
        fx.accept(&grandparent);
        let parent = pay(&[out(&grandparent, 0)], &[80_000]);
        let child = pay(&[out(&parent, 0)], &[70_000]);
        let (alone, _) = fx.submit(&parent, TEST_ACCEPT);
        assert_eq!(alone.result_type, MempoolAcceptResultType::Valid, "{alone:?}");
        (fx.package(&[parent, child], true).0, grandparent)
    };
    let (result, _) = limited(MemPoolLimits {
        ancestor_count: 2,
        ..MemPoolLimits::default()
    });
    let debug = "too many unconfirmed parents [limit: 2]";
    assert_eq!(
        result,
        refused(state(PackageValidationResult::Policy, "package-mempool-limits", debug))
    );
    let (result, grandparent) = limited(MemPoolLimits {
        descendant_count: 2,
        ..MemPoolLimits::default()
    });
    let debug = format!("possibly too many descendants for tx {} [limit: 2]", grandparent.txid());
    assert_eq!(
        result,
        refused(state(PackageValidationResult::Policy, "package-mempool-limits", &debug))
    );
}

/// The package's own size counts each transaction's signature operations: two bare multisig
/// payments of 400, far smaller serialized, meet a limit of 799 alone but not together.
// Core: v24.1.0-rc.3 src/validation.cpp:1547-1548, :1579-1581
#[test]
fn package_size_limit_counts_signature_operations() {
    let key = [&[0x21, 0x02][..], &[7; 32]].concat();
    let script = [&[OP_TRUE][..], &key, &[OP_TRUE, 0xae]].concat();
    for (limit, fits) in [(799, false), (800, true)] {
        let mut fx = Fx::with_options(MemPoolOptions {
            permit_bare_multisig: true,
            limits: MemPoolLimits {
                ancestor_size_vbytes: limit,
                ..MemPoolLimits::default()
            },
            ..MemPoolOptions::default()
        });
        let txns = [1, 2].map(|byte| {
            let input = (fx.fund(byte), &SIG_TRUE[..], u32::MAX);
            tx_of(2, TxType::Spend, &[input], &[(90_000, &script)], 0, vec![])
        });
        assert!(txns.iter().map(|tx| tx.size()).sum::<u32>() < 400);
        for tx in &txns {
            assert_eq!(fx.submit(tx, TEST_ACCEPT).0.vsize, Some(400));
        }
        let debug = "package size 800 exceeds ancestor size limit [limit: 799]";
        let want = if fits {
            PackageValidationState::default()
        } else {
            state(PackageValidationResult::Policy, "package-mempool-limits", debug)
        };
        assert_eq!(fx.package(&txns, true).0.state, want);
    }
}

/// `GetTxSize()` is an `int32_t`: three signature operations at this `-bytespersigop` wrap to 704
/// in each entry, before the package adds them up; the pool's own sums take the same size.
// Core: v24.1.0-rc.3 src/kernel/mempool_entry.h:146-149
#[test]
fn a_wrapped_entry_size_is_what_the_package_adds_up() {
    let mut fx = Fx::with_options(MemPoolOptions {
        bytes_per_sigop: 1_431_656_000,
        ..MemPoolOptions::default()
    });
    let script = [&[0x76, 0xa9, 0x14][..], &[5; 20], &[0x88, 0xac]].concat();
    let txns = [1, 2].map(|byte| {
        let input = (fx.fund(byte), &SIG_TRUE[..], u32::MAX);
        tx_of(2, TxType::Spend, &[input], &[(30_000, &script[..]); 3], 0, vec![])
    });
    let (result, _) = fx.package(&txns, true);
    assert_eq!(result.state, PackageValidationState::default());
    for tx in &txns {
        assert_eq!(result.tx_results[&tx.txid()].vsize, Some(704));
        fx.accept(tx);
    }
    let state = fx.pool.pool.read();
    state.check();
    assert_eq!(state.total_vsize(), 1_408);
    assert_eq!(state.get_iter(&txns[0].txid()).unwrap().descendants().size, 704);
}

/// The transactions tried together are over a limit of their own: the package is refused for it,
/// and each keeps the refusal it got alone.
// Core: v24.1.0-rc.3 src/validation.cpp:1579-1581, :1799-1840
#[test]
fn a_limit_met_together_leaves_each_its_own_refusal() {
    let (mut fx, minimum) = raised_minimum(MemPoolOptions {
        limits: MemPoolLimits {
            ancestor_count: 1,
            ..MemPoolLimits::default()
        },
        ..MemPoolOptions::default()
    });
    let parent = pay(&[fx.fund(1)], &[99_500]);
    let child = pay(&[out(&parent, 0)], &[80_000]);
    let (result, _) = fx.package(&[parent.clone(), child.clone()], false);
    let debug = "package count 2 exceeds ancestor count limit [limit: 1]";
    assert_eq!(
        result.state,
        state(PackageValidationResult::Policy, "package-mempool-limits", debug)
    );
    let alone = fee_failed(&below_minimum(500, get_fee(minimum, 85)), 5_882, vec![parent.txid()]);
    assert_eq!(result.tx_results[&parent.txid()], alone);
    let missing = &result.tx_results[&child.txid()];
    assert_eq!(missing.validation_result, TxValidationResult::MissingInputs);
    assert_eq!(result.tx_results.len(), 2);
    assert!(!fx.held(&parent) && !fx.held(&child));
}

/// `CheckPackageWithAssetUnlocks` (`v:1468-1480`): two unlocks of one index; and
/// `CheckPackageAssetUnlockEvictions` (`v:1159-1184`): a package transaction that is, or spends,
/// a descendant of another claimant of a package unlock's index, in a test accept and (before any
/// parent is admitted alone, `v:1612-1614`) a submission. An unrelated package with the fresher
/// unlock is not refused for it.
#[test]
fn asset_unlock_conflicting_package() {
    let mut fx = Fx::new();
    let reason = "assetunlock-conflicting-package";
    let duplicate = [unlock(1, 5, 150, 1), unlock(1, 5, 151, 2)];
    for test_accept in [true, false] {
        assert_eq!(fx.package(&duplicate, test_accept), (refused(policy(reason)), vec![]));
    }

    let held = unlock(1, 7, 150, 1);
    fx.accept(&held);
    let child = pay(&[out(&held, 0)], &[9_000]);
    fx.accept(&child);
    fx.take_events();
    let fresher = unlock(1, 7, 151, 2);
    let spender = pay(&[out(&child, 0)], &[8_000]);
    assert_eq!(fx.package(&[fresher.clone(), spender], true).0, refused(policy(reason)));
    let both = pay(&[out(&child, 0), out(&fresher, 0)], &[17_000]);
    let (result, uncache) = fx.package(&[child.clone(), fresher.clone(), both], false);
    assert_eq!(result, refused(policy(reason)));
    assert_eq!(uncache, vec![out(&child, 0), out(&fresher, 0)]);
    assert!(fx.held(&held) && fx.held(&child) && !fx.held(&fresher));
    assert_eq!(fx.take_events(), vec![]);

    let unrelated = pay(&[fx.fund(1)], &[90_000]);
    let (result, _) = fx.package(&[fresher.clone(), unrelated], true);
    assert_eq!(result.state, PackageValidationState::default());
    assert_eq!(result.tx_results.len(), 2);
}

/// rpc_packages `test_independent` (`v:1498-1502`, `:1532-1538`): independent transactions get
/// the results they get alone, in any order; a missing input ends the test accept with only that
/// result; a script failure comes after every `PreChecks`, so the others are reported in full.
#[test]
fn rpc_packages_independent() {
    let mut fx = Fx::new();
    let txns: Vec<TxRef> = (1..=3).map(|byte| pay(&[fx.fund(byte)], &[90_000])).collect();
    let alone: Vec<_> = txns.iter().map(|tx| fx.submit(tx, TEST_ACCEPT).0).collect();
    let (result, _) = fx.package(&txns, true);
    assert_eq!(result.state, PackageValidationState::default());
    assert_eq!(in_order(&result, &txns), alone);
    let reversed: Vec<TxRef> = txns.iter().rev().cloned().collect();
    assert_eq!(fx.package(&reversed, true).0, result);

    let garbage = pay(&[outpoint(0x77, 5)], &[1_000]);
    let (result, _) = fx.package(&[txns.clone(), vec![garbage.clone()]].concat(), true);
    assert_eq!(result.state, tx_failed());
    assert_eq!(result.tx_results.len(), 1);
    assert_eq!(
        result.tx_results[&garbage.txid()].validation_result,
        TxValidationResult::MissingInputs
    );

    let coin = fx.fund(4);
    let bad_sig = tx_of(
        2,
        TxType::Spend,
        &[(coin, &[0x01, 0x52][..], u32::MAX)],
        &[(90_000, &p2sh_true())],
        0,
        vec![],
    );
    let (bad_alone, _) = fx.submit(&bad_sig, TEST_ACCEPT);
    assert!(bad_alone.reason.starts_with("mandatory-script-verify-flag-failed"), "{bad_alone:?}");
    let all = [txns.clone(), vec![bad_sig.clone()]].concat();
    let (result, _) = fx.package(&all, true);
    assert_eq!(result.state, tx_failed());
    assert_eq!(in_order(&result, &all), [alone, vec![bad_alone]].concat());
    assert!(txns.iter().all(|tx| !fx.held(tx)));
}

/// rpc_packages `test_chain`: a chain of 25 reversed is `package-not-sorted`; in order its test
/// accept equals each transaction's test accept before its own admission.
#[test]
fn rpc_packages_chain() {
    let mut fx = Fx::new();
    let chain = chain_of(fx.fund(1), 100_000, 25);
    let reversed: Vec<TxRef> = chain.iter().rev().cloned().collect();
    assert_eq!(fx.package(&reversed, true).0, refused(policy("package-not-sorted")));
    let (result, _) = fx.package(&chain, true);
    assert_eq!(result.state, PackageValidationState::default());
    assert_eq!(in_order(&result, &chain), one_by_one(&mut fx, &chain));
}

/// rpc_packages `test_multiple_children`: a parent and its two children, in either order of the
/// children, each child refused alone.
#[test]
fn rpc_packages_multiple_children() {
    let mut fx = Fx::new();
    let parent = pay(&[fx.fund(1)], &[45_000, 45_000]);
    let a = pay(&[out(&parent, 0)], &[40_000]);
    let b = pay(&[out(&parent, 1)], &[40_000]);
    for child in [&a, &b] {
        assert_ne!(fx.submit(child, TEST_ACCEPT).0.result_type, MempoolAcceptResultType::Valid);
    }
    let ab = [parent.clone(), a.clone(), b.clone()];
    let (result, _) = fx.package(&ab, true);
    let (ba, _) = fx.package(&[parent.clone(), b.clone(), a.clone()], true);
    assert_eq!(result, ba);
    assert!(result.tx_results.values().all(|r| r.result_type == MempoolAcceptResultType::Valid));
    assert_eq!(in_order(&result, &ab), one_by_one(&mut fx, &ab));
}

/// rpc_packages `test_multiple_parents`: 2, 10 and 24 parents of one child, in any parent order.
#[test]
fn rpc_packages_multiple_parents() {
    for n in [2, 10, 24] {
        let mut fx = Fx::new();
        let parents: Vec<TxRef> = (1..=n).map(|byte| pay(&[fx.fund(byte)], &[90_000])).collect();
        let inputs: Vec<OutPoint> = parents.iter().map(|tx| out(tx, 0)).collect();
        let child = pay(&inputs, &[90_000 * i64::from(n) - 10_000]);
        let package = [parents.clone(), vec![child.clone()]].concat();
        let (result, _) = fx.package(&package, true);
        let shuffled = [parents.iter().rev().cloned().collect(), vec![child.clone()]].concat();
        assert_eq!(fx.package(&shuffled, true).0, result);
        assert!(
            result.tx_results.values().all(|r| r.result_type == MempoolAcceptResultType::Valid)
        );
        assert_eq!(in_order(&result, &package), one_by_one(&mut fx, &package));
    }
}

/// rpc_packages `test_conflicting`: the same transaction twice, or two spends of one coin, each
/// valid alone.
#[test]
fn rpc_packages_conflicting() {
    let mut fx = Fx::new();
    let coin = fx.fund(1);
    let (tx1, tx2) = (pay(&[coin], &[90_000]), pay(&[coin], &[80_000]));
    for tx in [&tx1, &tx2] {
        assert_eq!(fx.submit(tx, TEST_ACCEPT).0.result_type, MempoolAcceptResultType::Valid);
    }
    for (package, reason) in [
        ([tx1.clone(), tx1.clone()], "package-contains-duplicates"),
        ([tx1.clone(), tx2.clone()], "conflict-in-package"),
    ] {
        assert_eq!(fx.package(&package, true).0, refused(policy(reason)));
    }
}

/// rpc_packages `test_submit_child_with_parents`: 1, 2 and 24 parents paying their own way, with
/// and without some already in the pool. Each new transaction is admitted on its own
/// (`v:1652-1658`) at its own feerate, signalled in package order; a held parent is its entry
/// (`MempoolTx`, `v:1648-1650`). The test accept and the pool's entries agree on size and fees.
#[test]
fn rpc_packages_submit_child_with_parents() {
    for (n, partial) in [(1, false), (1, true), (2, false), (2, true), (24, false), (24, true)] {
        let mut fx = Fx::new();
        let parents: Vec<TxRef> = (1..=n).map(|byte| pay(&[fx.fund(byte)], &[90_000])).collect();
        let presubmitted: Vec<&TxRef> = parents.iter().step_by(2).filter(|_| partial).collect();
        presubmitted.iter().for_each(|tx| fx.accept(tx));
        fx.take_events();
        let inputs: Vec<OutPoint> = parents.iter().map(|tx| out(tx, 0)).collect();
        let child = pay(&inputs, &[90_000 * i64::from(n) - 10_000]);
        let package = [parents.clone(), vec![child.clone()]].concat();
        let (tested, _) = fx.package(&package, true);
        let sequence = fx.sequence();

        let (result, uncache) = fx.package(&package, false);
        assert_eq!(result.state, PackageValidationState::default());
        assert_eq!(uncache, vec![]);
        let mut events = Vec::new();
        for tx in &package {
            let got = &result.tx_results[&tx.txid()];
            if presubmitted.iter().any(|held| held.txid() == tx.txid()) {
                assert_eq!(*got, mempool_tx(i64::from(tx.size()), 10_000));
            } else {
                assert_eq!(*got, own(tx, 10_000, 10_000));
                let s = sequence + events.len() as u64;
                events.push(Ev::Added(tx.txid(), tx.instance_hash(), ACCEPT_TIME, s));
            }
            let state = fx.pool.pool.read();
            let entry = state.get_iter(&tx.txid()).expect("held");
            assert_eq!(
                (got.vsize, got.base_fee),
                (Some(entry.vsize() as i64), Some(entry.metadata().fee))
            );
            if let Some(t) = tested
                .tx_results
                .get(&tx.txid())
                .filter(|t| t.result_type == MempoolAcceptResultType::Valid)
            {
                assert_eq!((got.vsize, got.base_fee), (t.vsize, t.base_fee));
            }
        }
        assert_eq!(result.tx_results.len(), package.len());
        assert_eq!(fx.take_events(), events, "{n} parents, partial {partial}");
    }
}

/// rpc_packages `test_submit_package_with_modified_fees`: a zero-fee parent prioritised to pay
/// its way and one at the relay feerate are each admitted alone, so each effective feerate covers
/// only its own transaction (`ApplyDelta`, `v:1039-1040`).
#[test]
fn rpc_packages_modified_fees() {
    let mut fx = Fx::new();
    let rich = pay(&[fx.fund(1)], &[100_000]);
    let relay_fee = get_fee(1_000, 85);
    let poor = pay(&[fx.fund(2)], &[100_000 - relay_fee]);
    fx.pool.pool.write().prioritise_transaction(rich.txid(), 10_000);
    let child = pay(&[out(&rich, 0), out(&poor, 0)], &[200_000 - relay_fee - 10_000]);
    let (result, _) = fx.package(&[rich.clone(), poor.clone(), child.clone()], false);
    let want = PackageMempoolAcceptResult {
        unavailable: None,
        state: PackageValidationState::default(),
        tx_results: results(&[
            (&rich, own(&rich, 0, 10_000)),
            (&poor, own(&poor, relay_fee, relay_fee)),
            (&child, own(&child, 10_000, 10_000)),
        ]),
    };
    assert_eq!(result, want);
}

/// MN0 (4): a `PCKG_MEMPOOL_ERROR` result is invalid, so its coins are uncached
/// (`v:1781-1786`). A child whose non-push scriptSig passes the policy flags but not the tip's
/// block flags reaches "BUG! PolicyScriptChecks succeeded but ConsensusScriptChecks failed"
/// (`v:1305-1314`): its failure is recorded, and, as in Core, its submission carries on, so it is
/// held and signalled while its result stays the failure.
#[test]
fn mempool_error_uncaches() {
    let (mut fx, _) = raised_minimum(MemPoolOptions {
        require_standard: false,
        ..MemPoolOptions::default()
    });
    let coin = fx.fund(1);
    fx.chain.block_flags = ScriptFlags::MANDATORY_V24_0.union(ScriptFlags::SIGPUSHONLY);
    let bare = [OP_TRUE];
    let ins = |prevout, sig: &'static [u8]| [(prevout, sig, u32::MAX)];
    let parent =
        tx_of(2, TxType::Spend, &ins(coin, &SIG_TRUE), &[(49_750, &bare[..]); 2], 0, vec![]);
    let child = tx_of(
        2,
        TxType::Spend,
        &ins(out(&parent, 0), &[OP_NOP]),
        &[(19_875, &bare[..]); 2],
        0,
        vec![],
    );
    let sequence = fx.sequence();
    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], false);
    let what = format!(
        "BUG! PolicyScriptChecks succeeded but ConsensusScriptChecks failed: {}",
        child.txid()
    );
    assert_eq!(result.state, state(PackageValidationResult::MempoolError, &what, ""));
    let failed = &result.tx_results[&child.txid()];
    assert_eq!(failed.result_type, MempoolAcceptResultType::Invalid);
    assert!(failed.reason.starts_with("mandatory-script-verify-flag-failed"), "{failed:?}");
    assert_eq!(result.tx_results[&parent.txid()].result_type, MempoolAcceptResultType::Valid);
    assert_eq!(uncache, vec![out(&parent, 0), coin, out(&parent, 0), out(&parent, 0)]);
    assert!(fx.held(&parent) && fx.held(&child));
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Added(child.txid(), child.instance_hash(), ACCEPT_TIME, sequence + 1),
        ]
    );
}

/// `AcceptPackage`'s held-transaction branch (`v:1641-1650`): a fresher instance of a held
/// stable-txid unlock is refreshed in place (`TryAssetUnlockRefresh`) and final, its child then
/// admitted alone; a stale instance is a final failure (`PCKG_TX`), and the child is still
/// admitted alone, so the package is partly submitted.
#[test]
fn accept_package_refreshes_a_held_unlock() {
    let mut fx = Fx::new();
    let held = unlock(2, 7, 160, 1);
    fx.accept(&held);
    fx.take_events();
    let child = pay(&[out(&held, 0)], &[9_000]);
    let fresher = unlock(2, 7, 170, 2);
    assert_eq!(fresher.txid(), held.txid());
    let (vsize, fee, own_sequence) = {
        let state = fx.pool.pool.read();
        let entry = state.get_iter(&held.txid()).expect("held");
        (entry.vsize() as i64, entry.metadata().fee, entry.metadata().entry_sequence)
    };
    let sequence = fx.sequence();
    assert_ne!(own_sequence, sequence);
    let (result, _) = fx.package(&[fresher.clone(), child.clone()], false);
    let refreshed_sequence = {
        let state = fx.pool.pool.read();
        state.get_iter(&held.txid()).expect("held").metadata().entry_sequence
    };
    assert_eq!(refreshed_sequence, own_sequence, "a refresh keeps the entry's number");
    assert_eq!(result.state, PackageValidationState::default());
    let refreshed = &result.tx_results[&held.txid()];
    assert_eq!((refreshed.vsize, refreshed.base_fee), (Some(vsize), Some(fee)));
    assert_eq!(result.tx_results[&child.txid()], own(&child, 1_000, 1_000));
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(held.txid(), fresher.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Added(child.txid(), child.instance_hash(), ACCEPT_TIME, sequence + 1),
        ]
    );

    let mut fx = Fx::new();
    fx.accept(&held);
    let stale = unlock(2, 7, 155, 3);
    let (result, _) = fx.package(&[stale, child.clone()], false);
    assert_eq!(result.state, tx_failed());
    assert_eq!(result.tx_results[&held.txid()].reason, "assetunlock-stale-instance");
    assert_eq!(result.tx_results[&child.txid()].result_type, MempoolAcceptResultType::Valid);
    assert!(fx.held(&child));
}

/// dashpay/dash#8098: a missing MNHF row in a package is `EvoDbMissingStateError` leaving
/// `ProcessNewPackage`, under `test_accept` (testmempoolaccept) and in a submission
/// (submitpackage) alike: the result carries only its text, and nothing is uncached, admitted,
/// marked or signalled.
// Core: validation.cpp:1022, :1114, :1772-1788 at v24.0.3
#[test]
fn a_missing_mnhf_row_in_a_package_answers_unavailable_and_uncaches_nothing() {
    let what = "MNHF signals unavailable for block 00ab";
    for test_accept in [true, false] {
        let mut fx = Fx::new();
        let coin = fx.fund(1);
        let parent = pay(&[coin], &[90_000]);
        let child = pay(&[out(&parent, 0)], &[80_000]);
        fx.chain.rules_fault = Some(AdmissionFault::Unavailable(what.into()));
        let (result, uncache) = fx.package(&[parent.clone(), child.clone()], test_accept);
        let want = PackageMempoolAcceptResult {
            unavailable: Some(what.into()),
            ..PackageMempoolAcceptResult::default()
        };
        assert_eq!(result, want, "test_accept {test_accept}");
        assert!(uncache.is_empty(), "test_accept {test_accept}: {uncache:?}");
        assert!(!fx.held(&parent) && !fx.held(&child), "test_accept {test_accept}");
        assert_eq!(fx.take_events(), vec![], "test_accept {test_accept}");
    }
}

/// dashpay/dash#8098: on the submission path a parent is admitted before its child's PreChecks
/// meets a missing MNHF row, at either of its two reads: the parent stays held with its event,
/// the result carries only the text, and nothing is uncached.
// Core: validation.cpp:1022, :1114, :1772-1788 at v24.0.3
#[test]
fn a_parent_admitted_before_its_childs_missing_mnhf_row_stays_held() {
    let what = "MNHF signals unavailable for block 00ab";
    let mut fx = Fx::new();
    let coin = fx.fund(1);
    let parent = pay(&[coin], &[90_000]);
    let child = pay(&[out(&parent, 0)], &[80_000]);
    fx.chain.rules_fault = Some(AdmissionFault::Unavailable(what.into()));
    fx.chain.faults_from = 1;
    let sequence = fx.sequence();
    let (result, uncache) = fx.package(&[parent.clone(), child.clone()], false);
    let want = PackageMempoolAcceptResult {
        unavailable: Some(what.into()),
        ..PackageMempoolAcceptResult::default()
    };
    assert_eq!(result, want);
    assert!(uncache.is_empty(), "{uncache:?}");
    assert!(fx.held(&parent) && !fx.held(&child));
    assert_eq!(
        fx.take_events(),
        vec![Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence)]
    );
}

/// The parent admitted before such a stop is still trimmed: nothing else would do it.
// Core: v24.1.0-rc.3 src/validation.cpp:1906-1918
#[test]
fn a_package_that_stops_midway_is_trimmed() {
    let parent = pay(&[outpoint(1, 0)], &[90_000]);
    let child = pay(&[out(&parent, 0)], &[80_000]);
    let mut fx = Fx::with_options(MemPoolOptions {
        max_size_bytes: usage_of(&[&parent], None, &[1]) as i64 - 1,
        ..MemPoolOptions::default()
    });
    fx.fund(1);
    fx.chain.rules_fault = Some(AdmissionFault::Unavailable("no row".into()));
    fx.chain.faults_from = 1;
    let sequence = fx.sequence();
    let (result, _) = fx.package(&[parent.clone(), child], false);
    assert_eq!(result.unavailable.as_deref(), Some("no row"));
    assert!(!fx.held(&parent));
    assert_eq!(
        fx.take_events(),
        vec![
            Ev::Added(parent.txid(), parent.instance_hash(), ACCEPT_TIME, sequence),
            Ev::Removed(parent.txid(), MemPoolRemovalReason::SizeLimit, sequence + 1),
        ]
    );
}

/// A masternode list this node does not have ends a package in `evo-local-unavailable`
/// (`PCKG_MEMPOOL_ERROR`), tested or submitted: no transaction results, what it admitted before is
/// trimmed, and the coins it read are uncached.
// Core: v24.1.0-rc.3 src/validation.cpp:1887-1931
#[test]
fn a_missing_list_in_a_package_is_an_error_without_results() {
    let error =
        || refused(state(PackageValidationResult::MempoolError, "evo-local-unavailable", NO_LIST));
    let parent = pay(&[outpoint(1, 0)], &[90_000]);
    let child = pay(&[out(&parent, 0)], &[80_000]);
    let package = [parent.clone(), child.clone()];
    let room = usage_of(&[&parent], None, &[1]) as i64;
    for (first, test_accept, max_size_bytes, kept) in [
        (true, true, room, false),
        (true, false, room, false),
        (false, false, room, true),
        (false, false, room - 1, false),
    ] {
        let mut fx = Fx::with_options(MemPoolOptions {
            max_size_bytes,
            ..MemPoolOptions::default()
        });
        let coin = fx.fund(1);
        fx.chain.no_list_for.insert(
            if first {
                &parent
            } else {
                &child
            }
            .txid(),
        );
        let (result, uncache) = fx.package(&package, test_accept);
        assert_eq!(result, error(), "{first} {test_accept} {max_size_bytes}");
        let read = match (first, test_accept) {
            (true, true) => vec![coin],
            (true, false) => vec![out(&parent, 0), coin],
            (false, _) => vec![out(&parent, 0), coin, out(&parent, 0)],
        };
        assert_eq!(uncache, read, "{first} {test_accept} {max_size_bytes}");
        assert_eq!(fx.held(&parent), kept, "{first} {test_accept} {max_size_bytes}");
        assert!(!fx.held(&child));
    }
}

/// BL-1026: a failed InstantSend evidence read in a package is Core's `dbwrapper_error` out of
/// `ProcessNewPackage` for a caller that catches it, whether a transaction's own read meets it (the
/// parent's, in a test accept or a submission) or the package feerate's (the child's, which its
/// own attempt left at its missing inputs): the result carries only its `what`, nothing is admitted
/// and nothing uncached. Reported instead, it answers no evidence.
// Core: v24.0.6 src/validation.cpp:1080, :1533; src/dbwrapper.cpp:261-269
#[test]
fn a_failed_evidence_read_in_a_package_throws_only_to_a_caller_that_catches_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::testkit::FakeIsHooks;

    let what = "Fatal LevelDB error: injected";
    let zero_relay = MemPoolOptions {
        min_relay_feerate: 0,
        ..MemPoolOptions::default()
    };
    for on_child in [false, true] {
        let (mut fx, _) = raised_minimum(zero_relay);
        let parent = pay(&[fx.fund(1)], &[100_000]);
        let child = pay(&[out(&parent, 0)], &[98_500]);
        let failing = if on_child {
            &child
        } else {
            &parent
        };
        let reported = Arc::new(AtomicUsize::new(0));
        fx.pool.pool.set_is_hooks(Arc::new(FakeIsHooks {
            enabled: true,
            failing_evidence: [(failing.txid(), what.to_owned())].into(),
            reported: Arc::clone(&reported),
            ..FakeIsHooks::default()
        }));
        let txns = [parent.clone(), child.clone()];
        let modes: &[bool] = if on_child {
            &[false]
        } else {
            &[true, false]
        };
        for &test_accept in modes {
            let (result, uncache) = fx.package_with(&txns, test_accept, IsReadFault::Throw);
            let want = PackageMempoolAcceptResult {
                unavailable: Some(what.into()),
                ..PackageMempoolAcceptResult::default()
            };
            assert_eq!(result, want, "child {on_child}, test_accept {test_accept}");
            assert!(uncache.is_empty(), "child {on_child}: {uncache:?}");
            assert!(!fx.held(&parent) && !fx.held(&child), "child {on_child}");
            assert_eq!(fx.take_events(), vec![], "child {on_child}");
        }
        assert_eq!(reported.load(Ordering::SeqCst), 0, "child {on_child}");
        let (result, _) = fx.package(&txns, false);
        assert_eq!(result.unavailable, None, "child {on_child}");
        assert!(!fx.held(&parent) && !fx.held(&child), "no evidence: {result:?}");
        // The parent's read is made alone and again at the package feerate; the child's only there.
        let reads = if on_child {
            1
        } else {
            2
        };
        assert_eq!(reported.load(Ordering::SeqCst), reads, "child {on_child}");
    }
}

/// V5-13 (`v24.0.5 src/validation.cpp:1526-1541`; there is no Core test vector for this): when
/// `accept_multiple_transactions`'s package feerate fails the rolling minimum, transactions with
/// InstantSend evidence are excluded from the re-check:
/// - a parent with evidence paying nothing plus a child paying enough for itself is accepted;
/// - the same package without evidence is refused with `mempool min fee not met`;
/// - a parent with evidence plus an underpaying child is still refused so;
/// - a package where every transaction has evidence is accepted. With nothing left to re-check,
///   `check_fee_rate(0, 0)` passes too, so this does not tell the `unexempt_vsize > 0` guard apart.
#[test]
fn instant_send_evidenced_package_members_are_exempt_from_package_feerate() {
    use super::AcceptPool as _;
    use super::package::accept_multiple_transactions;
    use crate::accept::AcceptArgs;

    let eval = |fx: &mut Fx, txns: &[TxRef]| -> PackageMempoolAcceptResult {
        let records: Vec<StatelessRecord> = {
            let state = fx.pool.pool.read();
            txns.iter().map(|tx| StatelessRecord::new(tx, state.options())).collect()
        };
        let args = AcceptArgs::package_child_with_parents(ACCEPT_TIME);
        let mut uncache = Vec::new();
        let mut out = None;
        fx.pool.with_write(&mut |state, signals| {
            out = Some(
                accept_multiple_transactions(
                    state,
                    &mut fx.chain,
                    signals,
                    txns,
                    &records,
                    &args,
                    &mut uncache,
                )
                .expect("no fault"),
            );
        });
        out.expect("ran")
    };

    let zero_relay = MemPoolOptions {
        min_relay_feerate: 0,
        ..MemPoolOptions::default()
    };

    let (mut fx, minimum) = raised_minimum(zero_relay);
    let parent = pay(&[fx.fund(1)], &[100_000]);
    let poor_child = pay(&[out(&parent, 0)], &[99_500]);
    let child = pay(&[out(&parent, 0)], &[98_500]);
    assert!(500 < get_fee(minimum, 85), "poor child under rolling minimum");
    assert!(1_500 >= get_fee(minimum, 85), "child pays enough for itself");
    assert!(1_500 < get_fee(minimum, 170), "package total is under the rolling minimum");

    assert_eq!(
        eval(&mut fx, &[parent.clone(), child.clone()]),
        package_below_minimum(&[&parent, &child], 1_500, minimum)
    );
    assert!(!fx.held(&parent) && !fx.held(&child));

    fx.pool.pool.set_is_hooks(Arc::new(FakeIsHooks {
        enabled: true,
        locked: [parent.txid()].into(),
        ..FakeIsHooks::default()
    }));
    assert_eq!(
        eval(&mut fx, &[parent.clone(), poor_child.clone()]),
        package_below_minimum(&[&parent, &poor_child], 500, minimum)
    );
    assert!(!fx.held(&parent));
    let result = eval(&mut fx, &[parent.clone(), child.clone()]);
    assert_eq!(result.state, PackageValidationState::default());
    assert!(fx.held(&parent) && fx.held(&child));

    let (mut fx_all, _) = raised_minimum(zero_relay);
    let parent_all = pay(&[fx_all.fund(2)], &[100_000]);
    let child_all = pay(&[out(&parent_all, 0)], &[100_000]);
    assert_eq!(
        eval(&mut fx_all, &[parent_all.clone(), child_all.clone()]),
        package_below_minimum(&[&parent_all, &child_all], 0, minimum)
    );

    fx_all.pool.pool.set_is_hooks(Arc::new(FakeIsHooks {
        enabled: true,
        locked: [parent_all.txid()].into(),
        waiting: [child_all.txid()].into(),
        ..FakeIsHooks::default()
    }));
    let result = eval(&mut fx_all, &[parent_all.clone(), child_all.clone()]);
    assert_eq!(result.state, PackageValidationState::default());
    assert!(fx_all.held(&parent_all) && fx_all.held(&child_all));
}

/// Each member of a package pays its own minimum relay fee (`v24.1.0rc3 v:1073-1095`): a child's
/// ample fee doesn't stand in for a short parent's, and a lock waives the minimum of the
/// transaction it locks only.
#[test]
fn the_minimum_relay_fee_is_asked_of_each_package_member() {
    let short = |result: &PackageMempoolAcceptResult, tx: &TxRef| {
        assert_eq!(result.state, tx_failed());
        assert_eq!(result.tx_results[&tx.txid()].reason, "min relay fee not met");
    };
    for test_accept in [true, false] {
        let mut fx = signalled();
        let parent = pay(&[fx.fund(1)], &[99_500]);
        let rich = pay(&[out(&parent, 0)], &[9_500]);
        let (result, _) = fx.package(&[parent.clone(), rich.clone()], test_accept);
        short(&result, &parent);
        assert!(!fx.held(&parent) && !fx.held(&rich));

        let locked = pay(&[fx.fund(2)], &[100_000]);
        let poor = pay(&[out(&locked, 0)], &[91_501]);
        let paying = pay(&[out(&locked, 0)], &[91_500]);
        fx.pool.pool.set_is_hooks(Arc::new(FakeIsHooks {
            enabled: true,
            locked: [locked.txid()].into(),
            ..FakeIsHooks::default()
        }));
        let (result, _) = fx.package(&[locked.clone(), poor.clone()], test_accept);
        short(&result, &poor);
        assert!(!fx.held(&poor));
        let (result, _) = fx.package(&[locked.clone(), paying.clone()], test_accept);
        assert_eq!(result.state, PackageValidationState::default());
        assert_eq!(fx.held(&paying), !test_accept);
    }
}
