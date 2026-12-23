//! The node's wallets at its start and its end: on by default on regtest only, no cost until one is
//! loaded, the loaded ones remembered, and Core's errors for a wallet directory that is not one.
#![cfg(target_os = "linux")]

mod common;

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::*;

const NO_WALLET: &str = r#"{"code":-18,"message":"No wallet is loaded. Load a wallet using loadwallet or create a new one with createwallet. (Note: A default wallet is no longer automatically created)"}"#;

/// The thread of the wallets' mixing clients.
const MIXING_THREAD: &str = "d-cj-clients";

/// The process's threads by name, and the files it has open under a `wallets` directory.
fn threads_and_wallet_files(pid: u32) -> (Vec<String>, Vec<PathBuf>) {
    let list = |what: &str| std::fs::read_dir(format!("/proc/{pid}/{what}")).unwrap().flatten();
    let mut threads: Vec<_> = list("task")
        .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
        .map(|name| name.trim_end().to_owned())
        .collect();
    threads.sort();
    let files = list("fd").filter_map(|fd| std::fs::read_link(fd.path()).ok());
    let files = files.filter(|file| file.iter().any(|part| part == "wallets"));
    (threads, files.collect())
}

/// Waits for the clients' thread to be there, or gone. It names itself after its start, and the
/// system lists it for a moment after it was joined.
fn await_mixing_thread(pid: u32, runs: bool, after: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (threads, _) = threads_and_wallet_files(pid);
        if threads.iter().any(|name| name == MIXING_THREAD) == runs {
            return;
        }
        assert!(Instant::now() < deadline, "after {after}: {threads:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Without a loaded wallet the node has its wallet commands and nothing else: no thread and no
/// file, before a wallet was loaded and after it is gone. A wallet created to load on startup is
/// there after a restart, until it is unloaded for good.
#[test]
fn wallets_cost_nothing_until_loaded_and_come_back_after_a_restart() {
    let (home, datadir) = home_and_datadir();
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    assert_eq!(node.call("listwallets", "[]").result(), "[]");
    assert_eq!(node.call("getwalletinfo", "[]").error(), (500, NO_WALLET));
    let (threads, files) = threads_and_wallet_files(node.node.id());
    assert!(
        !threads.iter().any(|name| name.contains("wallet") || name == MIXING_THREAD),
        "{threads:?}"
    );
    assert_eq!(files, Vec::<PathBuf>::new());

    // disable_private_keys, blank, passphrase, avoid_reuse, descriptors, load_on_startup; Core
    // wants the last one said when the one before it is
    let create = |name: &str, on_startup: &str| {
        let params = format!(r#"["{name}",true,true,"",false,true,{on_startup}]"#);
        let reply = node.call("createwallet", &params);
        assert!(reply.result().contains(&format!(r#""name":"{name}""#)), "{}", reply.body);
    };
    create("kept", "true");
    create("passing", "false");
    assert_eq!(node.call("listwallets", "[]").result(), r#"["kept","passing"]"#);
    await_mixing_thread(node.node.id(), true, "createwallet");
    let (_, files) = threads_and_wallet_files(node.node.id());
    assert!(files.iter().any(|file| file.iter().any(|part| part == "kept")), "{files:?}");
    // The thread stays for the last one, and comes back.
    for (command, wallet, mixes) in [
        ("unloadwallet", "passing", true),
        ("unloadwallet", "kept", false),
        ("loadwallet", "kept", true),
    ] {
        node.call(command, &format!(r#"["{wallet}"]"#)).result();
        await_mixing_thread(node.node.id(), mixes, command);
    }
    node.stop();

    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    assert_eq!(node.call("listwallets", "[]").result(), r#"["kept"]"#);
    assert!(node.call("getwalletinfo", "[]").result().contains(r#""walletname":"kept""#));
    node.call("unloadwallet", r#"["kept",false]"#).result();
    await_mixing_thread(node.node.id(), false, "unloadwallet");
    let (threads, files) = threads_and_wallet_files(node.node.id());
    assert!(
        !threads.iter().any(|name| name.contains("wallet") || name == MIXING_THREAD),
        "{threads:?}"
    );
    assert_eq!(files, Vec::<PathBuf>::new());
    node.stop();

    let named = ["-listen=0", "-wallet=passing", "-wallet=passing", "-wallet=missing"];
    let node = RpcNode::start(home.path(), &datadir, &named);
    assert_eq!(node.call("listwallets", "[]").result(), r#"["passing"]"#);
    let err = stderr(&node.stop());
    assert!(err.contains("Warning: Ignoring duplicate -wallet passing."), "{err}");
    assert!(err.contains("Warning: Skipping -wallet path that doesn't exist."), "{err}");
}

/// A node that keeps no settings makes the wallet all the same, and says that it may not come back.
#[test]
fn a_wallet_without_a_settings_file_warns() {
    let (home, datadir) = home_and_datadir();
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0", "-nosettings"]);
    let reply = node.call("createwallet", r#"["w",true,true,"",false,true,true]"#);
    let warning = "Wallet load on startup setting could not be updated, so wallet may not be \
                   loaded next node startup.";
    assert!(reply.result().contains(warning), "{}", reply.body);
    assert_eq!(node.call("listwallets", "[]").result(), r#"["w"]"#);
    node.stop();
}

/// The log lines that Core's functional tests look for.
#[test]
fn the_log_says_what_happens_to_the_wallet_directory() {
    let (home, datadir) = home_and_datadir();
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    let log = || read(&debug_log(&datadir));
    assert!(log().contains("init message: Verifying wallet(s)…"), "{}", log());
    node.call("createwallet", r#"["w",true,true,"",false,true,false]"#).result();
    let closed = datadir.join("regtest/wallets/no_access");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, Permissions::from_mode(0o000)).unwrap();
    let wallets = node.call("listwalletdir", "[]");
    std::fs::set_permissions(&closed, Permissions::from_mode(0o700)).unwrap();
    assert_eq!(wallets.result(), r#"{"wallets":[{"name":"w"}]}"#);
    assert!(log().contains(&format!("Error scanning {}", closed.display())), "{}", log());
    node.stop();
}

/// A payment tries the coins of an address together and says which way it went. A restart gives the
/// mempool what each wallet had.
// Core: wallet_groups.py:123-155, wallet_resendwallettransactions.py:72,109
#[test]
fn a_payment_and_its_restart_log_what_core_logs() {
    let (home, datadir) = home_and_datadir();
    let start = |max_fee| {
        let flags = ["-listen=0", "-persistmempool=0", "-paytxfee=0.0002", max_fee];
        RpcNode::start(home.path(), &datadir, &flags)
    };
    let call = |node: &RpcNode, wallet: &str, method: &str, params: &str| {
        let body = format!(r#"{{"method":"{method}","params":{params},"id":1}}"#);
        let path = format!("/wallet/{wallet}");
        let reply = post(node.port, &path, Some(&cookie(&datadir)), &body);
        reply.result().trim_matches('"').to_owned()
    };
    let address = |node: &RpcNode, wallet: &str| call(node, wallet, "getnewaddress", "[]");
    let pay = |node: &RpcNode, from: &str, to: &str, amount: &str| {
        call(node, from, "sendtoaddress", &format!(r#"["{to}",{amount}]"#))
    };
    let log = || read(&debug_log(&datadir));
    // In the log of this start.
    let logged = |wallet: &str, text: &str| {
        let line = format!("[{wallet}] {text}");
        let since = Instant::now();
        while !log().rsplit("rdashd version").next().expect("a part").contains(&line) {
            assert!(since.elapsed() < Duration::from_secs(60), "{line}: {}", log());
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let node = start("-maxapsfee=0.00005879");
    for (wallet, at_start) in [("bank", false), ("w", true), ("v", true)] {
        let params = format!(r#"["{wallet}",false,false,"",false,true,{at_start}]"#);
        node.call("createwallet", &params).result();
    }
    let bank = address(&node, "bank");
    let mine = |node: &RpcNode, blocks: u32| {
        node.call("generatetoaddress", &format!(r#"[{blocks},"{bank}"]"#)).result();
    };
    let fund = |node: &RpcNode, wallet: &str, coins: u32| {
        let to = address(node, wallet);
        for _ in 0..coins {
            pay(node, "bank", &to, "1");
        }
    };
    mine(&node, 101);
    fund(&node, "w", 2);
    mine(&node, 1);
    pay(&node, "w", &bank, "0.1");
    logged("w", "Fee non-grouped = 4500, grouped = 7440, using grouped");
    fund(&node, "w", 5);
    fund(&node, "v", 5);
    mine(&node, 1);
    pay(&node, "w", &bank, "2.95");
    logged("w", "Fee non-grouped = 10380, grouped = 16260, using non-grouped");
    node.stop();

    // The node serves its commands before the wallets give the mempool what they have.
    let node = start("-maxapsfee=0.00005880");
    logged("w", "ResubmitWalletTransactions: resubmit 1 unconfirmed transactions");
    let first = pay(&node, "v", &bank, "2.95");
    logged("v", "Fee non-grouped = 10380, grouped = 16260, using grouped");
    let second = pay(&node, "v", &bank, "1");
    node.stop();

    let node = start("-maxapsfee=0.00005880");
    logged("v", "ResubmitWalletTransactions: resubmit 2 unconfirmed transactions");
    let pool = node.call("getrawmempool", "[]").result().to_owned();
    assert!(pool.contains(&first) && pool.contains(&second), "{pool}");
    node.stop();
}

/// With the wallet disabled the commands do not exist, in `help` neither, and `-wallet` is ignored.
#[test]
fn a_disabled_wallet_has_no_commands() {
    let (home, datadir) = home_and_datadir();
    let flags = ["-listen=0", "-disablewallet", "-wallet=x"];
    let node = RpcNode::start(home.path(), &datadir, &flags);
    let gone = r#"{"code":-32601,"message":"Method not found"}"#;
    assert_eq!(node.call("listwallets", "[]").error(), (404, gone));
    assert!(!node.call("help", "[]").result().contains("== Wallet =="));
    node.stop();
    let log = read(&debug_log(&datadir));
    let ignored = "parameter interaction: -disablewallet -> ignoring -wallet=x";
    assert!(log.contains(ignored) && log.contains("Wallet disabled!"), "{log}");
}

// Core: wallet/load.cpp:33-53
#[test]
fn a_wallet_directory_that_is_not_one_ends_init_with_cores_error() {
    let (home, datadir) = home_and_datadir();
    let file = home.path().join("file");
    std::fs::write(&file, "").unwrap();
    let missing = home.path().join("missing");
    for (dir, wrong) in [(&missing, "does not exist"), (&file, "is not a directory")] {
        let flag = format!("-walletdir={}", dir.display());
        let out = run_regtest(home.path(), &datadir, &["-listen=0", "-reindex", &flag]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let wanted = format!("Error: Specified -walletdir \"{}\" {wrong}\n", dir.display());
        assert!(stderr(&out).contains(&wanted), "{}", stderr(&out));
    }
    // Refused before step 6, so the reindex has wiped nothing.
    let log = read(&debug_log(&datadir));
    assert!(!log.contains("Cache configuration:"), "{log}");
}

/// The mixing client of a new wallet, over the node: `coinjoin start` lets the 1 s task try to mix,
/// which an empty wallet cannot, until `coinjoin stop`. With `-coinjoinautostart` it mixes from its
/// load on.
// Core: test/functional/rpc_coinjoin.py:117-130
#[test]
fn an_empty_wallet_has_not_enough_funds_to_mix() {
    let (home, datadir) = home_and_datadir();
    let flags = ["-listen=0", "-debug=coinjoin"];
    let node = RpcNode::start(home.path(), &datadir, &flags);
    node.call("createwallet", r#"["w",true,true,"",false,true,false]"#).result();
    node.call("generatetoaddress", &format!(r#"[2,"{}"]"#, common::net::NODE_ADDRESSES[0]))
        .result();
    wait_until("the node has synced", || {
        node.call("mnsync", r#"["next"]"#).result();
        node.call("mnsync", r#"["status"]"#).result().contains(r#""IsSynced":true"#)
    });

    let running = |wanted: bool| {
        let info = node.call("getcoinjoininfo", "[]").result().to_owned();
        assert!(info.contains(r#""enabled":true"#), "{info}");
        assert!(info.contains(&format!(r#""running":{wanted},"pending_inputs":0"#)), "{info}");
    };
    running(false);
    assert_eq!(node.call("coinjoin start", "[]").result(), r#""Mixing requested""#);
    running(true);
    let log = debug_log(&datadir);
    wait_until("a mixing pass", || read(&log).contains("Not enough funds to mix."));
    let status = node.call("coinjoin status", "[]");
    assert_eq!(status.result(), r#"["CoinJoin is idle."]"#);
    node.call("coinjoin stop", "[]").result();
    running(false);
    node.stop();
    let options =
        "multisession=0,sessions=4, rounds=4, amount=1000, denoms_goal=50, denoms_hardcap=300";
    assert!(read(&log).contains(&format!("CoinJoin: autostart=0, {options}")));

    let flags = ["-listen=0", "-wallet=w", "-coinjoinautostart", "-coinjoinrounds=5"];
    let node = RpcNode::start(home.path(), &datadir, &flags);
    let info = node.call("getcoinjoininfo", "[]").result().to_owned();
    assert!(info.contains(r#""max_rounds":5"#) && info.contains(r#""running":true"#), "{info}");
    node.stop();
    let options = options.replace("rounds=4", "rounds=5");
    let log = read(&log);
    assert!(log.contains(&format!("CoinJoin: autostart=1, {options}")));
    assert!(!log.contains("the wallet refused"), "mixing stops while the wallet is open");
}
