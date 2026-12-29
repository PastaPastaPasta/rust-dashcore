//! A probe for a branch of its own, never for node/integration: what one RPC call costs dashd, rdashd
//! and rdashd without the change in node-bench/fix.patch, all on one GitHub runner in turn.

use std::path::{Path, PathBuf};
use std::process::Command;

const TAG: &str = "v24.1.0-rc.3";
const SHA256: &str = "8254474f4c5f6a55607caf3c2a3fbde3137dfabdfea5ccb2c6d3efb483ded7a0";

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

/// Core's release: `dashd`.
fn core(out: &Path) -> PathBuf {
    let tar = out.join("core.tar.gz");
    let version = TAG.strip_prefix('v').expect("a tag");
    let url = format!(
        "https://github.com/dashpay/dash/releases/download/{TAG}/dashcore-{version}-x86_64-linux-gnu.tar.gz"
    );
    run(Command::new("curl").args(["-sSfL", "--retry", "5", "-o"]).arg(&tar).arg(url));
    let sum = Command::new("sha256sum").arg(&tar).output().expect("sha256sum");
    assert!(String::from_utf8_lossy(&sum.stdout).starts_with(SHA256), "Core's checksum");
    unpack(&tar, out, "core").join("dashd")
}

/// `NAME=PROGRAM` of dashd, rdashd and rdashd without the change.
fn programs(out: &Path) -> Vec<String> {
    let install = "sudo apt-get update -q; sudo apt-get install -qy linux-tools-common linux-tools-$(uname -r)";
    let _ = Command::new("bash").args(["-c", install]).status();
    let mut programs = vec![format!("dashd={}", text(&core(out)))];
    let target = out.join("target");
    for name in ["new", "old"] {
        if name == "old" {
            let patch = ["apply", "-R", "node-bench/fix.patch"];
            run(Command::new("git").args(patch).current_dir(root()));
        }
        run(Command::new("cargo")
            .args(["build", "--locked", "--release", "-p", "rdashd", "--bin", "rdashd"])
            .arg("--target-dir")
            .arg(&target)
            .current_dir(root()));
        let to = out.join(format!("rdashd-{name}"));
        std::fs::copy(target.join("release/rdashd"), &to).expect("a copy");
        programs.push(format!("{name}={}", text(&to)));
    }
    programs
}

#[test]
fn steps() {
    let out = start("m13");
    let programs = programs(&out);
    run(Command::new("python3")
        .arg("node-bench/calls_probe.py")
        .arg(out.join("run"))
        .arg("5")
        .args(&programs)
        .current_dir(root()));
}

/// Many callers, and every call of metric 13: against rdashd without the change, or against dashd.
fn mix(old: bool) {
    let out = start("m13");
    let programs = programs(&out);
    let program = |i: usize| programs[i].split_once('=').expect("a name").1;
    let mut command = Command::new("python3");
    command.args(["node-bench/rl6_probe.py", "mix", "5", program(0), program(1)]);
    command.arg(out.join("out")).env("NODE_BENCH_ROOT", &out).env("PYTHONUNBUFFERED", "1");
    if old {
        command.env("RL6_OLD", program(2));
    }
    run(command.current_dir(root()));
}

#[test]
fn mix_old() {
    mix(true);
}

#[test]
fn mix_dashd() {
    mix(false);
}

/// Several callers at once, and one beside callers of large replies: dashd, rdashd, rdashd without the change.
#[test]
fn callers() {
    let out = start("m13");
    let programs = programs(&out);
    run(Command::new("python3")
        .arg("node-bench/callers_probe.py")
        .arg(out.join("run"))
        .args(["5", "4"])
        .args(&programs)
        .current_dir(root()));
}

/// Which part of the change costs calls per second with many callers: rdashd with the change, with variants of it
/// and without it.
#[test]
fn variants() {
    let out = start("m13");
    let target = out.join("target");
    let mut programs = Vec::new();
    for (name, patch) in [
        ("new", None),
        ("lock", Some(["", "node-bench/lock.patch"])),
        ("wake", Some(["", "node-bench/wake.patch"])),
        ("idle", Some(["", "node-bench/idle.patch"])),
        ("both", Some(["", "node-bench/both.patch"])),
        ("old", Some(["-R", "node-bench/fix.patch"])),
    ] {
        let apply = |back: bool| {
            if let Some([reverse, file]) = patch {
                let mut command = Command::new("git");
                command.arg("apply").current_dir(root());
                if back != (reverse == "-R") {
                    command.arg("-R");
                }
                run(command.arg(file));
            }
        };
        apply(false);
        run(Command::new("cargo")
            .args(["build", "--locked", "--release", "-p", "rdashd", "--bin", "rdashd"])
            .arg("--target-dir")
            .arg(&target)
            .current_dir(root()));
        let to = out.join(format!("rdashd-{name}"));
        std::fs::copy(target.join("release/rdashd"), &to).expect("a copy");
        programs.push(format!("{name}={}", text(&to)));
        apply(true);
    }
    run(Command::new("python3")
        .arg("node-bench/callers_probe.py")
        .arg(out.join("run"))
        .args(["7", "4"])
        .args(&programs)
        .env("CASES", "count x1,count x4,count x16,txout x1,txout x4,txout x16")
        .current_dir(root()));
}
