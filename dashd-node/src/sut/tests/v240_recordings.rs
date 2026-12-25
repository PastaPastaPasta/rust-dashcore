//! What v24.1 makes of the recordings under `test-vectors/statedigest/regtest-v24`. v24.0.7 made
//! all but `feature_llmq_simplepose`. There `v24` is a versionbits deployment that a masternode
//! signal starts; v24.1 buries it, so its height is an argument, and adds the deployments
//! `relay_fee` and `pqai`. It also takes the limits off the asset unlocks below that height.
//! [`Adapted`] translates a run's arguments and its golden with nothing but the golden's own `dep`
//! and `cp` rows, and leaves v24.1's own recording as it is.

use std::path::{Path, PathBuf};

use dash_statedigest::{Kind, Outcome, Record, Value};

use super::state_hash::read_records;

/// A `v24` height past every recording: v24.0.7's regtest never activated it by itself.
const NEVER: i64 = 1_000_000;

/// `v24`'s bit in `bur`, after `withdrawals`.
const V24_BIT: i64 = 1 << 15;

/// The height from which `golden`'s `C` records have `v24` active, or [`NEVER`].
fn v24_height(golden: &[Record]) -> i64 {
    let since: Vec<i64> = deployments(golden)
        .filter_map(|dep| {
            let row = row(dep, "v24")?;
            (row[1].as_str() == Some("active")).then(|| row[2].as_int().expect("since"))
        })
        .collect();
    let first = since.first().copied().unwrap_or(NEVER);
    assert!(since.iter().all(|&s| s == first), "v24 activates once");
    first
}

/// The `dep` of every `C` record.
fn deployments(golden: &[Record]) -> impl Iterator<Item = &Value> {
    golden.iter().filter_map(|r| match r {
        Record::Outcome(c) if c.kind() == Kind::Connect => c.s().get("dep"),
        _ => None,
    })
}

fn row<'a>(dep: &'a Value, name: &str) -> Option<&'a [Value]> {
    let mut rows = dep.as_arr().expect("dep").iter().map(|r| r.as_arr().expect("a row"));
    rows.find(|r| r[0].as_str() == Some(name))
}

/// `args` with `v24`'s height in place of its versionbits parameters. v24.1's have it already.
pub(crate) fn args_at(args: &[String], height: i64) -> Vec<String> {
    if args.iter().any(|a| a.starts_with("-testactivationheight=v24@")) {
        return args.to_vec();
    }
    let kept = args.iter().filter(|a| !a.starts_with("-vbparams=v24:")).cloned();
    kept.chain([format!("-testactivationheight=v24@{height}")]).collect()
}

/// A golden as v24.1 has it, and `v24`'s height in it.
pub(crate) struct Adapted {
    dir: tempfile::TempDir,
    pub(crate) height: i64,
}

impl Adapted {
    /// `dir`'s `golden.jsonl.zst` and, where there is one, `replay-golden.jsonl.zst`.
    pub(crate) fn of(dir: &Path) -> Adapted {
        let out = tempfile::tempdir().unwrap();
        let mut height = None;
        for name in ["golden.jsonl", "replay-golden.jsonl"] {
            let path = dir.join(format!("{name}.zst"));
            if name.starts_with("replay") && !path.exists() {
                continue;
            }
            let mut records = read_records(&path);
            let at = v24_height(&records);
            assert_eq!(*height.get_or_insert(at), at, "one height");
            let v24_1s = deployments(&records).all(|dep| row(dep, "v24").is_none());
            let mut lines = Vec::new();
            for r in &mut records {
                let block = r.block().map(|(h, _)| h);
                if let Record::Outcome(c) = r
                    && c.kind() == Kind::Connect
                    && !v24_1s
                {
                    adapt(c);
                    if block.expect("a block") < at {
                        lift_old_limits(c);
                    }
                }
                lines.extend(r.to_line());
            }
            std::fs::write(out.path().join(name), lines).unwrap();
        }
        Adapted {
            dir: out,
            height: height.expect("a golden"),
        }
    }

    pub(crate) fn golden(&self) -> PathBuf {
        self.dir.path().join("golden.jsonl")
    }

    pub(crate) fn replay_golden(&self) -> PathBuf {
        self.dir.path().join("replay-golden.jsonl")
    }
}

/// `v24`'s row becomes its bit in `bur`; regtest's `relay_fee` never starts and `pqai` waits for
/// a signal that no recording has.
fn adapt(c: &mut Outcome) {
    let dep = c.s().get("dep").expect("dep").clone();
    let bur = c.s().get("bur").and_then(Value::as_int).expect("bur");
    assert_eq!(bur & V24_BIT, 0, "v24.0.7 buries nothing there");
    if row(&dep, "v24").expect("v24")[1].as_str() == Some("active") {
        c.s_mut().set("bur", Value::Int(bur | V24_BIT)).unwrap();
    }
    let state =
        |name, state| Value::Arr(vec![Value::string(name), Value::string(state), Value::Int(0)]);
    let old = dep.as_arr().unwrap().iter();
    let kept = old.filter(|r| r.as_arr().unwrap()[0].as_str() != Some("v24")).cloned();
    let rows = kept.chain([state("relay_fee", "failed"), state("pqai", "defined")]).collect();
    c.s_mut().set("dep", Value::Arr(rows)).unwrap();
}

/// v24.1 holds the unlocks below `v24`'s height to no limit: the pool's limit is all it has.
// Core: v24.1.0-rc.3 evo/creditpool.cpp:251-257; v24.0.7 evo/creditpool.cpp:214-227
fn lift_old_limits(c: &mut Outcome) {
    let cp = c.s().get("cp").expect("cp");
    if let Some([locked, _, unlocked, indexes]) = cp.as_arr() {
        let (locked, unlocked, indexes) = (locked.clone(), unlocked.clone(), indexes.clone());
        c.s_mut().set("cp", Value::Arr(vec![locked.clone(), locked, unlocked, indexes])).unwrap();
    } else {
        assert!(cp.is_null(), "a pool's row");
    }
}
