//! A probe for a branch of its own, never for node/integration: RL6's metrics 6, 7, 8, 9 and 13 of the release archive's
//! rdashd against Core's release, both on one GitHub runner in turn.

use std::path::{Path, PathBuf};
use std::process::Command;

const TAG: &str = "v24.1.0-rc.3";
const COMMIT: &str = "ff7d37b6ed0c3b739df3e9e74ba013a13410bca8";
const SHA256: &str = "8254474f4c5f6a55607caf3c2a3fbde3137dfabdfea5ccb2c6d3efb483ded7a0";
const TARGET: &str = "x86_64-unknown-linux-gnu";

fn run(command: &mut Command) {
    println!("$ {command:?}");
    assert!(command.status().expect("the command starts").success());
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace")
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

/// A new directory, after the commit and the CPU are in the log.
fn start(name: &str) -> PathBuf {
    let out = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&out).expect("the directory");
    run(Command::new("git").args(["log", "-1", "--format=%H %s"]).current_dir(root()));
    run(&mut Command::new("lscpu"));
    out
}

/// Unpacks the archive at `tar` into `out/name`; its `bin`.
fn unpack(tar: &Path, out: &Path, name: &str) -> PathBuf {
    let dir = out.join(name);
    std::fs::create_dir_all(&dir).expect("the directory");
    run(Command::new("tar").arg("-xzf").arg(tar).args(["--strip-components=1", "-C"]).arg(&dir));
    dir.join("bin")
}

/// Core's release and this head's release archive: `dashd` and `rdashd`.
fn nodes(out: &Path) -> (PathBuf, PathBuf) {
    let tar = out.join("core.tar.gz");
    let version = TAG.strip_prefix('v').expect("a tag");
    let url = format!(
        "https://github.com/dashpay/dash/releases/download/{TAG}/dashcore-{version}-x86_64-linux-gnu.tar.gz"
    );
    run(Command::new("curl").args(["-sSfL", "--retry", "5", "-o"]).arg(&tar).arg(url));
    let sum = Command::new("sha256sum").arg(&tar).output().expect("sha256sum");
    assert!(String::from_utf8_lossy(&sum.stdout).starts_with(SHA256), "Core's checksum");
    let dashd = unpack(&tar, out, "core").join("dashd");

    let archives = out.join("archives");
    run(Command::new(root().join("contrib/node/release/build.sh")).arg(&archives).arg(TARGET));
    let archive = std::fs::read_dir(&archives)
        .expect("the archives")
        .map(|entry| entry.expect("an entry").path())
        .find(|path| path.extension().is_some_and(|e| e == "gz"))
        .expect("an archive");
    let rdashd = unpack(&archive, out, "ours").join("rdashd");
    for node in [&dashd, &rdashd] {
        run(Command::new("sha256sum").arg(node));
        run(Command::new(node).arg("-version"));
    }
    (dashd, rdashd)
}

fn python(out: &Path, args: &[&str]) {
    run(Command::new("python3")
        .args(args)
        .env("NODE_BENCH_ROOT", out)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", "rpc,single,burst")
        .current_dir(root()));
}

/// Each script with its rounds, one after the other on the same two nodes.
fn measure(name: &str, scripts: &[&[&str]]) {
    let out = start(name);
    let (dashd, rdashd) = nodes(&out);
    for (i, script) in scripts.iter().enumerate() {
        let to = out.join(format!("out{i}"));
        python(&out, &[script, &[text(&dashd), text(&rdashd), text(&to)][..]].concat());
    }
}

#[test]
fn accept_and_templates() {
    let accept = ["node-bench/m7_probe.py", "rounds", "9"];
    measure("rl6-a", &[&accept, &["node-bench/rl6_probe.py", "template", "7"]]);
}

#[test]
fn calls() {
    let script = "node-bench/rl6_probe.py";
    measure("rl6-c", &[&[script, "calls", "7"], &[script, "mix", "6"]]);
}

#[test]
fn sigs() {
    let out = start("rl6-s");
    let (ours, core) = (out.join("ours"), out.join("core"));
    run(Command::new(root().join("node-bench/rl6_sigs.sh")).arg(&ours));
    run(Command::new(root().join("node-bench/rl6_core_bench.sh")).args([TAG, COMMIT]).arg(&core));
    let (bench, to) = (core.join("bench_dash"), out.join("out"));
    let script = "node-bench/rl6_probe.py";
    python(&out, &[script, "sigs", "9", text(&bench), text(&ours), text(&to)]);
}
