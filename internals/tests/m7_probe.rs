//! A probe for a branch of its own, never for node/integration: what transactions from one peer
//! cost dashd and rdashd on a quiet runner.

use std::path::Path;
use std::process::Command;

const RDASHD: &str = "target/release/rdashd";

fn run(command: &mut Command) -> bool {
    println!("$ {command:?}");
    command.status().expect("the command starts").success()
}

fn pair(name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace");
    let dashd = std::env::var("ST2_DASHD").expect("dashd v24");
    let out = std::env::temp_dir().join(name);
    assert!(run(Command::new("cargo")
        .args(["build", "--locked", "--release", "-p", "rdashd"])
        .current_dir(root)));
    run(&mut Command::new("lscpu"));
    let nodes = [("before", "ab"), ("filter", "b"), ("view", "a"), ("both", "0")]
        .map(|(name, old)| format!("{name}:M7_HIDE={old}={RDASHD}"));
    assert!(run(Command::new("python3")
        .args(["node-bench/m7_probe.py", "rounds", "9", &dashd, &nodes.join(",")])
        .arg(out.join("out"))
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", "single,burst")
        .current_dir(root)));
    println!("TL-DONE");
}

#[test]
fn pair_one() {
    pair("m7-one");
}

#[test]
fn pair_two() {
    pair("m7-two");
}
