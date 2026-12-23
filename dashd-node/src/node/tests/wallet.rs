//! The node's wallets and its lifetime.

use super::*;

/// The commands own the wallets' chain, that the `Ui`, and its warmup hook knows the commands: a
/// stopped node still leaves none of them behind.
#[test]
fn a_stopped_node_leaves_no_wallet_commands_behind() {
    let dir = tempfile::tempdir().unwrap();
    let port = format!("-rpcport={}", node_test_ports::free_port());
    let (mut node, _, stderr) = start(dir.path(), &["-server=1", &port]);
    assert!(node.app_init_early() && node.app_init_main(), "{:?}", stderr.lock().unwrap());
    let chain = node.wallets.as_ref().expect("on by default on regtest").chain_owners();
    assert!(chain.strong_count() > 0);
    node.shutdown();
    drop(node);
    assert_eq!(chain.strong_count(), 0);
}

/// A wallet far behind that reads the chain waits for V. While V holds commands for startup's ABC
/// it answers after that ABC, which must not wait for the wallet then.
#[cfg(feature = "test-support")]
#[test]
fn a_wallet_far_behind_does_not_stop_startups_abc() {
    use dash_consensus::TxRef;
    use dash_primitives::BlockHash;
    use dashd_wallet_api::{
        BlockInfo, BlockKey, ChainNotifications, MempoolRemovalReason, WalletChain as _,
    };

    use crate::rpc::wallet::Backlog;

    type Release = Box<dyn FnOnce() + Send>;

    /// Keeps every release until [`Self::let_go`], and none after it.
    struct Stuck(Mutex<Option<Vec<Release>>>);

    impl Stuck {
        fn let_go(&self) {
            let kept = self.0.lock().unwrap().take();
            drop(kept);
        }
    }

    impl Backlog for Stuck {
        fn backlog(&self) -> usize {
            usize::MAX
        }

        fn on_backlog_below(&self, _: usize, f: Release) {
            if let Some(kept) = self.0.lock().unwrap().as_mut() {
                kept.push(f);
            }
        }
    }

    impl ChainNotifications for Stuck {
        fn transaction_added_to_mempool(&self, _: &TxRef, _: i64, _: u64) {}
        fn transaction_removed_from_mempool(&self, _: &TxRef, _: MempoolRemovalReason, _: u64) {}
        fn block_connected(&self, _: &BlockInfo) {}
        fn block_disconnected(&self, _: &BlockInfo) {}
        fn updated_block_tip(&self) {}
        fn chain_state_flushed(&self, _: &[BlockHash]) {}
        fn notify_chain_lock(&self, _: &BlockKey) {}
        fn notify_transaction_lock(&self, _: &TxRef) {}
        fn advanced(&self, _: &BlockKey) {}
        fn rewound(&self, _: &BlockKey) {}
    }

    const BLOCKS: u32 = 60;
    let dir = tempfile::tempdir().unwrap();
    let (mut node, _, _) = start(dir.path(), &[]);
    assert!(node.app_init_early() && node.app_init_main());
    generate(&node, dir.path(), BLOCKS);
    node.shutdown();
    drop(node);

    let (mut node, _, _) = start(dir.path(), &["-reindex-chainstate"]);
    let (stuck, wallets) = (Arc::new(Stuck(Mutex::new(Some(Vec::new())))), node.wallet_chain());
    let behind: Arc<dyn Backlog> = Arc::clone(&stuck) as _;
    wallets.wait_for(Arc::downgrade(&behind));
    let (listens, listening) = std::sync::mpsc::channel();
    let sink = Arc::clone(&stuck);
    node.hold_startup_abc(Box::new(move |chain, _| {
        assert!(chain.handle().holds_for_startup_abc());
        let _ = listens.send(wallets.handle_notifications(sink));
    }));
    assert!(node.app_init_early() && node.app_init_main());
    let _listener = listening.recv().expect("step 11 ran");
    let chain = node.chain().expect("V runs").handle().clone();
    let deadline = Instant::now() + Duration::from_secs(120);
    while chain.holds_for_startup_abc() {
        if Instant::now() > deadline {
            stuck.let_go();
            panic!("startup's ABC waits for the wallet");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    stuck.let_go();
    assert_eq!(chain.view().snap.tip.tip_height, BLOCKS);
    node.shutdown();
}
