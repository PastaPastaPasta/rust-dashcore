//! A probe for a branch of its own, never for node/integration: RL6's metrics 6, 7, 8, 9 and 13 of the release archive's
//! rdashd against Core's release, both on one GitHub runner in turn.

use std::path::{Path, PathBuf};
use std::process::Command;

const TAG: &str = "v24.1.0-rc.3";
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

/// Core's `dashd`, and this head's `rdashd` as the release script built it before and as it does now.
fn nodes(out: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let tar = out.join("core.tar.gz");
    let version = TAG.strip_prefix('v').expect("a tag");
    let url = format!(
        "https://github.com/dashpay/dash/releases/download/{TAG}/dashcore-{version}-x86_64-linux-gnu.tar.gz"
    );
    run(Command::new("curl").args(["-sSfL", "--retry", "5", "-o"]).arg(&tar).arg(url));
    let sum = Command::new("sha256sum").arg(&tar).output().expect("sha256sum");
    assert!(String::from_utf8_lossy(&sum.stdout).starts_with(SHA256), "Core's checksum");
    let dashd = unpack(&tar, out, "core").join("dashd");

    let script = root().join("contrib/node/release/build.sh");
    let new = std::fs::read_to_string(&script).expect("the release script");
    let old = new.replace("--profile dist", "--release").replace("/dist/", "/release/");
    assert_eq!(new.matches("dist").count() - old.matches("dist").count(), 3);
    let build = |name: &str, text: &str| {
        std::fs::write(&script, text).expect("the release script");
        let archives = out.join(format!("archives-{name}"));
        run(Command::new("bash")
            .args(["-c", "time \"$0\" \"$@\""])
            .arg(&script)
            .arg(&archives)
            .arg(TARGET));
        let archive = std::fs::read_dir(&archives)
            .expect("the archives")
            .map(|entry| entry.expect("an entry").path())
            .find(|path| path.extension().is_some_and(|e| e == "gz"))
            .expect("an archive");
        unpack(&archive, out, name).join("rdashd")
    };
    let (old, new) = (build("old", &old), build("new", &new));
    for node in [&dashd, &old, &new] {
        run(Command::new("sha256sum").arg(node));
        run(Command::new("ls").arg("-l").arg(node));
        run(Command::new(node).arg("-version"));
    }
    (dashd, old, new)
}

fn python(out: &Path, old: &Path, args: &[&str]) {
    run(Command::new("python3")
        .args(args)
        .env("NODE_BENCH_ROOT", out)
        .env("RL6_OLD", old)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", "rpc,single,burst")
        .current_dir(root()));
}

/// One script with its rounds, on both nodes.
fn measure(name: &str, script: &[&str]) {
    let out = start(name);
    let (dashd, old, rdashd) = nodes(&out);
    let to = out.join("out");
    python(&out, &old, &[script, &[text(&dashd), text(&rdashd), text(&to)][..]].concat());
}

const SCRIPT: &str = "node-bench/rl6_probe.py";

#[test]
fn accept() {
    measure("rl6-a", &["node-bench/m7_probe.py", "rounds", "9"]);
}

#[test]
fn template() {
    measure("rl6-t", &[SCRIPT, "template", "7"]);
}

#[test]
fn calls() {
    measure("rl6-c", &[SCRIPT, "calls", "9"]);
}

#[test]
fn mix() {
    measure("rl6-m", &[SCRIPT, "mix", "6"]);
}

#[test]
fn sigs() {
    let out = start("rl6-s");
    let build = |name: &str, profile: &str| {
        let to = out.join(name);
        run(Command::new(root().join("node-bench/rl6_sigs.sh")).arg(&to).env("PROFILE", profile));
        to
    };
    let (old, new, to) = (build("old", "release"), build("new", "dist"), out.join("out"));
    python(&out, &old, &[SCRIPT, "sigs", "9", text(&old), text(&new), text(&to)]);
}
