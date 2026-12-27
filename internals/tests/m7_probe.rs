//! A probe for a branch of its own, never for node/integration: what transactions from one peer
//! cost dashd and rdashd on a quiet runner, and where the time of a lone one goes.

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
    let nodes = ["plain", "v", "m", "vm"]
        .map(|hide| format!("{hide}:M7_HIDE={}={RDASHD}", hide.trim_start_matches("plain")));
    assert!(run(Command::new("python3")
        .args(["node-bench/m7_probe.py", "rounds", "7", &dashd, &nodes.join(",")])
        .arg(out.join("out"))
        .env("NODE_BENCH_ROOT", &out)
        .env("PYTHONUNBUFFERED", "1")
        .env("M7_MODES", "single,burst")
        .env("M7_NODE", "0-2")
        .env("M7_AUX", "3")
        .current_dir(root)));
    for (node, aux) in [("0-1", "2-3"), ("0-2", "3")] {
        for (kind, hide) in [("dashd", ""), ("rust", ""), ("rust", "m")] {
            let trace = out.join(format!("tl-{kind}-{hide}-{node}.txt"));
            run(Command::new("python3")
                .args(["node-bench/m7_probe.py", "run", "single", "--impl", kind, "--dashd-bin"])
                .args([&dashd, "--rust-bin", RDASHD, "--txs", "4000"])
                .args(["--node-slice", node, "--aux-slice", aux, "--out"])
                .arg(out.join("nb"))
                .env("NODE_BENCH_ROOT", &out)
                .env("M7_HIDE", hide)
                .env("M7_OUT", out.join("tl.json"))
                .env("M7_HOOK_S", "0.5")
                .env(
                    "M7_HOOK",
                    format!("sudo bash node-bench/m7_ftrace.sh 1.8 {}", trace.display()),
                )
                .stdout(std::process::Stdio::null())
                .current_dir(root));
            std::thread::sleep(std::time::Duration::from_secs(5));
            println!("== timeline {kind} {hide} on {node}");
            run(Command::new("python3")
                .arg("node-bench/m7_tl.py")
                .arg(&trace)
                .args(["show", "28"])
                .current_dir(root));
        }
    }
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
