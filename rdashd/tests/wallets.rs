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

/// The names of the wallets' threads, and the files the process has open under a `wallets`
/// directory.
fn threads_and_wallet_files(pid: u32) -> (Vec<String>, Vec<PathBuf>) {
    let list = |what: &str| std::fs::read_dir(format!("/proc/{pid}/{what}")).unwrap().flatten();
    let mut threads: Vec<_> = list("task")
        .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
        .map(|name| name.trim_end().to_owned())
        .filter(|name| name.contains("wallet"))
        .collect();
    threads.sort();
    let files = list("fd").filter_map(|fd| std::fs::read_link(fd.path()).ok());
    let files = files.filter(|file| file.iter().any(|part| part == "wallets"));
    (threads, files.collect())
}

/// Without a loaded wallet the node has its wallet commands, the thread of their timers and nothing
/// else: no file, before a wallet was loaded and after it is gone. A wallet created to load on
/// startup is there after a restart, until it is unloaded for good.
#[test]
fn wallets_cost_nothing_until_loaded_and_come_back_after_a_restart() {
    let (home, datadir) = home_and_datadir();
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    assert_eq!(node.call("listwallets", "[]").result(), "[]");
    assert_eq!(node.call("getwalletinfo", "[]").error(), (500, NO_WALLET));
    let (threads, files) = threads_and_wallet_files(node.node.id());
    assert_eq!(threads, ["d-wallet-timer"]);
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
    let (_, files) = threads_and_wallet_files(node.node.id());
    assert!(files.iter().any(|file| file.iter().any(|part| part == "kept")), "{files:?}");
    node.stop();

    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    assert_eq!(node.call("listwallets", "[]").result(), r#"["kept"]"#);
    assert!(node.call("getwalletinfo", "[]").result().contains(r#""walletname":"kept""#));
    node.call("unloadwallet", r#"["kept",false]"#).result();
    // The kernel wakes who joins a thread before it takes the thread out of /proc.
    let since = Instant::now();
    let (threads, files) = loop {
        let (threads, files) = threads_and_wallet_files(node.node.id());
        if threads.len() == 1 || since.elapsed() > Duration::from_secs(10) {
            break (threads, files);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(threads, ["d-wallet-timer"]);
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

/// What `-mnemonic`, `-mnemonicpassphrase` and `-hdseed` give to a wallet that is created with a
/// passphrase is in no file of the node in clear, its log and what it prints included.
#[test]
fn a_given_seed_is_not_in_clear() {
    let words = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    let (more, passphrase) = ("a mnemonic's passphrase", "a wallet's passphrase");
    let seed = "f0e1d2c3b4a5968778695a4b3c2d1e0f";
    let bytes = seed.as_bytes().chunks(2).map(|hex| std::str::from_utf8(hex).unwrap());
    let bytes: Vec<_> = bytes.map(|hex| u8::from_str_radix(hex, 16).unwrap()).collect();
    let given = [format!("-mnemonic={words}"), format!("-mnemonicpassphrase={more}")];
    let given_seed = [format!("-hdseed={seed}")];
    for (given, descriptors, kept) in
        [(&given[..], true, words), (&given[..], false, words), (&given_seed[..], false, seed)]
    {
        let (home, datadir) = home_and_datadir();
        let flags = ["-listen=0", "-debug=1"].into_iter().chain(given.iter().map(String::as_str));
        let node = RpcNode::start(home.path(), &datadir, &flags.collect::<Vec<_>>());
        let export = if descriptors {
            ("listdescriptors", "[true]")
        } else {
            ("dumphdinfo", "[]")
        };
        let make = |name: &str, passphrase: &str| {
            let params =
                format!(r#"["{name}",false,false,"{passphrase}",false,{descriptors},false]"#);
            node.call("createwallet", &params).result();
        };
        make("sealed", passphrase);
        node.call("walletpassphrase", &format!(r#"["{passphrase}",100]"#)).result();
        assert!(node.call(export.0, export.1).result().contains(kept));
        node.call("unloadwallet", r#"["sealed"]"#).result();
        make("clear", "");
        let output = node.stop();

        let secrets = [words, "sausage", more, passphrase, seed].map(str::as_bytes);
        let secrets: Vec<_> = secrets.into_iter().chain([&bytes[..]]).collect();
        let has_secret = |text: &[u8]| {
            secrets.iter().any(|secret| text.windows(secret.len()).any(|part| part == *secret))
        };
        assert!(!has_secret(&output.stdout) && !has_secret(&output.stderr));
        let (mut dirs, mut in_clear) = (vec![home.path().to_owned()], vec![]);
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    dirs.push(entry.path());
                } else if kind.is_file() && has_secret(&std::fs::read(entry.path()).unwrap()) {
                    in_clear.push(entry.path());
                }
            }
        }
        assert_eq!(in_clear, [datadir.join("regtest/wallets/clear/wallet.dat")]);
    }
}

/// A wallet that is loaded at the start of a reindex, when the node has no block yet, has the same
/// transactions and coins once the blocks are back.
#[test]
fn a_wallet_goes_through_a_reindex() {
    let (home, datadir) = home_and_datadir();
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0"]);
    node.call("createwallet", r#"["w",false,false,"",false,true,true]"#).result();
    let address = node.call("getnewaddress", "[]").result().to_owned();
    node.call("generatetoaddress", &format!("[103,{address}]")).result();
    let state = |node: &RpcNode| {
        node.call("syncwithvalidationinterfacequeue", "[]").result();
        let calls =
            [("getbalances", "[]"), ("listunspent", "[]"), ("listtransactions", r#"["*",200]"#)];
        calls.map(|(method, params)| node.call(method, params).result().to_owned())
    };
    let before = state(&node);
    node.stop();

    let node = RpcNode::start(home.path(), &datadir, &["-listen=0", "-reindex"]);
    wait_until("the blocks are back", || {
        read(&debug_log(&datadir)).contains("Reindexing finished")
            && node.call("getblockcount", "[]").result() == "103"
    });
    assert_eq!(state(&node), before);
    node.stop();
}

/// The command of `-signer` makes a wallet and shows its addresses, on the node's chain.
#[test]
fn a_signing_device_makes_a_wallet_and_shows_an_address() {
    let (home, datadir) = home_and_datadir();
    let device = home.path().join("device.sh");
    // The key of the mock device in Core's functional tests (`mocks/signer.py`).
    let text = r#"[ "$1" = enumerate ] && echo '[{"fingerprint":"00000001"}]' && exit
[ "$1 $2 $3 $4" = '--fingerprint 00000001 --chain regtest' ] || exit 9
[ $5 = displayaddress ] && echo "$7" > "$0.shown" && echo '{}' && exit
cat <<'E'
{"receive":["pkh([00000001/44'/1'/0']tpubD6NzVbkrYhZ4WaWSyoBvQwbpLkojyoTZPRsgXELWz3Popb3qkjcJyJUGLnL4qHHoQvao8ESaAstxYSnhyswJ76uZPStJRJCTKvosUCJZL5B/0/*)"],"internal":[]}
E
"#;
    std::fs::write(&device, text).unwrap();
    let signer = format!("-signer=sh {}", device.display());
    let node = RpcNode::start(home.path(), &datadir, &["-listen=0", &signer]);
    node.call("createwallet", r#"["hww",true,false,"",false,true,false,true]"#).result();
    let address = r#""yg8pCsowDbY7PbJMthTi4xkkmhNfcNNdHV""#;
    assert_eq!(node.call("getnewaddress", "[]").result(), address);
    let shown = node.call("walletdisplayaddress", &format!("[{address}]"));
    assert_eq!(shown.result(), format!(r#"{{"address":{address}}}"#));
    let descriptor = read(&home.path().join("device.sh.shown"));
    assert!(descriptor.starts_with("pkh([00000001/44h/1h/0h/0/0]"), "{descriptor}");
    node.stop();
}

/// A restored backup finds what was paid after it. With the block filter index its scan reads the
/// blocks that pay the wallet and no others: the pool is small, since each script that a filter is
/// asked for can match by chance.
// Core: test/functional/wallet_fast_rescan.py
#[test]
fn a_restored_wallet_is_scanned_through_the_block_filters() {
    let (home, datadir) = home_and_datadir();
    let flags = ["-listen=0", "-blockfilterindex=1", "-debug=scan", "-keypool=1"];
    let node = RpcNode::start(home.path(), &datadir, &flags);
    node.call("createwallet", r#"["w",false,false,"",false,true,false]"#).result();
    let address = node.call("getnewaddress", "[]").result().to_owned();
    let backup = home.path().join("w.bak");
    node.call("backupwallet", &format!(r#"["{}"]"#, backup.display())).result();
    let nobody = format!(r#""{}""#, common::net::NODE_ADDRESSES[0]);
    for (blocks, to) in [(1, &address), (5, &nobody), (1, &address), (1, &nobody)] {
        node.call("generatetoaddress", &format!(r#"[{blocks},{to}]"#)).result();
    }
    wait_until("the index has the filters of every block", || {
        let info = node.call("getindexinfo", "[]").result().to_owned();
        info.contains(r#""synced":true,"best_block_height":8"#)
    });
    node.call("unloadwallet", r#"["w"]"#).result();
    node.call("restorewallet", &format!(r#"["again","{}"]"#, backup.display())).result();
    let info = node.call("getwalletinfo", "[]").result().to_owned();
    assert!(info.contains(r#""walletname":"again""#) && info.contains(r#""txcount":2"#), "{info}");
    node.stop();

    let log = read(&debug_log(&datadir));
    let (_, scan) = log.rsplit_once("fast variant using block filters").expect("the scan is fast");
    let read: Vec<&str> = scan.lines().filter(|line| line.contains("Fast rescan: ")).collect();
    assert_eq!(read.len(), 2, "{log}");
    for (line, height) in read.iter().zip([1, 7]) {
        assert!(line.contains(&format!("inspect block {height} [")), "{line}");
        assert!(line.ends_with("(filter matched)"), "{line}");
    }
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
