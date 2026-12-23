//! US-INT-14: `rpc-integration-test`, the suite of the Rust RPC client's calls, against dashd
//! v24.0.7 (`ST2_DASHD`) and against rdashd (`RDASHD_PATH`). dashd's run shows that a failure is
//! rdashd's and not the suite's.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use dashcore_rpc::jsonrpc::serde_json::{Value, json};
use dashcore_rpc::{Auth, Client, RpcApi};
use node_test_ports::free_port;

/// A node process that is stopped when the test ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn binary(variable: &str) -> PathBuf {
    std::env::var_os(variable).unwrap_or_else(|| panic!("{variable} is not set")).into()
}

fn start(binary: &Path, datadir: &Path, args: &[String]) -> Process {
    std::fs::create_dir_all(datadir).unwrap();
    let log = std::fs::File::create(datadir.join("stderr")).unwrap();
    let mut command = Command::new(binary);
    command.args(["-regtest", "-printtoconsole=0"]).args(args);
    command.arg(format!("-datadir={}", datadir.display()));
    Process(command.stdout(Stdio::null()).stderr(log).spawn().unwrap())
}

/// Starts `node` with a peer beside it, gives its wallet `main` a balance and runs the wallet half
/// on `testwallet`, a wallet with descriptors or a legacy one.
fn run_wallet_half(node: &Path, descriptors: bool) {
    let home = tempfile::tempdir().unwrap();
    let (peer_port, rpc_port) = (free_port(), free_port());
    let peer_args = [format!("-port={peer_port}"), "-server=0".into(), "-disablewallet".into()];
    let _peer = start(&binary("ST2_DASHD"), &home.path().join("peer"), &peer_args);
    let datadir = home.path().join("node");
    let args = [
        format!("-rpcport={rpc_port}"),
        format!("-connect=127.0.0.1:{peer_port}"),
        "-txindex=1".into(),
        "-blockfilterindex=1".into(),
        "-fallbackfee=0.00001".into(),
    ];
    let _node = start(node, &datadir, &args);

    let url = format!("http://127.0.0.1:{rpc_port}");
    let auth = Auth::CookieFile(datadir.join("regtest/.cookie"));
    let deadline = Instant::now() + Duration::from_secs(120);
    let client = loop {
        let client = Client::new(&url, auth.clone());
        if let Some(client) = client.ok().filter(|client| client.get_block_count().is_ok()) {
            break client;
        }
        assert!(Instant::now() < deadline, "no RPC from {}", node.display());
        std::thread::sleep(Duration::from_millis(200));
    };
    for name in ["main", "testwallet"] {
        // Private keys, not blank, no passphrase, no reuse of addresses, not loaded at the start.
        let params = json!([name, false, false, "", false, descriptors, false]);
        let _: Value = client.call("createwallet", params.as_array().unwrap()).unwrap();
    }
    let main = Client::new(&format!("{url}/wallet/main"), auth.clone()).unwrap();
    let address = main.get_new_address(None).unwrap().assume_checked();
    for _ in 0..11 {
        main.generate_to_address(10, &address).unwrap();
    }
    integration_test::run_wallet_node(&url, auth);
}

#[test]
fn the_wallet_half_passes_on_dashd() {
    run_wallet_half(&binary("ST2_DASHD"), true);
}

#[test]
fn the_wallet_half_passes_on_dashd_with_a_legacy_wallet() {
    run_wallet_half(&binary("ST2_DASHD"), false);
}

#[test]
fn the_wallet_half_passes_on_rdashd() {
    run_wallet_half(&binary("RDASHD_PATH"), true);
}
