//! DIFF for signals: what each one does to dashd v24.0.7 and to rdashd. The exit, the pid file,
//! stderr and the debug log from the signal on must be equal. Like `tor_diff`, this test cannot
//! be skipped.
// Core: v24.0.7 src/init.cpp:528-536, :1254-1264; src/stacktraces.cpp:771-872
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;

const DEBUG: [&str; 4] = ["-debug=rpc", "-debug=http", "-debug=net", "-connect=0"];

/// A node of either binary at height 3, and where its log ended when it was ready.
struct Subject {
    node: RpcNode,
    from: usize,
    _home: tempfile::TempDir,
}

/// How a node ended.
#[derive(Debug, PartialEq)]
struct End {
    code: Option<i32>,
    signal: Option<i32>,
    pid_file: bool,
    stderr: String,
    log: Vec<String>,
}

fn command(binary: &Path, home: &Path, datadir: &Path, port: u16) -> std::process::Command {
    let rpcport = format!("-rpcport={port}");
    let args = [&["-printtoconsole=0", rpcport.as_str()], &DEBUG[..]].concat();
    let mut cmd = regtest_on(binary, home, datadir, &args);
    without_core_file(&mut cmd);
    cmd
}

impl Subject {
    fn start(binary: &Path) -> Subject {
        let (home, datadir) = home_and_datadir();
        let (node, port) = start_on_free_port(&datadir, free_port, |port| {
            command(binary, home.path(), &datadir, port)
        });
        let node = RpcNode {
            node,
            port,
            datadir,
        };
        let mined = node.call("generatetodescriptor", r#"[3, "raw(51)"]"#);
        assert_eq!(mined.status, 200, "{}", mined.body);
        assert_eq!(node.call("syncwithvalidationinterfacequeue", "[]").result(), "null");
        let mut subject = Subject {
            node,
            from: 0,
            _home: home,
        };
        subject.from = subject.settled();
        subject
    }

    fn log(&self) -> PathBuf {
        debug_log(&self.node.datadir)
    }

    /// The log's length once the last call's lines are in it.
    fn settled(&self) -> usize {
        let mut len = read(&self.log()).len();
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let now = read(&self.log()).len();
            if now == len {
                return len;
            }
            len = now;
        }
    }

    fn signal(&self, sig: libc::c_int) {
        signal(self.node.node.id(), sig);
    }

    fn end(self) -> End {
        let log = self.log();
        let datadir = self.node.datadir.clone();
        let out = self.node.node.wait();
        End::of(&out, &datadir, &read(&log)[self.from..])
    }
}

impl End {
    fn of(out: &std::process::Output, datadir: &Path, log: &str) -> End {
        End {
            code: out.status.code(),
            signal: out.status.signal(),
            pid_file: net(datadir).join("dashd.pid").exists(),
            stderr: stderr(out),
            log: log.lines().filter_map(comparable).collect(),
        }
    }
}

/// `line` without its time and with every number masked. None for a thread's end, which is
/// logged at no fixed place, and threads are the node's own.
fn comparable(line: &str) -> Option<String> {
    let line = line.split_once("Z ").map_or(line, |(_, rest)| rest);
    if line.ends_with(" thread exit") {
        return None;
    }
    let mut masked = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_digit() {
            masked.push(c);
            continue;
        }
        while chars.next_if(|&c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '-')).is_some() {}
        masked.push('N');
    }
    Some(masked)
}

/// What `run` returns for dashd and for rdashd, at the same time.
fn both<T: Send>(run: impl Fn(&Path) -> T + Sync) -> [T; 2] {
    let dashd = require_dashd();
    std::thread::scope(|s| {
        let core = s.spawn(|| run(&dashd));
        let ours = run(Path::new(RDASHD));
        [core.join().unwrap(), ours]
    })
}

#[track_caller]
fn assert_same(what: &str, [core, ours]: [End; 2]) -> End {
    assert_eq!(ours, core, "{what}: rdashd (left) and dashd (right)");
    core
}

/// Whether the exit was a stop's: 0, no pid file, no error and the whole shutdown logged.
#[track_caller]
fn assert_stopped(what: &str, end: &End) {
    assert_eq!((end.code, end.pid_file, end.stderr.as_str()), (Some(0), false, ""), "{what}");
    assert_eq!(end.log.last().map(String::as_str), Some("Shutdown: done"), "{what}: {end:?}");
    let pair = "FlushStateToDisk: write evodb cache to disk started";
    assert_eq!(end.log.iter().filter(|l| *l == pair).count(), 2, "{what}: {end:?}");
}

#[test]
fn sigterm_and_sigint_stop_the_node() {
    for sig in [libc::SIGTERM, libc::SIGINT] {
        let ends = both(|binary| {
            let node = Subject::start(binary);
            node.signal(sig);
            node.end()
        });
        assert_stopped(&format!("signal {sig}"), &assert_same(&format!("signal {sig}"), ends));
    }
}

/// A second stop, at once or during the shutdown, changes nothing, and nor does a SIGHUP there.
#[test]
fn a_second_signal_does_not_disturb_the_shutdown() {
    let at_once = both(|binary| {
        let node = Subject::start(binary);
        node.signal(libc::SIGTERM);
        node.signal(libc::SIGINT);
        node.end()
    });
    assert_stopped("at once", &assert_same("at once", at_once));
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let ends = both(|binary| {
            let node = Subject::start(binary);
            node.signal(libc::SIGTERM);
            wait_until("the shutdown", || {
                read(&node.log())[node.from..].contains("PrepareShutdown: In progress...")
            });
            node.signal(sig);
            node.end()
        });
        let what = format!("signal {sig} in the shutdown");
        assert_stopped(&what, &assert_same(&what, ends));
    }
}

/// SIGHUP reopens the debug log: a renamed one stays as it was, the next line starts a new one.
/// Without the rename it goes on in the same file. SIGPIPE is ignored.
#[test]
fn sighup_reopens_the_log_and_sigpipe_does_nothing() {
    let ends = both(|binary| {
        let mut node = Subject::start(binary);
        node.signal(libc::SIGPIPE);
        node.signal(libc::SIGHUP);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(node.settled(), node.from, "neither logs a line");
        assert_eq!(node.node.call("uptime", "[]").status, 200);
        assert!(node.settled() > node.from, "the log goes on");

        let old = node.log().with_extension("log.1");
        std::fs::rename(node.log(), &old).unwrap();
        let renamed = read(&old);
        node.signal(libc::SIGHUP);
        std::thread::sleep(Duration::from_millis(300));
        wait_until("a new log", || {
            assert_eq!(node.node.call("uptime", "[]").status, 200);
            node.log().exists()
        });
        let mode = std::fs::metadata(node.log()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        node.settled();
        assert!(read(&old).starts_with(&renamed));
        let before = read(&old);
        assert_eq!(node.node.call("uptime", "[]").status, 200);
        node.from = node.settled();
        assert_eq!(read(&old), before, "the renamed log is closed");
        node.signal(libc::SIGTERM);
        node.end()
    });
    assert_stopped("after SIGHUP", &assert_same("after SIGHUP", ends));
}

/// A stop during init: exit 1. A run whose init ended before the signal starts again.
#[test]
fn sigterm_during_init_ends_with_a_failure() {
    let ends = both(|binary| {
        for _ in 0..20 {
            let (home, datadir) = home_and_datadir();
            let log = debug_log(&datadir);
            let cmd = command(binary, home.path(), &datadir, free_port());
            let node = spawn_until(cmd, log.clone(), || read(&log).contains(" version v"));
            let out = node.stop(libc::SIGTERM);
            let log = read(&log);
            if !log.contains("Done loading") {
                let end = End::of(&out, &datadir, &log);
                return (end.code, end.signal, end.pid_file, end.stderr, end.log.last().cloned());
            }
        }
        panic!("init always ended before the signal");
    });
    let [core, ours] = ends;
    assert_eq!(ours, core);
    assert_eq!(core, (Some(1), None, false, String::new(), Some("Shutdown: done".to_owned())));
}

/// Whether `line` is one of a crash report's frames: " 3#: (0x…) …" with or without a place.
fn is_frame(line: &str) -> bool {
    line.trim_start().split_once("#: (0x").is_some_and(|(n, _)| n.parse::<u8>().is_ok())
}

/// A signal that dumps core is reported on stderr and in the log, and the process aborts.
#[test]
fn a_crash_signal_is_reported_and_aborts() {
    let signals = [
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGQUIT,
        libc::SIGSEGV,
        libc::SIGSYS,
        libc::SIGTRAP,
        libc::SIGXCPU,
        libc::SIGXFSZ,
    ];
    std::thread::scope(|s| {
        for sig in signals {
            s.spawn(move || {
                let [core, ours] = both(|binary| {
                    let node = Subject::start(binary);
                    node.signal(sig);
                    let log = node.log();
                    let from = node.from;
                    let end = node.end();
                    let log = read(&log)[from..].to_owned();
                    (end, log)
                });
                for (who, (end, log)) in [("dashd", &core), ("rdashd", &ours)] {
                    let what = format!("signal {sig}, {who}: {end:?}");
                    assert_eq!((end.code, end.signal), (None, Some(libc::SIGABRT)), "{what}");
                    assert!(end.pid_file, "{what}");
                    let (_, logged) = log.split_once("Z ").expect(&what);
                    for text in [logged, &end.stderr] {
                        let mut lines = text.lines().filter(|l| !l.is_empty());
                        assert!(lines.next().unwrap().starts_with("Posix Signal: "), "{what}");
                        let frames: Vec<_> = lines.collect();
                        assert!(!frames.is_empty(), "{what}");
                        assert!(frames.iter().all(|l| is_frame(l)), "{what}");
                    }
                }
                let first = |end: &End| end.stderr.lines().next().map(str::to_owned);
                assert_eq!(first(&ours.0), first(&core.0));
            });
        }
    });
}

/// The other signals that end a process do so without a word.
#[test]
fn a_signal_without_a_handler_ends_the_process() {
    let signals = [libc::SIGUSR1, libc::SIGUSR2, libc::SIGALRM, libc::SIGVTALRM, libc::SIGPROF];
    std::thread::scope(|s| {
        for sig in signals {
            s.spawn(move || {
                let ends = both(|binary| {
                    let node = Subject::start(binary);
                    node.signal(sig);
                    node.end()
                });
                let end = assert_same(&format!("signal {sig}"), ends);
                assert_eq!((end.code, end.signal, end.pid_file), (None, Some(sig), true));
                assert_eq!((end.stderr.as_str(), end.log.len()), ("", 0));
            });
        }
    });
}
