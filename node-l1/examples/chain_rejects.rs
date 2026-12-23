//! The reject report `l3-census.py --claim m4` and `--claim m5` read: which census occurrences a
//! run reaches with Core and the node refusing alike.
//!
//! - `seeds`: per cut, each public reject seed run in `Mode::Diff` on its target's encoding, with
//!   the occurrences it credited (`Census::credit`: the reply carried the reason of the site its
//!   op names). A step the two sides answer differently ends a run early, and only a run that
//!   ends done credits any.
//! - `cases`: each `payload_rejects` case, after its tip's controls, with the reply and class both
//!   sides gave.
//!
//! The report names the checkout's `HEAD`, and there is none from a tree with changes.
//!
//! `cargo run -p node-l1 --features sut --example chain_rejects -- --out <path>`

use std::path::Path;
use std::process::Command;

use dash_oracle_sys::Pin;
use node_l1::chain::Runner;
use node_l1::chain::core::Schedule;
use node_l1::chain::intent::{Program, chain_encodings};
use node_l1::chain::payload_rejects::{Builder, Session, Tip, cases as payload_cases};
use node_l1::chain::run::{End, Mode};
use serde_json::{Map, Value, json};

/// The chain seeds whose blocks and headers reach an M4 reject no evo seed does.
const CHAIN_SEEDS: &[&str] = &[
    "cl_conflict.prog",
    "chain-v2/inv-testblockvalidity-1.prog",
    "chain-v2/inv-connectblock-1-held-top.prog",
];

/// The evo targets whose directories hold `evo.reject.*` seeds: (target, cut).
const EVO_TARGETS: &[(&str, Schedule)] = &[
    ("diff_chain_evo_s3", Schedule::S3),
    ("diff_chain_evo_s4", Schedule::S4),
    ("diff_chain_evo_s5", Schedule::S5),
    ("diff_chain_evo_s5a", Schedule::S5a),
    ("diff_chain_evo_is", Schedule::S3is),
];

fn arg(args: &[String], flag: &str) -> String {
    let i = args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} is required"));
    args.get(i + 1).unwrap_or_else(|| panic!("{flag} needs a value")).clone()
}

/// `git args` in this checkout.
fn git(args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = Command::new("git").arg("-C").arg(env!("CARGO_MANIFEST_DIR")).args(args).output()?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

/// The checkout's head, which has every file as committed.
fn clean_head() -> Result<String, Box<dyn std::error::Error>> {
    let changes = git(&["status", "--porcelain"])?;
    if !changes.is_empty() {
        return Err(format!("the tree has changes:\n{changes}").into());
    }
    git(&["rev-parse", "HEAD"])
}

/// `target`'s reject seeds, named by their path below `tests/chain_seeds`.
fn reject_seeds(root: &Path, target: &str) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(root.join(target))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("evo.reject.") && name.ends_with(".prog") {
            names.push(format!("{target}/{name}"));
        }
    }
    names.sort();
    Ok(names)
}

/// Each seed's end and the occurrences it credited, on `target`'s encoding; and the seeds that
/// did not end done.
fn run_seeds(
    root: &Path,
    target: &str,
    schedule: Schedule,
    names: &[String],
) -> Result<(Map<String, Value>, usize), Box<dyn std::error::Error>> {
    let mut runner = Runner::with_mode(Pin::V24_0, schedule, Mode::Diff)
        .map_err(|e| format!("start: {}", e.0))?;
    runner.encoding = chain_encodings()
        .into_iter()
        .find(|&(n, _)| n == target)
        .ok_or_else(|| format!("{target} is not in node-l1/chain-encodings.toml"))?
        .1;
    let mut seeds = Map::new();
    let mut missed = 0;
    for name in names {
        let program = Program::parse(&std::fs::read_to_string(root.join(name))?)
            .map_err(|e| format!("{name}: {e}"))?;
        let run = runner.run(&program).map_err(|e| format!("{name}: {}", e.0))?;
        let done = run.end == End::Done;
        missed += usize::from(!done);
        let credited: Vec<_> = if done {
            run.census.inventory.into_keys().collect()
        } else {
            Vec::new()
        };
        seeds.insert(name.clone(), json!({"end": format!("{:?}", run.end), "credited": credited}));
    }
    eprintln!("chain_rejects {target}: {} seeds, {missed} not done", names.len());
    Ok((seeds, missed))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let (head, out) = (clean_head()?, arg(&args, "--out"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/chain_seeds");
    let mut seeds = Map::new();
    let mut missed = 0;
    let chain: Vec<String> = CHAIN_SEEDS.iter().map(|n| (*n).to_owned()).collect();
    let (ran, bad) = run_seeds(&root, "diff_chain_s0", Schedule::S0, &chain)?;
    seeds.insert(Schedule::S0.name().into(), ran.into());
    missed += bad;
    for &(target, schedule) in EVO_TARGETS {
        let (ran, bad) = run_seeds(&root, target, schedule, &reject_seeds(&root, target)?)?;
        seeds.insert(schedule.name().into(), ran.into());
        missed += bad;
    }

    let mut cases = Map::new();
    for schedule in [Schedule::S3, Schedule::S5] {
        let mut session = Session::open(schedule)?.ok_or("the evo images are not present")?;
        for &tip in Tip::of(schedule) {
            session.reach(tip)?;
            for builder in Builder::ALL {
                session.control(builder)?;
            }
            for case in payload_cases().filter(|c| c.tip == tip) {
                let row = match session.run(case) {
                    Ok(r) => json!({
                        "cut": schedule.name(),
                        "tip": tip.name(),
                        "occurrence": case.occurrence,
                        "reply": r.reply,
                        "class": r.class,
                    }),
                    Err(e) => {
                        missed += 1;
                        json!({"cut": schedule.name(), "tip": tip.name(), "error": e})
                    }
                };
                cases.insert(case.name.into(), row);
            }
        }
    }
    eprintln!("chain_rejects: {} cases, {missed} seeds and cases missed", cases.len());

    if clean_head()? != head {
        return Err("the checkout moved during the run".into());
    }
    let report = json!({"schema": "l3-rejects/1", "head": head, "seeds": seeds, "cases": cases});
    std::fs::write(&out, serde_json::to_string_pretty(&report)? + "\n")?;
    if missed > 0 {
        return Err(format!("{missed} seeds and cases missed").into());
    }
    Ok(())
}
