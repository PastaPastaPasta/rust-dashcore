//! A probe for a branch of its own, never for node/integration: metrics 7, 8, 9 and 13 of rdashd
//! against dashd v24.1.0-rc.3 on a quiet runner.

use std::path::{Path, PathBuf};
use std::process::Command;

const URL: &str = "https://github.com/dashpay/dash/releases/download/v24.1.0-rc.3/dashcore-24.1.0-rc.3-x86_64-linux-gnu.tar.gz";
const SHA256: &str = "8254474f4c5f6a55607caf3c2a3fbde3137dfabdfea5ccb2c6d3efb483ded7a0";
const RDASHD: &str = "target/release/rdashd";

fn run(command: &mut Command) {
    println!("$ {command:?}");
    assert!(command.status().expect("the command starts").success());
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace")
}

/// Builds rdashd, fetches Core's release; the directory for the results and dashd's path.
fn nodes(name: &str) -> (PathBuf, String) {
    let out = std::env::temp_dir().join(name);
    let (tar, dir) = (out.join("core.tar.gz"), out.join("core"));
    std::fs::create_dir_all(&dir).expect("the directories");
    run(Command::new("curl").args(["-sSfL", "--retry", "5", "-o"]).arg(&tar).arg(URL));
    let sum = Command::new("sha256sum").arg(&tar).output().expect("sha256sum");
    assert!(String::from_utf8_lossy(&sum.stdout).starts_with(SHA256), "Core's checksum");
    run(Command::new("tar").arg("-xzf").arg(&tar).args(["--strip-components=1", "-C"]).arg(&dir));
    run(Command::new("cargo")
        .args(["build", "--locked", "--release", "-p", "rdashd"])
        .current_dir(root()));
    run(&mut Command::new("lscpu"));
    let dashd = dir.join("bin/dashd");
    run(Command::new(&dashd).arg("-version"));
    (out, dashd.to_str().expect("a UTF-8 path").to_owned())
}

fn rounds(name: &str, script: &[&str], count: &str, env: (&str, &str)) {
    let (out, dashd) = nodes(name);
    run(Command::new("python3")
        .args(script)
        .args([count, &dashd, RDASHD])
        .arg(out.join("out"))
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .env(env.0, env.1)
        .current_dir(root()));
}

fn accept(name: &str) {
    let modes = ("M7_MODES", "single,burst,rpc");
    rounds(name, &["node-bench/m7_probe.py", "rounds"], "9", modes);
}

fn calls(name: &str, part: &str) {
    rounds(name, &["node-bench/vs241_probe.py"], "7", ("PART", part));
}

#[test]
fn accept_one() {
    accept("vs241-a1");
}

#[test]
fn accept_two() {
    accept("vs241-a2");
}

#[test]
fn accept_three() {
    accept("vs241-a3");
}

#[test]
fn template_one() {
    calls("vs241-t1", "89");
}

#[test]
fn template_two() {
    calls("vs241-t2", "89");
}

#[test]
fn calls_one() {
    calls("vs241-c1", "13");
}

#[test]
fn calls_two() {
    calls("vs241-c2", "13");
}
