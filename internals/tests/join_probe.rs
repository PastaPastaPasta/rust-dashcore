//! A probe for a branch of its own, never for node/integration: the time to a masternode's first answer to a CoinJoin
//! join, before and after a change to the operator key's signing, with dashd v24.1.0-rc.3 beside them.

use std::path::Path;
use std::process::Command;

const KEY: &str = "dashd-masternode/src/active/key.rs";
const BEFORE: &str = include_str!("join_probe/key-before.txt");

const VALUES: &str = r#"
import json, statistics as st, sys
runs = {}
for path in sys.argv[1:]:
    for line in open(path):
        if line.startswith("JOIN "):
            d = json.loads(line[5:]); runs.setdefault(d["tag"].split("-")[0], []).append(d["first_us"])
for kind, rounds in runs.items():
    whole = sorted(x for r in rounds for x in r)
    print("JOIN-RESULT", kind, "n", len(whole), "p10", whole[len(whole) // 10], "p25", whole[len(whole) // 4], "p50", st.median(whole),
          "p90", whole[len(whole) * 9 // 10], "medians of the rounds", [st.median(r) for r in rounds])
"#;

fn run(command: &mut Command) -> bool {
    println!("$ {command:?}");
    command.status().expect("the command starts").success()
}

fn build(root: &Path, to: &Path) {
    assert!(run(Command::new("cargo")
        .args(["build", "--locked", "--release", "-p", "rdashd"])
        .current_dir(root)));
    std::fs::copy(root.join("target/release/rdashd"), to).expect("a copy");
}

fn compare(name: &str) {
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
    let out = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&out).expect("a directory");
    let (before, after) = (out.join("rdashd-before"), out.join("rdashd-after"));
    build(root, &after);
    std::fs::write(root.join(KEY), BEFORE).expect("the key's file");
    build(root, &before);
    let sums =
        Command::new("sha256sum").args([&before, &after]).output().expect("sha256sum").stdout;
    println!("{}", String::from_utf8_lossy(&sums));
    run(&mut Command::new("lscpu"));
    let mut logs = Vec::new();
    for round in 0..4 {
        let kinds = if round % 2 == 0 {
            ["before", "after", "dashd"]
        } else {
            ["dashd", "after", "before"]
        };
        for kind in kinds {
            let log = out.join(format!("{kind}-{round}.log"));
            let file = std::fs::File::create(&log).expect("a log");
            let mut command = Command::new("python3");
            command
                .arg("internals/tests/join_probe/join_probe.py")
                .args([&format!("{kind}-{round}"), "0.3", "run", "mn-coinjoin-regtest"])
                .args(["--reps", "1", "--sessions", "80", "--par", "4", "--dashd-bin", &dashd])
                .args(["--min-free-gib", "4", "--node-slice", "0-1", "--aux-slice", "2-3"]);
            match kind {
                "dashd" => command.args(["--impl", "dashd"]),
                _ => command
                    .args(["--impl", "rust", "--rust-bin"])
                    .arg(out.join(format!("rdashd-{kind}"))),
            };
            command
                .env("NODE_BENCH_ROOT", &out)
                .env("PYTHONUNBUFFERED", "1")
                .current_dir(root)
                .stdout(file.try_clone().expect("the log"))
                .stderr(file);
            println!("{kind} {round}: {}", run(&mut command));
            logs.push(log);
        }
    }
    run(Command::new("sh").args(["-c", "tail -n 4 \"$0\" \"$@\""]).args(&logs));
    assert!(run(Command::new("python3").args(["-c", VALUES]).args(&logs)));
}

#[test]
fn compare_one() {
    compare("join-one");
}

#[test]
fn compare_two() {
    compare("join-two");
}

#[test]
fn compare_three() {
    compare("join-three");
}
