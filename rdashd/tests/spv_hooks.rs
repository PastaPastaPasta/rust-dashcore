//! The ways an SPV client dies under `rdashd -spv` (SB18 S2b), injected through the `test-hooks`
//! feature (`src/test_hooks.rs`): each ends the node with exit status 1 and a
//! `*** SPV client stopped` line, and the next run opens the store. Run by
//! `cargo test -p rdashd --features test-hooks --test spv_hooks`.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::net::Node;
use common::spv::*;
use common::*;

const STOPPED: &str = "*** SPV client stopped: ";

fn hooked(mut cmd: Command, hook: &str) -> Command {
    cmd.env("RDASHD_TEST_HOOK", hook);
    cmd
}

/// A run with `hook` against `server`, to its own exit. Status 1 is an abort's. For a store write's
/// fault the server mines, so the client has a header step to take after it.
fn run_hook(home: &Path, datadir: &Path, server: &Node, hook: &str) -> Output {
    let cmd = hooked(spv(home, datadir, &[&connect(server)]), hook);
    let mut running = Running::spawn(cmd, debug_log(datadir));
    wait_until(&format!("{hook}'s exit"), || {
        if hook.ends_with("-write") {
            server.generate(1);
        }
        running.exited()
    });
    let out = running.wait();
    assert_eq!(out.status.code(), Some(1), "{hook}: {}", stderr(&out));
    out
}

/// The lines of `text` that say the client stopped.
fn stopped(text: &str) -> Vec<&str> {
    text.lines().filter_map(|line| line.split_once(STOPPED)).map(|(_, cause)| cause).collect()
}

/// The next run opens the store the last one left, syncs and stops cleanly.
fn restarts(home: &Path, datadir: &Path, server: &Node, height: i64) {
    let log = debug_log(datadir);
    let from = end(&log);
    let node = spawn_until_loaded(spv(home, datadir, &[&connect(server)]), log.clone());
    wait_synced(&log, from, height);
    node.stop_ok(libc::SIGTERM);
    let text = read(&log)[from..].to_owned();
    assert!(stopped(&text).is_empty(), "{text}");
    assert!(!net(datadir).join("spv.lock").exists(), "a clean stop");
}

/// T-FAILSTOP: the client's own faults, seen by `on_error`, the panic hook or the liveness job.
#[test]
fn a_dead_client_ends_the_node() {
    let home = RetainedHome::new("spv-failstop-");
    let mut server = filter_server(&home, 60);
    for (hook, source, cause) in [
        ("spv-store-write", "", "fault hook StoreWrite"),
        ("spv-header-write", "a header step: ", "fault hook HeaderWrite"),
        ("spv-net-write", "NetStore write failed: peers.dat: ", "fault hook NetWrite"),
        ("spv-task-panic", "", "fault hook ManagerTick"),
        ("spv-latch", "", "test-hooks: injected latch"),
        ("spv-main-panic", "", "test-hooks: injected panic"),
    ] {
        let datadir = home.path().join(hook);
        private_dir(&datadir);
        run_hook(home.path(), &datadir, &server, hook);
        let text = read(&debug_log(&datadir));
        let causes = stopped(&text);
        assert_eq!(causes.len(), 1, "{hook}: {text}");
        let first = causes[0];
        assert!(first.starts_with(source) && first.contains(cause), "{hook}: {first}");
        assert!(text.trim_end().ends_with("Shutdown: done"), "{hook}: {text}");
        assert!(!net(&datadir).join("rdashd.pid").exists(), "{hook}");
        restarts(home.path(), &datadir, &server, server.block_count());
    }
    server.stop();
}

/// A panic in the host's shutdown, once the client has stopped, still runs the rest of it: the
/// runtime, the scheduler, the pid file and the lock.
#[test]
fn a_panic_in_shutdown_finishes_it() {
    let home = RetainedHome::new("spv-shutdown-");
    let mut server = filter_server(&home, 20);
    for (hook, line, count) in [
        ("spv-shutdown-panic", "test-hooks: injected shutdown panic", 1),
        ("spv-stop-flush", "*** Failed to flush the SPV store: ", 0),
    ] {
        let datadir = home.path().join(hook);
        private_dir(&datadir);
        let log = debug_log(&datadir);
        let cmd = hooked(spv(home.path(), &datadir, &[&connect(&server)]), hook);
        let node = spawn_until_loaded(cmd, log.clone());
        wait_synced(&log, 0, 20);
        let out = node.stop(libc::SIGTERM);
        assert_eq!(out.status.code(), Some(1), "{hook}: {}", stderr(&out));
        let text = read(&log);
        assert!(text.contains(line), "{hook}: {text}");
        assert_eq!(stopped(&text).len(), count, "{hook}: {text}");
        assert_eq!(text.matches("Shutdown: done").count(), 1, "{hook}: {text}");
        assert!(text.trim_end().ends_with("Shutdown: done"), "{hook}: {text}");
        assert!(!net(&datadir).join("rdashd.pid").exists(), "{hook}");
        restarts(home.path(), &datadir, &server, 20);
    }
    server.stop();
}

/// A panic before the log opens: its line is on stderr, and nothing was written.
#[test]
fn an_early_main_panic_is_reported_on_stderr() {
    let (home, datadir) = home_and_datadir();
    let out = output(hooked(spv(home.path(), &datadir, &["-connect=0"]), "spv-main-panic-early"));
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(stopped(&text), ["panic: test-hooks: injected early panic"], "{text}");
    let log = debug_log(&datadir);
    let node = spawn_until_loaded(spv(home.path(), &datadir, &["-connect=0"]), log);
    node.stop_ok(libc::SIGTERM);
}

/// A start refused after the client was built shuts it down as a running one: a stop that takes
/// longer than one step of the wait is waited for, not taken for a stalled runtime.
#[test]
fn a_failed_start_waits_for_a_slow_stop() {
    let (home, datadir) = home_and_datadir();
    let dir = datadir.join("testnet3");
    let log = dir.join("debug.log");
    let run = |wallet: &[&str]| idle_testnet(home.path(), &datadir, wallet);
    spawn_until_loaded(run(&[]), log.clone()).stop_ok(libc::SIGTERM);

    std::fs::write(dir.join("old"), format!("{TPUB}\nbirth=7\n")).unwrap();
    let from = end(&log);
    let started = Instant::now();
    let out = output(hooked(run(&["-spvwallet=old"]), "spv-slow-stop"));
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(1));
    let text = stderr(&out);
    assert!(text.contains("'s birth height 7 is below the SPV store's start "), "{text}");
    assert!(took >= Duration::from_secs(12), "{took:?}");
    let text = read(&log)[from..].to_owned();
    assert!(!text.contains("Failed to flush"), "{text}");
    assert!(text.trim_end().ends_with("Shutdown: done"), "{text}");
    assert!(!dir.join("spv.lock").exists(), "a clean stop");
}

/// With every worker blocked, only the liveness job can see the client is dead. Shutdown doesn't
/// wait for them: the store stays unflushed, its lock file stays behind, and the next run takes
/// it over.
#[test]
fn a_stalled_runtime_ends_the_node() {
    let home = RetainedHome::new("spv-wedge-");
    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let mut server = filter_server(&home, 20);
    let started = Instant::now();
    run_hook(home.path(), &datadir, &server, "spv-wedge");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(60), "{took:?}");
    let text = read(&debug_log(&datadir));
    assert_eq!(stopped(&text), ["the SPV runtime made no progress for 60 s"], "{text}");
    let flush = "*** Failed to flush the SPV store: SPV runtime stalled; the store was not flushed";
    assert!(text.contains(flush), "{text}");
    assert!(text.trim_end().ends_with("Shutdown: done"), "{text}");
    assert!(net(&datadir).join("spv.lock").exists(), "the wedged run's lock file");
    restarts(home.path(), &datadir, &server, 20);
    server.stop();
}

/// T-SHUT: the store's lock is free before the data directory's is released.
#[test]
fn the_store_closes_before_the_data_directory_lock() {
    let home = RetainedHome::new("spv-lock-");
    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let mut server = filter_server(&home, 20);
    let log = debug_log(&datadir);
    let cmd = hooked(spv(home.path(), &datadir, &[&connect(&server)]), "spv-lock-probe");
    let node = spawn_until_loaded(cmd, log.clone());
    wait_synced(&log, 0, 20);
    node.stop_ok(libc::SIGTERM);
    let text = read(&log);
    assert!(text.contains("test-hook: spv.lock acquired\n"), "{text}");
    server.stop();
}

/// T-SLOW: a node whose event handler falls behind loses events, not the client.
#[test]
fn a_lagging_event_handler_is_no_failure() {
    let home = RetainedHome::new("spv-slow-");
    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let mut server = filter_server(&home, 60);
    let log = debug_log(&datadir);
    let cmd = hooked(spv(home.path(), &datadir, &[&connect(&server)]), "spv-slow-events");
    let node = spawn_until_loaded(cmd, log.clone());
    wait_until("a lag", || {
        server.generate(1);
        read(&log).contains("SyncEvent monitor lagged, skipped ")
    });
    // The last block's events come after the lag, so they are not lost.
    let tip = server.block_count() + 1;
    std::thread::sleep(Duration::from_secs(2));
    server.generate(1);
    let headers = format!("BlockHeadersStored(tip={tip})");
    wait_until(&headers, || read(&log).contains(&headers));
    node.stop_ok(libc::SIGTERM);
    let text = read(&log);
    assert!(stopped(&text).is_empty(), "{text}");
    server.stop();
}
