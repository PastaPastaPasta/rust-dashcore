//! The birth time of a wallet, and the blocks from before it, which it does not look at.
// Core: test/functional/wallet_reindex.py

use std::sync::{Arc, Mutex};

use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{
    BlockKey, CreateOptions, Pool, RescanRequest, Wallet, WalletChain as _, WalletLoader as _,
    WalletOps, with_ops,
};
use serde_json::json;
use tempfile::TempDir;

use super::encrypt::{FIRST, secret};
use super::imports::request;
use super::ledger::{OURS, THEIRS, pay, signed};
use super::{ahead, blank, create_legacy, load, service_with};
use crate::{Result, WalletService, lock};

/// The time of the blocks.
const START: i64 = 1_700_000_000;
/// How much older than the wallet a block can be that it still looks at.
const GRACE: i64 = 4 * 60 * 60;

struct Rig {
    chain: Arc<FakeChain>,
    service: Arc<WalletService>,
    _dir: TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().expect("a directory under TMPDIR");
    let chain = FakeChain::from_time(START);
    Rig {
        service: service_with(dir.path(), chain.clone()),
        chain,
        _dir: dir,
    }
}

impl Rig {
    /// A wallet that is `age` seconds younger than the blocks.
    fn younger(&self, name: &str, age: i64, options: CreateOptions) -> Arc<dyn Wallet> {
        self.chain.set_time(START + age);
        let wallet = self.service.create(name, options).expect("creates").wallet;
        self.chain.set_time(START);
        wallet
    }

    fn reload(&self, wallet: Arc<dyn Wallet>) -> Arc<dyn Wallet> {
        let name = wallet.name().to_owned();
        self.service.unload(wallet, None).expect("unloads");
        load(&self.service, &name)
    }

    fn rescan(&self, wallet: &dyn Wallet) {
        let reservation = wallet.reserve_rescan(false).expect("is free");
        let request = RescanRequest {
            start_height: 0,
            stop_height: None,
            update: true,
        };
        wallet.rescan(&*reservation, request).expect("scans");
    }
}

fn with<T>(wallet: &dyn Wallet, f: impl FnOnce(&mut dyn WalletOps) -> Result<T>) -> T {
    wallet.sync_with_chain().expect("syncs");
    with_ops(wallet, f).expect("works")
}

/// Its birth time after [`START`], the number of its transactions, and its last block.
fn state(wallet: &dyn Wallet) -> (Option<i64>, usize, Option<BlockKey>) {
    with(wallet, |ops| {
        let birth = ops.birth_time().map(|birth| birth - START);
        Ok((birth, ops.info().tx_count, ops.last_block()))
    })
}

#[test]
fn old_blocks_are_passed_over() {
    let rig = rig();
    let old = rig.younger("old", GRACE, CreateOptions::default());
    let young = rig.younger("young", GRACE + 1, CreateOptions::default());
    let block = rig.chain.mine(vec![pay(1, &[(OURS, 1)])]);
    assert_eq!(state(&*old), (Some(0), 1, Some(block)));
    assert_eq!(state(&*young), (Some(GRACE + 1), 0, Some(block)));

    // The next blocks are as old as its transactions once a scan has found one.
    rig.rescan(&*young);
    let block = rig.chain.mine(vec![pay(2, &[(OURS, 1)])]);
    assert_eq!(state(&*young), (Some(0), 2, Some(block)));
    assert_eq!(state(&*rig.reload(young)), (Some(0), 2, Some(block)));
}

/// Such a chain has only the blocks that a scan asked for.
#[test]
fn a_light_client_passes_over_none() {
    let rig = rig();
    rig.chain.set_scans_for_wallets(true);
    let wallet = rig.younger("w", GRACE + 1, CreateOptions::default());
    rig.chain.mine(vec![pay(1, &[(OURS, 1)])]);
    assert_eq!(state(&*wallet).1, 1);
}

#[test]
fn a_blank_wallet_has_no_birth_time() {
    let rig = rig();
    let wallet = rig.younger("w", 0, blank());
    rig.chain.mine(vec![pay(1, &[(OURS, 1)])]);
    let block = rig.chain.mine(vec![]);
    assert_eq!(state(&*wallet), (None, 0, Some(block)));
    rig.service.unload(wallet, None).expect("unloads");
    rig.chain.mine(vec![pay(2, &[(OURS, 1)])]);
    let block = rig.chain.mine(vec![]);
    let read = Arc::new(Mutex::new(Vec::new()));
    let log = read.clone();
    rig.chain.on_read(move |block| lock(&log).push(block.height));
    let wallet = load(&rig.service, "w");
    assert_eq!(*lock(&read), [4], "only the tip");
    assert_eq!(state(&*wallet), (None, 0, Some(block)));

    let legacy = create_legacy(&rig.service, "legacy");
    assert_eq!(state(&*legacy).0, Some(0));
}

/// It is as old as its keys from the start, whichever way they came and before one is given out.
// Core: test/functional/wallet_createwallet.py:169-182 at Core PR 8635
#[test]
fn a_new_wallet_sees_the_first_block_that_pays_it() {
    let rig = rig();
    let with = |descriptors, blank, passphrase: Option<&str>| CreateOptions {
        descriptors,
        blank,
        passphrase: passphrase.map(secret),
        ..CreateOptions::default()
    };
    let seeded = |wallet: Arc<dyn Wallet>| {
        with_ops(&*wallet, |ops| ops.set_hd_seed(None, true)).expect("sets");
        wallet
    };
    let blank = rig.younger("reloaded", 0, with(false, true, None));
    let wallets = [
        rig.younger("legacy", 0, with(false, false, None)),
        rig.younger("legacy encrypted", 0, with(false, false, Some(FIRST))),
        rig.younger("descriptors encrypted", 0, with(true, false, Some(FIRST))),
        seeded(rig.younger("seeded", 0, with(false, true, None))),
        seeded(rig.reload(blank)),
    ];
    for (n, wallet) in (1..).zip(&wallets) {
        let script = &ahead(&**wallet, Pool::External, 1)[0];
        let before = state(&**wallet).1;
        let block = rig.chain.mine(vec![pay(n, &[(script, 1)])]);
        assert_eq!(state(&**wallet), (Some(0), before + 1, Some(block)), "{}", wallet.name());
    }
}

/// As its creation time, dashd takes the highest number for an unknown one.
#[test]
fn an_unknown_time_is_not_shown() {
    let rig = rig();
    let wallet = rig.younger("w", 0, blank());
    let import = request(&json!({"desc": "raw(6f74686572)", "timestamp": i64::MAX}));
    with(&*wallet, |ops| ops.import_descriptor(&import));
    assert_eq!(state(&*wallet).0, None);
}

/// The time of a transaction can be that of another one, which only differs in its signatures.
#[test]
fn a_second_form_of_a_payment_is_as_old_as_the_first() {
    const DAY: i64 = 24 * 60 * 60;
    let rig = rig();
    let from = pay(1, &[(THEIRS, 1)]);
    let [first, second] = [b"1", b"2"].map(|sig| signed(&[(&from, 0)], sig, &[(OURS, 1)]));
    rig.chain.mine(vec![second]);
    let wallet = rig.younger("w", DAY, CreateOptions::default());
    rig.chain.set_time(START + DAY);
    rig.chain.add_to_mempool(first);
    assert_eq!(state(&*wallet).1, 1);
    rig.rescan(&*wallet);
    let (birth, count, _) = state(&*wallet);
    assert_eq!((birth, count), (Some(DAY), 2));
    assert_eq!(state(&*rig.reload(wallet)).0, Some(DAY));
}

/// The records of a block are on the disk with the block, and nothing for one without any.
// Core: wallet/test/wallet_tests.cpp wallet_sync_tx_invalid_state_test
#[test]
fn a_blocks_records_are_written_with_it() {
    let rig = rig();
    let wallet = rig.younger("w", 0, CreateOptions::default());
    let best_block = || with(&*wallet, |ops| Ok(ops.best_block_locator()));
    let before = best_block();
    rig.chain.mine(vec![pay(1, &[(THEIRS, 1)])]);
    let fork = rig.chain.tip_locator();
    assert_eq!(best_block(), before);
    rig.chain.mine(vec![pay(2, &[(OURS, 1)])]);
    assert_eq!(best_block(), rig.chain.tip_locator());
    rig.chain.reorg(1, vec![vec![], vec![]]);
    assert_eq!(best_block(), fork);
}
