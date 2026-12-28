//! A probe for a branch of its own, never for node/integration: the CPU time of a CoinJoin session, dashd against
//! rdashd, on a quiet runner. dashd is v24.1.0-rc.3; the network's other nodes are v24.0.7.

use std::path::Path;
use std::process::Command;

const VALUES: &str = r#"
import glob, json, sys
for path in sorted(glob.glob(sys.argv[1] + "/*coinjoin*.json")):
    d = json.load(open(path))
    print("RUNNER-VALUES " + json.dumps({"round": d["params"]["pair"], "status": d["status"], "impl": d["impl"]["impl"],
        "version": d["impl"]["version"], "sha256": d["impl"]["sha256"], "cpu": d["env"]["cpu_model"],
        "commit": d["env"]["git"]["harness"]["commit"], "started": d["started_at"], "metrics": {k: {"value": m.get("value")} for k, m in d["metrics"].items()}}))
"#;

fn run(command: &mut Command) -> bool {
    println!("$ {command:?}");
    command.status().expect("the command starts").success()
}

fn pair(name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the workspace");
    for version in ["24.0.7", "24.1.0-rc.3"] {
        assert!(run(Command::new("python3")
            .arg("contrib/setup-dashd.py")
            .env("DASHVERSION", version)
            .current_dir(root)));
    }
    let cache = std::env::var("CACHE_DIR").unwrap_or_else(|_| {
        format!("{}/.rust-dashcore-test", std::env::var("HOME").expect("a home"))
    });
    let dashd = format!("{cache}/dashcore-24.1.0-rc.3/bin/dashd");
    assert!(run(Command::new(&dashd).arg("-version")));
    let out = std::env::temp_dir().join(name);
    assert!(run(Command::new("cargo")
        .args(["build", "--locked", "--release", "-p", "rdashd"])
        .current_dir(root)));
    run(&mut Command::new("lscpu"));
    run(Command::new("python3")
        .arg("node-bench/run")
        .args(["pair", "mn-coinjoin-regtest", "--rounds", "8", "--no-confirm", "--reps", "1"])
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
    assert!(run(Command::new("python3").args(["-c", VALUES]).arg(&results)));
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

#[test]
fn pair_three() {
    pair("m18-three");
}
