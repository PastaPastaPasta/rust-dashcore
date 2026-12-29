//! A probe for a branch of its own, never for node/integration: what one RPC call costs dashd, rdashd
//! and rdashd without the change in node-bench/fix.patch, all on one GitHub runner in turn.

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

#[test]
fn steps() {
    let out = start("m13");
    let install = "sudo apt-get update -q; sudo apt-get install -qy linux-tools-common linux-tools-$(uname -r)";
    let _ = Command::new("bash").args(["-c", install]).status();
    let mut programs = vec![format!("dashd={}", text(&core(&out)))];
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
    run(Command::new("python3")
        .arg("node-bench/calls_probe.py")
        .arg(out.join("run"))
        .arg("5")
        .args(&programs)
        .current_dir(root()));
}
