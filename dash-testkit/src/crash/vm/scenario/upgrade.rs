//! V-UPGRADE: the power cut while a node starts for the first time on the directory of an older one.
//!
//! The older rdashd (`--before`) syncs the fixture's chain on the host and stops; its directory is
//! the disk every lap copies. The laps are V-REINDEX's: the new rdashd starts on it with no peer, is
//! cut up to three times in a row, and then ends its first start. The cuts take turns: on a line of
//! its initialization, and in the first build of the governance collateral index, which the older
//! node did not have; on a fixture without collaterals, whose index takes some milliseconds, they
//! are all of the first kind. A cut counts when the lap's next boots show that the index was not
//! finished ([`Cuts`]). At the end the node is at the synced tip, where C1–C4 run, and the index
//! must be there and must know the fixture's collaterals: the node accepts the proposal each one
//! burns to, a tenth of them each check.

use serde::Deserialize;

use super::*;
use crate::crash::before::{NEW_INDEX as INDEX, sync};

/// Its first build starts.
pub(in crate::crash::vm) const INDEXING: &str = "govcollateralindex thread start";
/// `mnsync next` calls until a node with no peers counts its chain as synced.
const SYNC_STEPS: usize = 5;
/// A check asks for one collateral in this many, and for the last [`LAST`]: each answer costs two
/// long lines on the guest's serial console, 60 ms.
const STRIDE: usize = 10;
const LAST: usize = 50;

/// The proposals whose collaterals a fixture's chain has (`collaterals.json`).
#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct Collaterals {
    /// Their data, hex.
    pub data: String,
    pub proposals: Vec<Proposal>,
}

/// A proposal, all but its data: `txid` burns to `hash`, which its `time` makes its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
pub(super) struct Proposal {
    pub time: i64,
    pub hash: String,
    pub txid: String,
}

impl Collaterals {
    /// The fixture's: a mined one must have some, an imported one has none.
    fn load(dir: &Path) -> io::Result<Collaterals> {
        let provenance: Value = serde_json::from_slice(&fs::read(dir.join("provenance.json"))?)?;
        if !provenance["import"].is_null() {
            return Ok(Collaterals::default());
        }
        let path = dir.join("collaterals.json");
        let what = |e: String| io::Error::other(format!("{}: {e}", path.display()));
        let list = fs::read(&path).map_err(|e| what(e.to_string()))?;
        let list: Collaterals = serde_json::from_slice(&list)?;
        if list.proposals.is_empty() {
            return Err(what("no collaterals: record the fixture with --collaterals".to_owned()));
        }
        Ok(list)
    }
}

/// What a boot's console says of the new index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// Its thread did not start, or the console ends there.
    Nothing,
    /// It was building.
    Building,
    /// It was built before this boot: the node starts and ends its thread in one step, so the
    /// line that it is enabled follows at once.
    Before,
}

fn seen(console: &str) -> Seen {
    let mut lines = console.lines().skip_while(|l| !l.ends_with(INDEXING)).skip(1);
    match lines.next() {
        None => Seen::Nothing,
        Some(l) if l.contains(&format!("{INDEX} is enabled at height ")) => Seen::Before,
        // The last line may be cut short.
        Some(_) if lines.next().is_none() => Seen::Nothing,
        Some(_) => Seen::Building,
    }
}

/// A lap's cuts whose place in the first start is not known yet. A commit of the index is durable
/// before its line is on the console, so only a later boot can tell whether a cut came before the
/// index was finished.
#[derive(Default)]
pub(super) struct Cuts {
    /// The kills, and whether the index's thread had started.
    open: Vec<(usize, bool)>,
    finished: bool,
}

impl Cuts {
    /// Settles the open cuts by a later boot's `console`, as far as it can: each kill, whether it
    /// counts, and whether it came in the index's build.
    pub fn settle(&mut self, console: &str) -> Vec<(usize, bool, bool)> {
        let unfinished = match seen(console) {
            Seen::Nothing => return Vec::new(),
            Seen::Building => self.open.len(),
            // The first of them that had started the index may have finished it.
            Seen::Before => {
                self.finished = true;
                self.open.iter().position(|&(_, started)| started).unwrap_or(self.open.len())
            }
        };
        let settled = self.open.drain(..).enumerate();
        settled.map(|(i, (k, started))| (k, i < unfinished, i < unfinished && started)).collect()
    }

    /// Adds the cut `k` of the boot with `console`; false if it cannot count.
    pub fn add(&mut self, k: usize, console: &str, height: u64) -> bool {
        self.finished |= indexed(console, height);
        if self.finished || !console.contains(INIT) {
            return false;
        }
        self.open.push((k, console.contains(INDEXING)));
        true
    }
}

/// Whether `console` shows the new index built up to `height`.
pub(super) fn indexed(console: &str, height: u64) -> bool {
    console.lines().any(|l| l.ends_with(&format!("{INDEX} is enabled at height {height}")))
}

/// V-UPGRADE's start: a disk with the directory the older rdashd synced and stopped.
pub(super) fn old_disk(ctx: &Ctx, run_dir: &Path) -> io::Result<Rebuild> {
    let before = ctx
        .cfg
        .before
        .as_deref()
        .ok_or_else(|| io::Error::other("V-UPGRADE needs --before, the older rdashd"))?;
    let fixture = ctx.fixture;
    let pos = fixture.trajectory.len() - 1;
    let tip = &fixture.trajectory[pos];
    let height = height_at(fixture, pos)
        .ok_or_else(|| io::Error::other("the fixture's last block has no height"))?;
    let collaterals = Collaterals::load(&fixture.dir)?;
    let work = run_dir.join("before");
    let root = run_dir.join("source");
    private_dir(&root)?;
    let serve = fixture.dir.join("serve-final");
    sync(ctx.rt, before, &ctx.cfg.dashd, fixture, &serve, tip, &work, &root.join("node"))?;
    let disk = Disk::create_with(&run_dir.join("old.raw"), ctx.cfg.fs, Some(&root))?;
    // Both directories are the harness's own (`remove_dir_all` follows no symlink).
    fs::remove_dir_all(&root)?;
    fs::remove_dir_all(&work)?;
    println!(
        "synced by {}: height {height}, {} collaterals",
        before.display(),
        collaterals.proposals.len()
    );
    Ok(Rebuild {
        disk,
        pos,
        height,
        first: Vec::new(),
        again: Vec::new(),
        answers: Vec::new(),
        collaterals: Some((collaterals, Cell::new(0))),
    })
}

/// The proposals the run's check number `check` submits.
fn sample(proposals: &[Proposal], check: usize) -> impl Iterator<Item = &Proposal> {
    let (rest, last) = proposals.split_at(proposals.len().saturating_sub(LAST));
    rest.iter().skip(check % STRIDE).step_by(STRIDE).chain(last)
}

/// What is wrong with the new index of a node at `height`, at the run's check number `check`: it
/// must be synced there, accept each proposal with its own collateral, whose row alone burns to
/// its hash, and refuse one whose collateral nobody made.
pub(super) fn index_failures(
    rpc: &dyn NodeRpc,
    height: u64,
    collaterals: &Collaterals,
    check: usize,
) -> Vec<String> {
    match index_answers(rpc, height, collaterals, check) {
        Ok(failures) => failures,
        Err(e) => vec![format!("{INDEX}: {e}")],
    }
}

fn index_answers(
    rpc: &dyn NodeRpc,
    height: u64,
    collaterals: &Collaterals,
    check: usize,
) -> Result<Vec<String>, String> {
    let call = |method: &str, params: &[Value]| {
        rpc.call(method, params).map_err(|e| format!("{method}: {e}"))
    };
    let info = call("getindexinfo", &[json!(INDEX)])?;
    let want = json!({INDEX: {"synced": true, "best_block_height": height}});
    if info != want {
        return Err(format!("getindexinfo says {info}, not {want}"));
    }
    let mut asked = sample(&collaterals.proposals, check).peekable();
    let Some(&first) = asked.peek() else {
        return Ok(Vec::new());
    };
    for _ in 0..SYNC_STEPS {
        if call("mnsync", &[json!("status")])?["IsBlockchainSynced"] == json!(true) {
            break;
        }
        call("mnsync", &[json!("next")])?;
    }
    let submit = |p: &Proposal, txid: &str| {
        let params = [
            json!("submit"),
            json!("0"),
            json!(1),
            json!(p.time),
            json!(collaterals.data),
            json!(txid),
        ];
        rpc.call("gobject", &params).map_err(|e| e.to_string())
    };
    let mut failures = Vec::new();
    // Before the proposal is known: a second submission is answered all the same.
    let none = "11".repeat(32);
    let got = submit(first, &none);
    if !got.as_ref().is_err_and(|e| e.contains(&format!("Can't find collateral tx {none}"))) {
        failures.push(format!("{INDEX}: a transaction nobody made: {got:?}"));
    }
    for p in asked {
        let got = submit(p, &p.txid);
        if got.as_ref().ok() != Some(&json!(p.hash)) {
            failures.push(format!("{INDEX}: collateral {} of {}: {got:?}", p.txid, p.hash));
        }
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_is_there_once_it_is_enabled_at_the_tip() {
        let line = |h: u64| format!("2026-12-27T00:00:00Z {INDEX} is enabled at height {h}");
        assert!(indexed(&format!("{INDEXING}\n{}\nmore", line(1500)), 1500));
        assert!(!indexed(&line(1499), 1500));
        assert!(!indexed(&line(15000), 1500));
        assert!(!indexed(INDEXING, 1500));
    }

    fn proposals(n: usize) -> Vec<Proposal> {
        let of = |i: usize| Proposal {
            time: i as i64,
            hash: format!("hash {i}"),
            txid: format!("tx {i}"),
        };
        (0..n).map(of).collect()
    }

    #[test]
    fn ten_checks_in_a_row_ask_for_every_collateral() {
        let all = proposals(2898);
        let checks: Vec<Vec<&Proposal>> = (3..13).map(|c| sample(&all, c).collect()).collect();
        let last: Vec<&Proposal> = all[2848..].iter().collect();
        assert!(checks.iter().all(|s| s.len() < 340 && s.ends_with(&last)));
        let asked: HashSet<&Proposal> = checks.into_iter().flatten().collect();
        assert_eq!(asked.len(), all.len());
        assert!(sample(&all[..7], 4).eq(&all[..7]));
        assert_eq!(sample(&[], 4).count(), 0);
    }

    #[test]
    fn a_later_boot_settles_a_cut() {
        let line = |l: &str| format!("2026-12-27T00:00:00Z {l}\n");
        let init = line("init message: Loading block index…");
        let started = init.clone() + &line(INDEXING);
        let building = started.clone() + &line("msghand thread start") + &line("more");
        let enabled = line(&format!("{INDEX} is enabled at height 7"));
        let before = started.clone() + &enabled;
        assert_eq!(seen(&init), Seen::Nothing);
        assert_eq!(seen(&started), Seen::Nothing);
        assert_eq!(seen(&(started.clone() + "2026-12-27T00:0")), Seen::Nothing);
        assert_eq!(seen(&building), Seen::Building);
        assert_eq!(seen(&(building.clone() + &enabled)), Seen::Building);
        assert_eq!(seen(&before), Seen::Before);

        let cuts = |consoles: &[&str]| {
            let mut cuts = Cuts::default();
            for (k, console) in consoles.iter().enumerate() {
                assert!(cuts.add(k, console, 7));
            }
            cuts
        };
        let mut two = cuts(&[&init, &building]);
        assert!(two.settle(&started).is_empty());
        assert_eq!(two.settle(&building), [(0, true, false), (1, true, true)]);
        assert!(two.add(2, &init, 7));
        let mut finished = cuts(&[&init, &building, &init]);
        let settled = finished.settle(&before);
        assert_eq!(settled, [(0, true, false), (1, false, false), (2, false, false)]);
        assert!(!finished.add(3, &init, 7));
        assert!(!Cuts::default().add(0, &(building + &enabled), 7));
        assert!(!Cuts::default().add(0, "the kernel's lines", 7));
    }

    struct Canned(Value, fn(&str, &str) -> Result<Value, String>);

    impl NodeRpc for Canned {
        fn call(&self, method: &str, params: &[Value]) -> Result<Value, crate::RpcError> {
            Ok(match method {
                "getindexinfo" => self.0.clone(),
                "mnsync" => json!({"IsBlockchainSynced": true}),
                _ => {
                    let hash = format!("hash {}", params[3]);
                    return (self.1)(&hash, params[5].as_str().unwrap()).map_err(Into::into);
                }
            })
        }
    }

    #[test]
    fn the_index_must_know_every_collateral_and_nothing_else() {
        let synced = |h: u64| json!({INDEX: {"synced": true, "best_block_height": h}});
        let known = Collaterals {
            data: String::new(),
            proposals: proposals(3),
        };
        let right = |hash: &str, tx: &str| match tx.starts_with("tx") {
            true => Ok(json!(hash)),
            false => Err(format!("Can't find collateral tx {tx}")),
        };
        let failures = |info, answer| index_failures(&Canned(info, answer), 7, &known, 0).len();
        assert_eq!(failures(synced(7), right), 0);
        assert_eq!(failures(synced(6), right), 1);
        assert_eq!(failures(synced(7), |_, tx| Err(format!("Can't find collateral tx {tx}"))), 3);
        assert_eq!(failures(synced(7), |hash, _| Ok(json!(hash))), 1);
        assert_eq!(failures(synced(7), |_, _| Ok(json!("hash 1"))), 3);
    }
}
