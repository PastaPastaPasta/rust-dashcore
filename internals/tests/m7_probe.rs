//! A probe for a branch of its own, never for node/integration: what transactions from one peer
//! cost dashd and rdashd on a quiet runner.

use std::path::Path;
use std::process::Command;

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
    assert!(run(Command::new("python3")
        .args([
            "node-bench/m7_probe.py",
            "rounds",
            "5",
            &dashd,
            "one:M7_WORKERS=1=target/release/rdashd"
        ])
        .arg(out.join("out"))
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", "burst,single")
        .current_dir(root)));
}

#[test]
fn pair_one() {
    pair("m7-one");
}

#[test]
fn pair_two() {
    pair("m7-two");
}
