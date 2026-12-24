//! The wallet of a light client: the best block it stores, and the scans it asks for.

use super::super::import_plan::plan_of;
use super::*;

/// Sends one wallet's events, as the adapter of a light client does.
struct Light {
    rig: Rig,
    wallet: Arc<LoadedWallet>,
    sink: Arc<dyn ChainNotifications>,
}

impl Light {
    /// The wallet `w` after `blocks` blocks, of which it has looked at all.
    fn new(blocks: u32) -> Light {
        let rig = Rig::new();
        rig.mine_ours(blocks);
        rig.unload();
        rig.chain.set_scans_for_wallets(true);
        Light::load(rig)
    }

    fn load(rig: Rig) -> Light {
        let wallet = rig.load();
        let sink = rig.service.notifications_for("w").expect("is loaded");
        Light {
            rig,
            wallet,
            sink,
        }
    }

    fn reload(self) -> Light {
        let Light {
            rig,
            ..
        } = self;
        rig.unload();
        Light::load(rig)
    }

    fn key(&self, height: i32) -> BlockKey {
        let hash = self.rig.chain.block_hash(height).expect("is active");
        BlockKey {
            hash,
            height,
        }
    }

    fn looked_up_to(&self, height: i32) {
        let locator = self.rig.chain.active_chain_locator(&self.key(height).hash);
        self.sink.chain_state_flushed(&locator);
    }

    /// The heights of the best block and of the last one, and whether a scan is owed.
    fn state(&self) -> (i32, i32, bool) {
        self.rig.service.drain().expect("drains");
        let found = found(&self.wallet);
        let best = self.rig.chain.find_locator_fork(&found.locator).expect("is known");
        (best, found.last.expect("a last block").height, found.owed.is_some())
    }

    fn rescan(&self, start: i32) -> Result<RescanResult, WalletError> {
        rescan(&self.wallet, start, None)
    }
}

/// A block that has something for the wallet is applied before the ones below it were looked at.
#[test]
fn the_best_block_is_as_far_as_was_looked() {
    let light = Light::new(120);
    light.sink.rewound(&light.key(90));
    light.looked_up_to(100);
    light.sink.advanced(&light.key(110));
    assert_eq!(light.state(), (100, 110, false));
    light.sink.rewound(&light.key(105));
    assert_eq!(light.state(), (100, 105, false), "101 to 105 were not looked at");
    light.sink.chain_state_flushed(&[]);
    assert_eq!(light.state(), (100, 105, false));

    light.wallet.backup(&light.rig.dir.path().join("copy")).expect("backs up");
    light.wallet.auto_backup().expect("backs up");
    assert_eq!(light.state(), (100, 105, false));
    let light = light.reload();
    // The light client has the headers, so confirmations count from the tip.
    assert_eq!(light.state(), (100, 120, false));
    light.sink.rewound(&light.key(95));
    assert_eq!(light.state(), (95, 95, false));
}

/// The ledger lost what the old branch had, so its return needs a new look.
#[test]
fn a_rewind_forgets_the_branch() {
    let light = Light::new(10);
    let old = found(&light.wallet).locator;
    light.rig.chain.reorg(3, vec![vec![]; 4]);
    assert_eq!(light.state().0, 7);
    light.sink.rewound(&light.key(7));
    light.rig.service.drain().expect("drains");
    let now = found(&light.wallet).locator;
    assert_eq!((now[0], now.contains(&old[0])), (light.key(7).hash, false));
}

/// A rescan leaves the transactions and the last block as they are, like that of a node.
#[test]
fn a_rescan_is_a_request() {
    let light = Light::new(20);
    let before = found(&light.wallet);
    assert_eq!(light.state(), (20, 20, false));
    assert_eq!(light.rescan(12), Ok(result(ScanStatus::Requested, 12, None)));
    assert_eq!(light.rig.chain.take_scan_requests(), [("w".to_owned(), 12)]);
    assert_eq!(light.state(), (20, 20, true));
    light.looked_up_to(19);
    assert_eq!(light.state(), (19, 20, true), "it was on its way before the request");
    light.looked_up_to(11);
    assert_eq!(light.state(), (11, 20, false));
    let after = found(&light.wallet);
    assert_eq!((after.txs, after.last), (before.txs, before.last));

    // It looks there anyway.
    assert_eq!(light.rescan(15), Ok(result(ScanStatus::Requested, 15, None)));
    assert_eq!(light.rig.chain.take_scan_requests(), []);
    assert_eq!(light.state(), (11, 20, false));
}

/// An import asks from two hours before the key's time on, and a load makes up for a lost request.
#[test]
fn a_lost_request_is_made_up_for() {
    let light = Light::new(20);
    let reservation = reserve(&light.wallet);
    owe(&light.wallet, START + 9 * HOUR);
    let time = START + 9 * HOUR;
    assert_eq!(light.wallet.rescan_from_time(&*reservation, time, true), Ok(time));
    drop(reservation);
    assert_eq!(light.rig.chain.take_scan_requests(), [("w".to_owned(), 7)]);
    assert_eq!(light.state(), (20, 20, true));
    let light = light.reload();
    assert_eq!(light.state(), (6, 20, false));
    assert_eq!(light.rig.chain.take_scan_requests(), []);
}

/// An imported wallet has a time and no best block. A new one starts just before it was made.
#[test]
fn a_wallet_without_a_best_block_gets_one() {
    let light = Light::new(20);
    let service = &light.rig.service;
    let best = |name: &str| {
        let found = found(&light.rig.wallet_of(name));
        assert_eq!((found.last, found.owed), (light.rig.chain.tip(), None));
        light.rig.chain.find_locator_fork(&found.locator)
    };
    create_keyed(service, "new");
    assert_eq!(best("new"), Some(17));

    let mut plan = plan_of(&light.wallet);
    (plan.txs, plan.best_block) = (Vec::new(), Vec::new());
    plan.birth_time = Some(START + 6 * HOUR);
    service.import("imported", plan).expect("imports");
    load(service, "imported");
    assert_eq!(best("imported"), Some(3));
    assert_eq!(light.rig.chain.take_scan_requests(), []);
}

/// Before the first headers a wallet has nothing to start from.
#[test]
fn a_wallet_waits_for_the_chain() {
    let light = Light::new(3);
    let chain = &light.rig.chain;
    chain.start_at(5);
    chain.set_time(START + 30 * HOUR);
    create_keyed(&light.rig.service, "new");
    let mut locators = Vec::new();
    for height in [4, 5] {
        chain.set_time(START + height * HOUR);
        chain.mine(vec![]);
        locators.push(found(&light.rig.wallet_of("new")).locator);
    }
    assert_eq!(locators, [vec![], chain.tip_locator()]);
}

/// A chain that starts at a checkpoint cannot find what an older key had before it.
#[test]
fn a_wallet_older_than_the_chain_is_refused() {
    let light = Light::new(20);
    let text = |name: &str| {
        format!(
            "The light client's chain starts at block 10, and wallet \"{name}\" may have \
             transactions before it."
        )
    };
    light.rig.chain.start_at(10);
    let refused = Err(WalletError::Wallet(text("w")));
    assert_eq!(light.rescan(10), refused.clone().map(|()| unreachable!()));
    assert_eq!(light.state(), (20, 20, false));

    // The keys of a refused import stay, and so does what the wallet had.
    let reservation = reserve(&light.wallet);
    owe(&light.wallet, START + 5 * HOUR);
    let asked = light.wallet.rescan_from_time(&*reservation, START + 5 * HOUR, true);
    assert_eq!(asked, Err(WalletError::Wallet(text("w"))));
    drop(reservation);
    assert_eq!(light.state(), (20, 20, false));
    assert_eq!(light.rig.chain.take_scan_requests(), []);

    // A crash came between the import and its scan.
    let reservation = reserve(&light.wallet);
    owe(&light.wallet, START + 5 * HOUR);
    drop(reservation);
    light.rig.unload();
    let loaded = light.rig.service.load("w", None).expect("loads");
    assert_eq!(loaded.warnings, [text("w")]);
    assert_eq!(found(&light.rig.wallet_of("w")).owed, None);

    let mut plan = plan_of(&light.rig.wallet_of("w"));
    (plan.txs, plan.best_block) = (Vec::new(), Vec::new());
    plan.birth_time = Some(START + 6 * HOUR);
    light.rig.service.import("old", plan).expect("imports");
    let error = light.rig.service.load("old", None).map(|_| ()).expect_err("is too old");
    assert_eq!(error.to_string(), format!("Wallet loading failed. {}", text("old")));
}
