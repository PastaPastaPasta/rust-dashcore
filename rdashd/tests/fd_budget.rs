//! The descriptor budget under a low `RLIMIT_NOFILE`: Core's `-maxconnections` sizing with the
//! databases' floors, the live-copy profile's forced flushes, which add level-0 table files that
//! no compaction merges, and a node with every index.
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use common::*;

/// `cmd` with its soft and hard `RLIMIT_NOFILE` at `limit`.
fn with_nofile(mut cmd: Command, limit: libc::rlim_t) -> Command {
    // SAFETY: the closure runs in the forked child before exec and calls only setrlimit, which is
    // async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            let lim = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// rdashd on regtest in `datadir` under `limit`, with `extra`, started and serving RPC.
fn start_limited(home: &Path, datadir: &Path, limit: libc::rlim_t, extra: &[&str]) -> RpcNode {
    let (node, port) = start_on_free_port(datadir, free_port, |port| {
        let rpcport = format!("-rpcport={port}");
        let args = [&["-printtoconsole=0", rpcport.as_str()], extra].concat();
        with_nofile(regtest(home, datadir, &args), limit)
    });
    RpcNode {
        node,
        port,
        datadir: datadir.to_owned(),
    }
}

/// The values of the "RocksDB using max_open_files=" lines in `log`.
fn max_open_files(log: &str) -> Vec<u32> {
    log.lines()
        .filter_map(|l| l.split("RocksDB using max_open_files=").nth(1))
        .map(|rest| rest.split(' ').next().unwrap().parse().unwrap())
        .collect()
}

/// At a limit of 300 a plain node (the chainstate, isdb, quorumdb, recsigdb, txindex and the
/// governance collateral index) keeps 93 descriptors for its databases' floors and 16 for RPC:
/// 300 - 1 - 159 - 93 - 16 = 31 connections, with Core's warning; each database opens with RocksDB's floor of 20.
#[test]
fn a_low_limit_gives_connections_to_the_database_floors() {
    let (home, datadir) = home_and_datadir();
    let node = start_limited(home.path(), &datadir, 300, &["-debug=leveldb"]);
    let log = read(&debug_log(&datadir));
    assert!(
        log.contains("Using at most 31 automatic connections (300 file descriptors available)"),
        "{log}"
    );
    assert!(
        log.contains("Reducing -maxconnections from 125 to 31, because of system limitations."),
        "{log}"
    );
    assert_eq!(max_open_files(&log), [20; 6], "{log}");
    node.stop();
}

/// A limit of 300 has 16 places for RPC. With connections that ask for nothing in 15 of them, 40
/// callers at once get their answers one after the other, and the log says once that callers wait.
#[test]
fn more_callers_than_places_are_all_served() {
    let (home, datadir) = home_and_datadir();
    let node = start_limited(home.path(), &datadir, 300, &["-rpcservertimeout=600"]);
    let _silent: Vec<_> =
        (0..15).map(|_| std::net::TcpStream::connect(("127.0.0.1", node.port)).unwrap()).collect();
    std::thread::scope(|scope| {
        for _ in 0..40 {
            scope.spawn(|| {
                let reply = node.call("getblockhash", "[0]");
                assert_eq!(reply.status, 200, "{}", reply.body);
            });
        }
    });
    let log = read(&debug_log(&datadir));
    let waits = "WARNING: all 16 places for RPC connections are taken";
    assert_eq!(log.matches(waits).count(), 1, "{log}");
    node.stop();
    assert!(!read(&debug_log(&datadir)).to_lowercase().contains("too many open files"));
}

/// Under Core's minimum plus the floors (243 for a plain node), init fails with Core's text.
#[test]
fn under_the_database_floors_init_fails() {
    let (home, datadir) = home_and_datadir();
    let out = output(with_nofile(regtest(home.path(), &datadir, &["-printtoconsole=0"]), 242));
    assert_ne!(out.status.code(), Some(0));
    assert!(stderr(&out).contains("Not enough file descriptors available."), "{}", stderr(&out));
}

/// Each `gettxoutsetinfo` is a forced flush, and on the live-copy profile each adds level-0
/// table files that stay, and its scan opens them: without a bound, 4 more descriptors a round.
/// At a limit of 512 the chainstate keeps at most its share open (60 table files, a multiple
/// of its 2 shards), so the node outlives far more table files than the limit allows open.
#[test]
fn forced_flushes_under_a_low_limit_stay_within_it() {
    const LIMIT: usize = 512;
    let (home, datadir) = home_and_datadir();
    let node = start_limited(home.path(), &datadir, LIMIT as libc::rlim_t, &["-debug=leveldb"]);
    let fd_dir = format!("/proc/{}/fd", node.node.id());
    let chainstate = net(&datadir).join("chainstate").canonicalize().unwrap();
    let mut most = 0;
    for round in 0..150 {
        let mined = node.call("generatetodescriptor", r#"[1, "raw(51)"]"#);
        assert_eq!(mined.status, 200, "round {round}: {}", mined.body);
        let stats = node.call("gettxoutsetinfo", "[]");
        assert_eq!(stats.status, 200, "round {round}: {}", stats.body);
        let tables = std::fs::read_dir(&fd_dir)
            .unwrap()
            .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
            .filter(|t| t.starts_with(&chainstate) && t.extension().is_some_and(|x| x == "sst"))
            .count();
        most = most.max(tables);
    }
    assert!((1..=60).contains(&most), "{most} chainstate table files open between RPCs");
    let tables = std::fs::read_dir(net(&datadir).join("chainstate"))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".sst"))
        .count();
    let log = read(&debug_log(&datadir));
    assert_eq!(max_open_files(&log)[0], 70, "{log}");
    assert!(tables > 70, "{tables} table files");
    node.stop();
}

/// With every index on, a limit of 1,024 leaves the chainstate what the floors, 128 RPC
/// connections and the spare ones don't take.
#[test]
fn every_index_is_read_under_a_low_limit() {
    read_every_index(1024, [330, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20]);
}

/// A limit of 4,096 has room for the address index and some more for the spent index, beside the
/// first shares and 1,348 RPC connections.
#[test]
fn every_index_is_read_under_a_middle_limit() {
    read_every_index(4096, [522, 64, 64, 64, 64, 64, 970, 64, 346, 64, 64]);
}

/// Starts a node with every index at `limit`, reads the six optional ones with many callers at
/// once, and starts it again over their rows.
/// `files` is RocksDB's `max_open_files` for each database, in the order they open.
fn read_every_index(limit: libc::rlim_t, files: [u32; 11]) {
    const ADDRESS: &str = "yWziQMcwmKjRdzi7eWjwiQX8EjWcd6dSg6";
    let (home, datadir) = home_and_datadir();
    let args = [
        "-debug=leveldb",
        "-txindex=1",
        "-addressindex=1",
        "-spentindex=1",
        "-timestampindex=1",
        "-blockfilterindex=1",
        "-coinstatsindex=1",
    ];
    let node = start_limited(home.path(), &datadir, limit, &args);
    let blocks = 30;
    let mined = node.call("generatetoaddress", &format!(r#"[{blocks}, "{ADDRESS}"]"#));
    assert_eq!(mined.status, 200, "{}", mined.body);
    let synced = |node: &RpcNode| {
        wait_until("the indexes", || {
            let info = node.call("getindexinfo", "[]").body;
            info.matches(r#""synced":true"#).count() == 7
                && info.matches(&format!(r#""best_block_height":{blocks}"#)).count() == 7
        })
    };
    synced(&node);
    let addresses = format!(r#"[{{"addresses":["{ADDRESS}"]}}]"#);
    std::thread::scope(|scope| {
        for caller in 0..16 {
            let (node, addresses) = (&node, &addresses);
            scope.spawn(move || {
                let read = |method: &str, params: &str| {
                    let reply = node.call(method, params);
                    assert_eq!(reply.status, 200, "{method} {params}: {}", reply.body);
                    reply.body
                };
                for i in 0..blocks {
                    let height = (caller * 7 + i) % blocks + 1;
                    let hash = result_text(&read("getblockhash", &format!("[{height}]")));
                    let block = read("getblock", &format!(r#"["{hash}"]"#));
                    let txid = block.split(r#""tx":[""#).nth(1).unwrap()[..64].to_owned();
                    read("getrawtransaction", &format!(r#"["{txid}", 1]"#));
                    read("getblockfilter", &format!(r#"["{hash}"]"#));
                    read("gettxoutsetinfo", &format!(r#"["none", {height}]"#));
                    read("getblockhashes", "[2000000000, 0]");
                    for method in ["getaddresstxids", "getaddressbalance", "getaddressutxos"] {
                        read(method, addresses);
                    }
                    let spent = format!(r#"[{{"txid":"{txid}","index":0}}]"#);
                    let reply = node.call("getspentinfo", &spent).body;
                    assert!(reply.contains("Unable to get spent info"), "{reply}");
                }
            });
        }
    });
    let log = read(&debug_log(&datadir));
    let connections = format!("Using at most 125 automatic connections ({limit} ");
    assert!(log.contains(&connections), "{log}");
    assert_eq!(max_open_files(&log), files);
    let unspent = node.call("getaddressutxos", &addresses).body;
    assert_eq!(unspent.matches(r#""txid":"#).count(), blocks, "{unspent}");
    node.stop();

    let node = start_limited(home.path(), &datadir, limit, &args);
    synced(&node);
    assert_eq!(node.call("getaddressutxos", &addresses).body, unspent);
    node.stop();
    let log = read(&debug_log(&datadir));
    assert!(!log.to_lowercase().contains("too many open files"), "{log}");
}

/// The string that is the `result` of `reply`.
fn result_text(reply: &str) -> String {
    reply.split(r#""result":""#).nth(1).unwrap().split('"').next().unwrap().to_owned()
}
