//! A probe for a branch of its own, never for node/integration: the CPU time of a CoinJoin session, dashd against
//! rdashd, on a quiet runner.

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
    run(Command::new("python3")
        .arg("node-bench/run")
        .args(["pair", "mn-coinjoin-regtest", "--rounds", "6", "--no-confirm", "--reps", "1"])
        .args(["--sessions", "60", "--slice-a", "0-1", "--aux-a", "2-3", "--min-free-gib", "4"])
        .args(["--quiet-window", "--quiet-timeout", "600", "--reservation", name])
        .args(["--dashd-bin", &dashd, "--rust-bin", "target/release/rdashd"])
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .current_dir(root));
    let results = out.join("results");
    assert!(run(Command::new("sh")
        .args(["-c", "tail -n 6 $0/pairs/*/*.log; cat $0/*coinjoin*.md $0/pairs/*/report.md"])
        .arg(&results)));
    assert!(run(Command::new("sh").args(["-c", "test -s $0/pairs/*/report.md"]).arg(&results)));
    assert!(!run(Command::new("sh")
        .args(["-c", "grep -E '[1-9][0-9]* ERROR|=error' $0/pairs/*/report.md"])
        .arg(&results)));
}

#[test]
fn pair_one() {
    pair("m18-one");
}

#[test]
fn pair_two() {
    pair("m18-two");
}
