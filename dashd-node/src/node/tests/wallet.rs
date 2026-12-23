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
