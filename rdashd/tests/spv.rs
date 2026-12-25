//! `rdashd -spv` against the pinned dashd (SB18 S2b): sync, a reorg, no peers, the data directory
//! and the threads; and its refusals of `-connect` and `-spvwallet`.
#![cfg(unix)]

mod common;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use common::spv::*;
use common::*;
use dash_spv::Network;
use dash_spv::chain::CheckpointManager;

/// The mainnet account-level key of key-wallet-manager's `TEST_MNEMONIC`, `m/44'/5'/0'`.
const XPUB: &str = "xpub6CYEjsU6zPM3sADS2ubu2aZeGxCm3C5KabkCpo4rkNbXGAH9M7rRUJ4E5CKiyUddmRzrSCopPzisTBrXkfCD4o577XKM9mzyZtP1Xdbizyk";
const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
    abandon abandon about";

/// The names in the network's data directory.
fn names(datadir: &Path) -> BTreeSet<String> {
    let entries = std::fs::read_dir(net(datadir)).unwrap();
    entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
}

/// The client syncs from `-connect`, stores its chain in `spv/` alone, starts again from it, and
/// follows a reorg its peer makes.
#[test]
fn syncs_restarts_and_follows_a_reorg() {
    let home = RetainedHome::new("spv-sync-");
    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let mut server = filter_server(&home, 120);
    let connect = connect(&server);
    let log = debug_log(&datadir);

    let node = spawn_until_loaded(spv(home.path(), &datadir, &[&connect]), log.clone());
    wait_synced(&log, 0, 120);
    let peers = server.peers();
    assert_eq!(peers.len(), 1, "one connection");
    let agent = peers[0].write();
    assert!(agent.contains("/rdashd:"), "{agent}");
    assert!(!net(&datadir).join("blocks").exists());
    node.stop_ok(libc::SIGTERM);

    let text = read(&log);
    let line = format!(
        "SPV mode: store {}, wallet none, peers 1 from -connect\n",
        net(&datadir).join("spv").display()
    );
    assert!(text.contains(&line), "{text}");
    assert!(!text.contains("SPV client stopped"), "{text}");
    assert!(text.trim_end().ends_with("Shutdown: done"), "{text}");
    // `wallets` comes with every new data directory, as Core's.
    let left = [".lock", "debug.log", "settings.json", "spv", "wallets"].map(str::to_owned);
    assert_eq!(names(&datadir), BTreeSet::from(left));
    assert_eq!(std::fs::read_dir(net(&datadir).join("wallets")).unwrap().count(), 0);

    // The second run starts at the stored tip and follows the peer's chain above a fork at 117.
    let from = end(&log);
    let node = spawn_until_loaded(spv(home.path(), &datadir, &[&connect]), log.clone());
    wait_synced(&log, from, 120);
    reorg(&server, 118);
    let followed = "ChainReorganized(fork=117, disconnected=3, connected=";
    wait_until(followed, || read(&log)[from..].contains(followed));
    wait_synced(&log, from, 122);
    node.stop_ok(libc::SIGTERM);
    let text = read(&log)[from..].to_owned();
    assert!(!text.contains("SPV client stopped"), "{text}");
    server.stop();
}

/// `-connect=0` and `-maxconnections=0` leave the client up with no peer, over a store that stays
/// at genesis.
#[test]
fn no_peers_leaves_the_client_idle() {
    for none in ["-connect=0", "-maxconnections=0"] {
        let (home, datadir) = home_and_datadir();
        let log = debug_log(&datadir);
        let node = spawn_until_loaded(spv(home.path(), &datadir, &[none]), log.clone());
        // Long enough for two liveness ticks and a dial round.
        std::thread::sleep(std::time::Duration::from_secs(5));
        node.stop_ok(libc::SIGTERM);
        let text = read(&log);
        assert!(text.contains(", wallet none, peers none\n"), "{none}: {text}");
        for event in ["PeerConnected", "SPV client stopped", "BlockHeadersStored(tip=1"] {
            assert!(!text.contains(event), "{none}: {event}: {text}");
        }
    }
}

/// Every thread of a syncing node: the fixed ones, two SPV workers and at most two blocking
/// threads. `RDASHD_PROD_BIN` names a production binary to run by hand instead of the
/// test build's, whose features differ.
#[cfg(target_os = "linux")]
#[test]
fn threads_stay_within_the_bound() {
    const FIXED: [&str; 6] =
        ["d-scheduler", "http", "httpworker.0", "httpworker.1", "rdashd", "signals"];
    let home = RetainedHome::new("spv-threads-");
    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let mut server = filter_server(&home, 120);
    let log = debug_log(&datadir);
    let connect = connect(&server);
    let flags = ["-spv", "-debug=net", "-printtoconsole=0", "-rpcthreads=2", &connect];
    let binary = std::env::var("RDASHD_PROD_BIN").unwrap_or_else(|_| RDASHD.to_owned());
    let cmd = regtest_on(Path::new(&binary), home.path(), &datadir, &flags);
    let node = spawn_until_loaded(cmd, log.clone());

    let tasks = format!("/proc/{}/task", node.id());
    let (mut reorged, mut most) = (false, Vec::new());
    wait_until("the reorg's sync", || {
        let mut threads: Vec<String> = std::fs::read_dir(&tasks)
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.unwrap().path().join("comm")).ok())
            .map(|name| name.trim_end().to_owned())
            .collect();
        if threads.len() > most.len() {
            threads.sort();
            most = threads;
        }
        let text = read(&log);
        if !reorged && text.contains("FiltersSyncComplete(tip=120)") {
            reorg(&server, 118);
            reorged = true;
        }
        text.contains("FiltersSyncComplete(tip=122)")
    });
    let (spv, fixed): (Vec<&str>, Vec<&str>) =
        most.iter().map(String::as_str).partition(|name| *name == "spv");
    assert!((3..=4).contains(&spv.len()), "{most:?}");
    assert_eq!(fixed, FIXED, "{most:?}");
    node.stop_ok(libc::SIGTERM);
    server.stop();
}

/// A run `-spv` refuses, and its error.
fn refusal(home: &Path, datadir: &Path, extra: &[&str]) -> String {
    let out = output(spv(home, datadir, extra));
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{extra:?}: {text}");
    text
}

/// A refused option ends the process with one line, before anything of either mode is in the data
/// directory. The first two show that the refusal comes before Core's own check of an option.
#[test]
fn refused_options_leave_nothing_behind() {
    let (home, datadir) = home_and_datadir();
    let no_undo = "an SPV node keeps no blocks or undo data.";
    let no_blocks = "an SPV node keeps no blocks or chainstate.";
    let not_yet = "the SPV client does not honour it yet.";
    let cases: [(&[&str], &str, &str); 7] = [
        (&["-txindex=1", "-peertimeout=0"], "-txindex", no_undo),
        (&["-prune=1", "-peertimeout=0"], "-prune", no_blocks),
        (&["-txindex=1"], "-txindex", no_undo),
        (&["-prune=1"], "-prune", no_blocks),
        (&["-listen=1"], "-listen", "an SPV node takes no inbound connections."),
        (&["-proxy=127.0.0.1:9050"], "-proxy", not_yet),
        (&["-reindex"], "-reindex", no_blocks),
    ];
    for (extra, option, why) in cases {
        let text = refusal(home.path(), &datadir, extra);
        assert_eq!(text, format!("Error: {option} cannot be used with -spv: {why}\n"));
    }
    let wallet = run_regtest(home.path(), &datadir, &["-spvwallet=f"]);
    assert_eq!(stderr(&wallet), "Error: -spvwallet requires -spv.\n");
    assert_eq!(wallet.status.code(), Some(1));

    let masternode = "-masternodeblsprivkey cannot be used with -spv: a masternode must run a full \
        node.";
    let governance = "-disablegovernance=0 cannot be used with -spv: governance needs a full node.";
    for (extra, line) in
        [("-masternodeblsprivkey=00", masternode), ("-disablegovernance=0", governance)]
    {
        let out = output(idle_testnet(home.path(), &datadir, &[extra]));
        assert_eq!(stderr(&out), format!("Error: {line}\n"));
        assert_eq!(out.status.code(), Some(1), "{extra}");
    }
    // Without `-connect`, so not through `idle_testnet`.
    let args = ["-testnet", &datadir_arg(&datadir), "-spv", "-dnsseed=0"];
    let seeds = "without -connect the SPV client always uses the built-in and DNS seeds.";
    let out = run(home.path(), &args);
    assert_eq!(stderr(&out), format!("Error: -dnsseed=0 cannot be used with -spv: {seeds}\n"));
    assert_eq!(out.status.code(), Some(1));

    let left: Vec<_> = tree(&datadir).into_keys().collect();
    let made = |name: &str| left.iter().any(|path| path.ends_with(name));
    assert!(!["spv", "spv.lock", "blocks", "chainstate"].into_iter().any(made), "{left:?}");
}

#[test]
fn refuses_a_connect_name_it_cannot_reach() {
    let (home, datadir) = home_and_datadir();
    for name in [
        "pg6mmjiyjmcrsslvykfwnntlaru7p5svn6y2ymmju6nubxndf4pscryd.onion",
        "ukeu3k5oycgaauneqgtnvselmt4yemvoilkln7jpvamvfx7dnkdq.b32.i2p:0",
    ] {
        for dns in ["-dns=1", "-dns=0"] {
            let text = refusal(home.path(), &datadir, &[dns, &format!("-connect={name}")]);
            let why = "the SPV client has no proxy for .onion and I2P names";
            let expected = format!("Error: Cannot connect to -connect address: {name} ({why})\n");
            assert_eq!(text, expected, "{dns}");
        }
    }
    let text = refusal(home.path(), &datadir, &["-connect=nope.invalid"]);
    assert_eq!(text, "Error: Cannot resolve -connect address: nope.invalid\n");
    assert!(read(&debug_log(&datadir)).trim_end().ends_with("Shutdown: done"));
    assert!(!net(&datadir).join("blocks").exists());
}

/// `-spvwallet` takes an account xpub or, on regtest, a mnemonic, and refuses the rest.
#[test]
fn spvwallet_files_load_or_are_refused() {
    let (home, datadir) = home_and_datadir();
    let dir = net(&datadir);
    std::fs::create_dir_all(dir.join("wallets")).unwrap();
    let file = |name: &str, text: &str, mode: u32| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path.display().to_string()
    };
    let log = debug_log(&datadir);
    let words = format!("# test words\n{MNEMONIC}\nbirth=5\n");
    for (name, text, mode) in
        [("watch", TPUB, 0o644), ("keys", &*words, 0o600), ("crlf", &format!("{TPUB} \r\n"), 0o644)]
    {
        let path = file(name, text, mode);
        let from = if log.exists() {
            end(&log)
        } else {
            0
        };
        let wallet = format!("-spvwallet={name}");
        let cmd = spv(home.path(), &datadir, &["-connect=0", &wallet]);
        spawn_until_loaded(cmd, log.clone()).stop_ok(libc::SIGTERM);
        let text = read(&log)[from..].to_owned();
        assert!(text.contains(&format!(", wallet {path}, peers none\n")), "{text}");
        assert!(!text.contains(TPUB) && !text.contains(MNEMONIC), "the log quotes the file");
    }

    let shared = file("shared", &words, 0o640);
    let wrong = file("wrong", XPUB, 0o600);
    let empty = file("empty", "# nothing\n", 0o600);
    let inside = dir.join("wallets");
    file("wallets/key", TPUB, 0o600);
    for (name, error) in [
        ("shared", format!("-spvwallet {shared} is readable by other users")),
        (
            "wrong",
            format!("-spvwallet {wrong} holds a mainnet (xpub) key; the node runs on regtest."),
        ),
        ("empty", format!("-spvwallet {empty}: the file holds no key")),
        ("wallets/key", format!("-spvwallet must not point into {}.", inside.display())),
    ] {
        let wallet = format!("-spvwallet={name}");
        let text = refusal(home.path(), &datadir, &["-connect=0", &wallet]);
        assert_eq!(text, format!("Error: {error}\n"), "{name}");
    }

    // Keys are for regtest; an xpub is for any chain, here refused only for its network.
    let test_dir = datadir.join("testnet3");
    std::fs::create_dir_all(&test_dir).unwrap();
    for (text, error) in [
        (&*words, "-spvwallet with keys is not supported on test chain.".to_owned()),
        (
            XPUB,
            format!(
                "-spvwallet {} holds a mainnet (xpub) key; the node runs on test.",
                test_dir.join("w").display()
            ),
        ),
    ] {
        std::fs::write(test_dir.join("w"), text).unwrap();
        let out = output(idle_testnet(home.path(), &datadir, &["-spvwallet=w"]));
        assert_eq!(stderr(&out), format!("Error: {error}\n"));
        assert_eq!(out.status.code(), Some(1));
    }
}

/// A testnet store starts at the newest anchor its first run chose. A wallet with no birth height
/// is scanned from there with a warning, on that run and the later ones; one born below it is
/// refused, one above it is served.
#[test]
fn a_wallet_older_than_the_store_is_refused_or_warned_of() {
    let (home, datadir) = home_and_datadir();
    let dir = datadir.join("testnet3");
    std::fs::create_dir_all(&dir).unwrap();
    let (log, wallet, store) = (dir.join("debug.log"), dir.join("w"), dir.join("spv"));
    let run = || idle_testnet(home.path(), &datadir, &["-spvwallet=w"]);
    let served = || stderr(&spawn_until_loaded(run(), log.clone()).stop_ok(libc::SIGTERM));

    std::fs::write(&wallet, TPUB).unwrap();
    let warning = served();
    let start: u32 = warning
        .strip_prefix(&format!(
            "Warning: -spvwallet {} gives no birth height: payments before block ",
            wallet.display()
        ))
        .and_then(|rest| {
            rest.strip_suffix(&format!(
                " are not found. To find them, add a line birth=<height> to it and delete {}.\n",
                store.display()
            ))
        })
        .and_then(|start| start.parse().ok())
        .unwrap_or_else(|| panic!("{warning}"));
    let mut checkpoints = CheckpointManager::for_network(Network::Testnet).checkpoints();
    assert!(start > 7 && checkpoints.any(|c| c.height() == start), "{start}");
    assert_eq!(served(), warning);

    // The headers kept below the anchor start 24 blocks before it.
    for birth in [7, start - 25, start - 1] {
        std::fs::write(&wallet, format!("{TPUB}\nbirth={birth}\n")).unwrap();
        let out = output(run());
        assert_eq!(out.status.code(), Some(1), "{birth}");
        let refusal = format!(
            "Error: -spvwallet {}'s birth height {birth} is below the SPV store's start {start}; \
             delete {} to resync\n",
            wallet.display(),
            store.display()
        );
        assert_eq!(stderr(&out), refusal);
    }
    std::fs::write(&wallet, format!("{TPUB}\nbirth={start}\n")).unwrap();
    assert_eq!(served(), "");
}

/// `-spv` is in plain `-help`; `-spvwallet` stays in `-help-debug` only.
#[test]
fn help_lists_spv_and_only_help_debug_lists_spvwallet() {
    let home = tempfile::tempdir().unwrap();
    let (help, debug) = (
        stdout(&run(home.path(), &["-help"])),
        stdout(&run(home.path(), &["-help", "-help-debug"])),
    );
    assert!(help.contains("\n  -spv\n"), "{help}");
    assert!(debug.contains("\n  -spv\n"), "{debug}");
    assert!(!help.contains("\n  -spvwallet=<file>\n"), "{help}");
    assert!(debug.contains("\n  -spvwallet=<file>\n"), "{debug}");
}
