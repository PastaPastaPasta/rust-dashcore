//! A probe for a branch of its own, never for node/integration: an admission in its caller's
//! thread (`M7_LEND=1`) against today's hand-over, beside dashd, on a quiet runner.

use std::path::{Path, PathBuf};
use std::process::Command;

const RDASHD: &str = "target/release/rdashd";
/// dashd's version and its archive's checksum.
type Core = (&'static str, &'static str);
const RC3: Core =
    ("24.1.0-rc.3", "8254474f4c5f6a55607caf3c2a3fbde3137dfabdfea5ccb2c6d3efb483ded7a0");
const V247: Core = ("24.0.7", "7bf05f38125ed778b9423f8a624573e47b913f71b40680a1c8bb3a29dbd2c9a0");

fn run(command: &mut Command) {
    println!("$ {command:?}");
    assert!(command.status().expect("the command starts").success());
}

fn fetch(out: &Path, (version, sha256): Core) -> PathBuf {
    let (tar, dir) = (out.join("core.tar.gz"), out.join("core"));
    std::fs::create_dir_all(&dir).expect("the directories");
    let url = format!(
        "https://github.com/dashpay/dash/releases/download/v{version}/dashcore-{version}-x86_64-linux-gnu.tar.gz"
    );
    run(Command::new("curl").args(["-sSfL", "--retry", "5", "-o"]).arg(&tar).arg(url));
    let sum = Command::new("sha256sum").arg(&tar).output().expect("sha256sum");
    assert!(String::from_utf8_lossy(&sum.stdout).starts_with(sha256), "Core's checksum");
    run(Command::new("tar").arg("-xzf").arg(&tar).args(["--strip-components=1", "-C"]).arg(&dir));
    dir.join("bin/dashd")
}

fn rounds(name: &str, core: Core, count: &str, modes: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace");
    let out = std::env::temp_dir().join(name);
    let dashd = fetch(&out, core);
    run(Command::new("cargo")
        .args(["build", "--locked", "--release", "-p", "rdashd"])
        .current_dir(root));
    run(&mut Command::new("lscpu"));
    run(Command::new(&dashd).arg("-version"));
    run(Command::new("python3")
        .args(["node-bench/m7_probe.py", "rounds", count])
        .arg(&dashd)
        .arg(format!("off:M7_LEND=0={RDASHD},on:M7_LEND=1={RDASHD}"))
        .arg(out.join("out"))
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", modes)
        .current_dir(root));
}

#[test]
fn rc3_one() {
    rounds("lend-r1", RC3, "9", "single,burst,rpc");
}

#[test]
fn rc3_two() {
    rounds("lend-r2", RC3, "9", "single,burst,rpc");
}

#[test]
fn v247_one() {
    rounds("lend-o1", V247, "9", "single,burst,rpc");
}

#[test]
fn v247_two() {
    rounds("lend-o2", V247, "9", "single,burst,rpc");
}

#[test]
fn blocks_one() {
    rounds("lend-x1", RC3, "9", "blocks");
}

#[test]
fn blocks_two() {
    rounds("lend-x2", RC3, "9", "blocks");
}

#[test]
fn park() {
    let test = |lend: Option<&str>| {
        let mut c = Command::new("cargo");
        c.args([
            "test",
            "--locked",
            "--release",
            "-p",
            "dashd-chainstate",
            "--lib",
            "--features",
            "test-support",
        ]);
        c.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace"));
        match lend {
            None => c.arg("--no-run"),
            Some(on) => {
                c.env("M7_LEND", on).args(["idle_park_cost", "--", "--ignored", "--nocapture"])
            }
        };
        run(&mut c);
    };
    test(None);
    run(&mut Command::new("lscpu"));
    for _ in 0..5 {
        test(Some("0"));
        test(Some("1"));
    }
}
