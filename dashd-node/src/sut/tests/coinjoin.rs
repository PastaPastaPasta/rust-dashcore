//! CJ1-W6 (D17): the CoinJoin server's mempool over the node's live pool and V: the collateral
//! test-accept and its fee cap, the final mix's priority delta, and the pool-then-tip coin view.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use dash_coinjoin::collateral::{MAX_RAW_TX_FEE, MempoolAccept, test_accept_if_sane_fee};
use dash_coinjoin::inouts::CoinView;
use dash_consensus::script::PubKeyRef;
use dashd_coinjoin::env::{AsyncMempool, Mempool};
use dashd_mempool::last_ticket;
use dashd_mempool::types::MempoolAcceptResultType;
use secp256k1::{Message, PublicKey, SecretKey};

use super::mp1a9::{COIN, FEE, PAID, live, mature, pool, spend_to};
use super::*;
use crate::coinjoin::mempool::NodeMempool;

/// The server's mempool as `Node::start` builds it.
fn server_mempool(sut: &NodeSut) -> NodeMempool {
    sut.coinjoin_mempool().expect("loaded")
}

/// Polls `f` to completion on this thread.
pub(super) fn wait<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(out) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return out;
        }
        std::thread::park();
    }
}

const SCRIPT: &[u8] = &[0x51; 40];

/// A collateral the pool takes gives its base fee, blocking or awaited; one over Core's
/// `maxTxFee` gives its fee and fails the sane-fee check; a spend of a missing coin gives none.
/// Nothing is added to the pool.
// Core: coinjoin/coinjoin.cpp:440-456, :444
#[test]
fn the_server_mempool_test_accepts_with_the_base_fee_under_the_fee_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &[]);
    imported(&mut sut);
    let blocks = mature(&sut, 102);
    let mempool = server_mempool(&sut);
    let paying = spend_to(&blocks[0], SCRIPT).raw().clone();
    assert_eq!(MempoolAccept::test_accept(&mempool, &paying), Some(FEE));
    assert_eq!(wait(AsyncMempool::test_accept(&mempool, paying.clone())), Some(Ok(Some(FEE))));
    assert!(test_accept_if_sane_fee(&mempool, &paying));

    let input = TxIn::new(OutPoint::new(blocks[1].txs()[0].txid(), 0), Vec::new().into(), 0);
    let excessive = tx(vec![input], &[(PAID - MAX_RAW_TX_FEE - 1, SCRIPT)]).raw().clone();
    assert_eq!(MempoolAccept::test_accept(&mempool, &excessive), Some(MAX_RAW_TX_FEE + 1));
    assert!(!test_accept_if_sane_fee(&mempool, &excessive));
    assert_eq!(wait(AsyncMempool::submit_if_sane_fee(&mempool, excessive)), Some(Ok(false)));

    let missing = TxIn::new(OutPoint::new(TxHash::from([7; 32]), 0), Vec::new().into(), 0);
    let missing = tx(vec![missing], &[(COIN, SCRIPT)]).raw().clone();
    assert_eq!(MempoolAccept::test_accept(&mempool, &missing), None);
    assert_eq!(wait(AsyncMempool::test_accept(&mempool, missing)), Some(Ok(None)));
    assert_eq!(pool(&sut).size(), 0);
}

/// The coins read before a test-accept decide in its turn whether it runs.
#[test]
fn a_test_accept_runs_after_its_coins_only_if_they_are_wanted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &[]);
    imported(&mut sut);
    let blocks = mature(&sut, 101);
    let mempool = server_mempool(&sut);
    let paying = spend_to(&blocks[0], SCRIPT).raw().clone();
    let outpoints = vec![paying.inputs()[0].prevout(), OutPoint::new(TxHash::from([7; 32]), 0)];
    for wanted in [false, true] {
        let asked = AsyncMempool::coins_then_test_accept(
            &mempool,
            outpoints.clone(),
            paying.clone(),
            Box::new(move |coins| {
                assert!(coins[0].is_some() && coins[1].is_none());
                wanted
            }),
        );
        let (coins, fee) = wait(asked).expect("V answered");
        assert_eq!(coins, wait(AsyncMempool::coins(&mempool, outpoints.clone())).unwrap());
        assert_eq!(fee, wanted.then_some(Ok(Some(FEE))));
    }
    assert_eq!(pool(&sut).size(), 0);
}

/// A mix paying no fee is under the relay floor: refused until the server's +0.1 DASH
/// prioritisation, then admitted with its base fee still zero.
// Core: coinjoin/server.cpp:481-487; validation.cpp:597-598 (CheckFeeRate on the modified fee)
#[test]
fn a_zero_fee_mix_is_admitted_only_after_the_priority_delta() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &[]);
    imported(&mut sut);
    let blocks = mature(&sut, 101);
    let mempool = server_mempool(&sut);
    let input = TxIn::new(OutPoint::new(blocks[0].txs()[0].txid(), 0), Vec::new().into(), 0);
    let mix = tx(vec![input], &[(PAID, SCRIPT)]).raw().clone();
    let id = dash_coinjoin::dstx::txid(&mix);
    assert_eq!(MempoolAccept::test_accept(&mempool, &mix), None);
    assert_eq!(wait(AsyncMempool::submit_if_sane_fee(&mempool, mix.clone())), Some(Ok(false)));
    assert_eq!(wait(AsyncMempool::prioritise(&mempool, id, COIN / 10)), Some(()));
    assert_eq!(wait(AsyncMempool::test_accept(&mempool, mix.clone())), Some(Ok(Some(0))));
    assert_eq!(wait(AsyncMempool::submit_if_sane_fee(&mempool, mix)), Some(Ok(true)));
    assert!(pool(&sut).read().exists(&id));
}

/// The server verifies through the pool's signature cache, and what it submits stays off the script
/// queue, which a pass of eight P2PKH inputs of another caller takes.
#[test]
fn the_server_verifies_through_the_pools_signature_cache() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &["-par=3"]);
    imported(&mut sut);
    let blocks = mature(&sut, 101);
    let mempool = server_mempool(&sut);

    let key = SecretKey::from_secret_bytes([7; 32]).unwrap();
    let hash = [9; 32];
    let sig = secp256k1::ecdsa::sign(Message::from_digest(hash), &key).serialize_der().to_vec();
    let key = PublicKey::from_secret_key(&key).serialize();
    let public = PubKeyRef::new(&key).unwrap();
    let caches = Arc::clone(sut.steps.script_caches().unwrap());
    let stored = |hash| caches.sig.cache().contains(caches.sig.entry(hash, &key, &sig), false);
    let verifier = Mempool::sig_verifier(&mempool);
    assert!(!stored(&hash));
    assert!(verifier.verify(&sig, public, &hash) && !verifier.verify(&sig, public, &[8; 32]));
    assert!(stored(&hash) && !stored(&[8; 32]));

    let mut p2pkh = vec![0x76, 0xa9, 20];
    p2pkh.extend([3; 20]);
    p2pkh.extend([0x88, 0xac]);
    let input = TxIn::new(OutPoint::new(blocks[0].txs()[0].txid(), 0), Vec::new().into(), 0);
    let coins = tx(vec![input], &[(COIN, &p2pkh[..]); 8]);
    let handle = sut.steps.mempool().unwrap().handle();
    let accepted = handle.accept(coins.clone(), true).expect("V replies");
    assert_eq!(accepted.result_type, MempoolAcceptResultType::Valid, "{accepted:?}");
    let spends = |n| TxIn::new(OutPoint::new(coins.txid(), n), Vec::new().into(), 0);
    let mix = tx((0..8).map(spends).collect(), &[(COIN, SCRIPT)]);
    let fanned = || pool(&sut).accept_stats().fanned;
    let submitted = AsyncMempool::submit_if_sane_fee(&mempool, mix.raw().clone());
    assert_eq!((wait(submitted), fanned()), (Some(Ok(false)), 0));
    let refused = handle.accept(mix, false).expect("V replies");
    assert!(refused.reason.starts_with("mandatory-script-verify-flag-failed"), "{refused:?}");
    assert_eq!(fanned(), 1);
}

/// Core's `CCoinsViewMemPool`: a pool transaction's output is a mempool coin; a tip coin is read
/// from V's coins even when a pool transaction spends it; a missing coin is none.
// Core: txmempool.cpp:1954-1975; coinjoin/coinjoin.cpp:478-483
#[test]
fn the_server_coin_view_reads_the_pool_then_the_tip() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &[]);
    imported(&mut sut);
    let blocks = mature(&sut, 102);
    let mempool = server_mempool(&sut);
    let pooled = spend_to(&blocks[0], SCRIPT);
    let handle = sut.steps.mempool().unwrap().handle();
    super::mp1a9::assert_valid(&handle.accept(pooled.clone(), false).expect("V replies"));
    let coinbase = |n: usize| OutPoint::new(blocks[n].txs()[0].txid(), 0);
    let outpoints = vec![
        OutPoint::new(pooled.txid(), 0),
        coinbase(1),
        coinbase(0),
        OutPoint::new(pooled.txid(), 1),
        OutPoint::new(TxHash::from([7; 32]), 0),
    ];
    let coins = wait(mempool.coins(outpoints.clone())).expect("V answers");
    let seen = |c: &Option<dash_coinjoin::inouts::ViewCoin>| {
        c.as_ref().map(|c| (c.out.value(), c.out.script_pubkey().as_bytes().to_vec(), c.in_mempool))
    };
    let seen: Vec<_> = coins.iter().map(seen).collect();
    assert_eq!(
        seen,
        vec![
            Some((PAID - FEE, SCRIPT.to_vec(), true)),
            Some((PAID, vec![0x51], false)),
            Some((PAID, vec![0x51], false)),
            None,
            None,
        ]
    );
    let blocking: Vec<_> = outpoints.iter().map(|o| seen_one(&mempool, o)).collect();
    assert_eq!(blocking, seen);
    assert!(!mempool.is_instantsend_locked(&pooled.txid()));
}

fn seen_one(mempool: &NodeMempool, outpoint: &OutPoint) -> Option<(i64, Vec<u8>, bool)> {
    let coin = mempool.coin(outpoint)?;
    Some((coin.out.value(), coin.out.script_pubkey().as_bytes().to_vec(), coin.in_mempool))
}

/// W6 r1 m3: while V is busy, test-accepts whose callers are gone do not pile up in the pool's queue.
/// Of 32 callers that ask and leave, eight reach it, and the next one waits; once V is free it is
/// answered, and so is a burst that stayed.
// Core: coinjoin/coinjoin.cpp:498 (the test-accept inline on the message thread)
#[test]
fn abandoned_test_accepts_do_not_fill_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sut, _) = live(dir.path(), &[]);
    imported(&mut sut);
    let blocks = mature(&sut, 102);
    let mempool = server_mempool(&sut);
    let paying = spend_to(&blocks[0], SCRIPT).raw().clone();
    let (entered, held) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let (enter, release) = (entered.0, held.1);
    let busy = sut.chain().unwrap().query(move |_| {
        enter.send(()).unwrap();
        release.recv().ok();
    });
    entered.1.recv_timeout(Duration::from_secs(60)).expect("V holds");
    let mut cx = Context::from_waker(Waker::noop());
    let mut burst: Vec<_> =
        (0..32).map(|_| AsyncMempool::test_accept(&mempool, paying.clone())).collect();
    assert!(burst.iter_mut().all(|f| f.as_mut().poll(&mut cx).is_pending()));
    let mut asked = 0;
    for _ in 0..32 {
        let before = last_ticket();
        let mut leaving = AsyncMempool::test_accept(&mempool, paying.clone());
        assert!(leaving.as_mut().poll(&mut cx).is_pending());
        asked += usize::from(last_ticket() != before);
    }
    assert_eq!(asked, 8);
    let mut next = AsyncMempool::test_accept(&mempool, paying);
    assert!(next.as_mut().poll(&mut cx).is_pending());
    held.0.send(()).unwrap();
    busy.recv().expect("V served the hold");
    burst.push(next);
    assert!(burst.into_iter().all(|f| wait(f) == Some(Ok(Some(FEE)))));
}
