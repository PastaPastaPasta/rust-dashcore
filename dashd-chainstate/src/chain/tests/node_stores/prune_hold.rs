//! Pruned entries and the startup hold (DEC-1620 (DEC-2134)): `CheckBlockIndex` over entries a
//! real prune clear left without data, with and without the hold, an automatic prune at the
//! hold's first Core-placed flush, and the later armed checks of a long startup ABC in the hold.

use super::super::support::{regtest_keep, sorted};
use super::*;
use crate::chain::check::check_block_index_holding;
use crate::chain::load::LoadPrune;
use crate::chain::{NodeBlockIndex, load_chain_tip};

/// The padded blocks under the forks: several `-fastprune` files below `MinBlocksToKeep()`.
const BASE: u32 = 400;

/// [`BASE`] padded blocks, then forks `[main, side, other]` of two blocks on them, every block
/// accepted and main's the tip. As [`three_forks`](super::super::failure::three_forks), the side's
/// headers go first and the other's last, so after a load the side's blocks outrank the main's at
/// the same height, which outrank the other's.
fn forked(s: &Stores, seams: Seams) -> (Rig, [Vec<Mined>; 3]) {
    let rig = Rig::with(s.config_with(seams));
    let base = padded_branch(&rig.p, &rig.genesis, BASE);
    for m in &base {
        rig.accept(m);
    }
    let top = base.last().expect("a base");
    let forks = [0, 1, 2].map(|salt| branch(&rig.p, top, 2, salt));
    let [main, side, other] = &forks;
    for headers in [side, main, other] {
        rig.headers(headers);
    }
    for m in forks.iter().flatten() {
        rig.accept(m);
    }
    assert_eq!(tip(&rig), rig.id(&main[1]));
    (rig, forks)
}

/// The files Core's automatic selection takes at `tip` with every byte over target: those whose
/// blocks are all at least `MinBlocksToKeep()` below it.
fn prunable(s: &Stores, tip: u32) -> Vec<u32> {
    let plan =
        s.files.read(|f| f.plan_files_to_prune(1, 0, regtest_keep(), Some(tip), tip as i32, false));
    assert!(!plan.files.is_empty(), "files below MinBlocksToKeep()");
    plan.files
}

/// The block file of `m` in `chain`, and whether its data is there.
fn data_of(chain: &HeaderChain, m: &Mined) -> (Option<i32>, bool) {
    let r = chain.reader();
    let e = r.entry(r.lookup(&m.hash()).expect("indexed")).expect("an entry");
    (e.file, e.status.has(Status::HAVE_DATA))
}

/// `load_chain_tip` at `a2` on `chain`, as the restart runs it: the tied-candidate fallback, whose
/// recorded candidate set this returns with the index.
fn tied_fallback(chain: &mut HeaderChain, a2: BlockId) -> NodeBlockIndex {
    let mut idx = NodeBlockIndex::load(chain);
    let kept = chain.private_tip().is_some_and(|(t, _)| t.id == a2);
    load_chain_tip(chain, &mut idx, a2).expect("the tied-candidate fallback");
    if kept {
        let reader = chain.reader();
        LoadPrune::decide(&reader, &idx, a2)
            .expect("the tied-candidate fallback")
            .run(&mut idx, &reader, a2);
    }
    idx
}

/// `CheckBlockIndex` with `have_pruned` over entries a real prune clear left without data,
/// on the files Core's automatic selection takes. Without the startup hold it passes; it fails
/// without `have_pruned`, so the pruned rules ran. In the startup hold, built as the merged
/// tied-candidate fallback tests build it, it passes too, and still fails on the recorded
/// candidate set once the hold is off: the hold's exemption is unchanged over pruned entries.
#[test]
fn check_block_index_passes_over_pruned_entries_with_and_without_the_startup_hold() {
    let never_pruned = "if we've never pruned, HAVE_DATA should be equivalent to nTx > 0";

    let s = Stores::pruned();
    let (mut rig, [main, ..]) = forked(&s, Seams::default());
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    let (mut chain, mut idx) = (exit.chain, exit.idx);
    let files = prunable(&s, main[1].height);
    let cleared = idx.prune_clear(&mut chain, &files).expect("the clear");
    assert!(!cleared.is_empty());
    let check = |idx: &NodeBlockIndex, have_pruned, holding| {
        check_block_index_holding(&chain, idx, have_pruned, holding).map_err(|e| e.what)
    };
    assert_eq!(check(&idx, true, false), Ok(()));
    assert_eq!(check(&idx, false, false), Err(never_pruned));

    let s = Stores::pruned();
    let (mut rig, [main, side, other]) = forked(&s, Seams::default());
    let [a2, b2, c2] = [&main[1], &side[1], &other[1]].map(|m| rig.id(m));
    assert!(b2 < a2 && a2 < c2);
    assert_eq!(rig.v.invalidate_block(main[0].hash()).recv(), Ok(Ok(())));
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    let mut chain = exit.chain;
    let mut idx = tied_fallback(&mut chain, a2);
    assert_eq!(sorted(idx.tied_kept().iter().copied()), [c2]);
    let files = prunable(&s, main[1].height);
    let cleared = idx.prune_clear(&mut chain, &files).expect("the clear");
    assert!(!cleared.is_empty());
    assert!(data_of(&chain, &other[1]).1, "the recorded candidate keeps its data");
    let check = |idx: &NodeBlockIndex, have_pruned, holding| {
        check_block_index_holding(&chain, idx, have_pruned, holding).map_err(|e| (e.what, e.id))
    };
    assert_eq!(check(&idx, true, true), Ok(()));
    let rule = "a block worse than the tip, or with an unseen parent, is a candidate";
    assert_eq!(check(&idx, true, false), Err((rule, c2)));
    assert!(matches!(check(&idx, false, true), Err((what, _)) if what == never_pruned));
}

/// In the startup hold (the tied-candidate fallback, its recorded candidate set `{c2}`), the
/// first Core-placed flush of startup's ABC takes the armed automatic check. Its selection, Core's
/// `FindFilesToPrune` at that step's tip, prunes the files below `MinBlocksToKeep()` and none
/// holding a block of the recorded candidate set. That selection is the ABC's only one;
/// `CheckBlockIndex` passes over the pruned entries after the ABC, which ends on the side's tip
/// with the candidate's data kept. The test covers the hold's first flush only.
/// The startup hold is built as the merged tied-candidate fallback tests build it.
#[test]
fn an_automatic_prune_at_the_startup_holds_first_flush_keeps_the_recorded_candidate_set() {
    let s = Stores::pruned();
    let off = Arc::new(AtomicBool::new(false));
    let seams = Seams {
        prune: s.prune_host(1, &off),
        ..Seams::default()
    };
    let (mut rig, [main, side, other]) = forked(&s, seams);
    let [a1, a2, b2, c2] = [&main[0], &main[1], &side[1], &other[1]].map(|m| rig.id(m));
    assert!(b2 < a2 && a2 < c2);
    rig.on_v(|v| v.flush_now(FlushStateMode::Always));
    let mut exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(!exit.have_pruned, "nothing pruned before the restart");
    let mut ix = exit.chain.node_index().expect("node");
    ix.modify(a1, |g| g.status = Status(g.status.bits() | Status::FAILED_VALID));
    ix.modify(a2, |g| g.status = Status(g.status.bits() | Status::FAILED_CHILD));
    let recorded = tied_fallback(&mut exit.chain, a2).tied_kept().clone();
    assert_eq!(sorted(recorded.iter().copied()), [c2]);
    let (c2_file, _) = data_of(&exit.chain, &other[1]);
    let c2_file = u32::try_from(c2_file.expect("stored")).expect("a file");
    // Core's selection at the first step's flush, at a2's height.
    let first = prunable(&s, main[1].height);
    assert!(!first.contains(&c2_file));
    s.files
        .mutate(|f| {
            f.rearm_check_for_pruning();
            Ok(())
        })
        .expect("armed");

    let obs = Arc::new(RecordingObserver::default());
    let seams = Seams {
        prune: Box::new(FilesPruneHost {
            files: s.files.clone(),
            target: 1,
            prune_after_height: 0,
            min_blocks_to_keep: regtest_keep(),
        }),
        obs: obs.clone(),
        ..Seams::default()
    };
    let files = Box::new(s.block_files());
    let mut rig = Rig::restart_with(exit, files, a2, s.config_with(seams)).expect("V restarts");
    assert_eq!(rig.init, Ok(Ok(())));
    assert_eq!(tip(&rig), rig.id(&side[1]));
    let marks = obs.marks();
    let picked: Vec<(Vec<u32>, u32)> = marks
        .iter()
        .filter_map(|m| match m {
            ObsMark::PruneSelected {
                files,
                bound,
                ..
            } => Some((files.clone(), *bound)),
            _ => None,
        })
        .collect();
    let bound = main[1].height - regtest_keep();
    assert_eq!(picked, [(first.clone(), bound)], "one prune, at the first step");
    assert!(!first.contains(&c2_file), "{first:?} holds no recorded candidate");
    rig.assert_check_block_index();
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(exit.have_pruned);
    assert!(first.iter().all(|&f| unlinked(&s, f)));
    assert_eq!(data_of(&exit.chain, &other[1]), (Some(c2_file as i32), true));
}

/// [`padded_branch`] with coinbase salt `salt` and `pad` bytes of padding, so branches on one
/// parent differ.
fn salted_padded_branch(
    p: &ChainSetup,
    parent: &Mined,
    n: u32,
    salt: u32,
    pad: usize,
) -> Vec<Mined> {
    let mut out: Vec<Mined> = Vec::new();
    for _ in 0..n {
        let prev = out.last().unwrap_or(parent);
        let height = prev.height + 1;
        let cb = coinbase_with_padding(&cb_script(height, salt), pad);
        let block = mine(p, prev.hash(), prev.time() + SPACING, vec![cb]);
        out.push(Mined {
            block,
            height,
        });
    }
    out
}

/// At one automatic prune decision: whether V held for startup's ABC (`None` before V started),
/// and the watched entry's file and data.
type AtDecision = (Option<bool>, Option<i32>, bool);

/// Each automatic prune decision's [`AtDecision`].
struct AtDecisions {
    inner: Arc<RecordingObserver>,
    v: Arc<std::sync::OnceLock<crate::chain::ChainHandle>>,
    watch: BlockId,
    seen: Mutex<Vec<AtDecision>>,
}

impl FlushObserver for AtDecisions {
    fn mark(&self, m: ObsMark) {
        if let ObsMark::PruneDecision {
            manual: None,
            ..
        } = &m
        {
            let at = self.v.get().map(|v| {
                let e = v.reader().entry(self.watch).expect("an entry");
                (v.holds_for_startup_abc(), e.file, e.status.has(Status::HAVE_DATA))
            });
            self.seen.lock().expect("seen").push(match at {
                Some((holding, file, data)) => (Some(holding), file, data),
                None => (None, None, false),
            });
        }
        self.inner.mark(m);
    }
}

/// In the startup hold (the tied-candidate fallback, its recorded candidate set `{cN}`) over long
/// forks, each spanning several `-fastprune` files, with the recorded candidate's file before the
/// last one. Startup's ABC disconnects and connects
/// a fork's length, and its connects arm the automatic check again in fresh rev files. Asserted:
/// the first automatic decision selects the files `MinBlocksToKeep()` below its tip allows, at
/// that bound; every later armed decision in the hold selects nothing; at each decision V holds,
/// and the recorded candidate keeps its file and data, as after the stop; each cleared entry
/// loses `HAVE_DATA`, `HAVE_UNDO` and its file; the ABC ends with the
/// hold over on the side's tip, with no abort or fatal and `CheckBlockIndex` passing.
/// The startup hold is built as the merged tied-candidate fallback tests build it.
#[test]
fn a_long_startup_hold_prunes_only_at_its_first_flush_and_keeps_the_recorded_candidate_set() {
    let keep = regtest_keep();
    let s = Stores::pruned();
    let off = Arc::new(AtomicBool::new(false));
    let seams = Seams {
        prune: s.prune_host(1, &off),
        ..Seams::default()
    };
    let mut rig = Rig::with(s.config_with(seams));
    let base = padded_branch(&rig.p, &rig.genesis, BASE);
    for m in &base {
        rig.accept(m);
    }
    let top = base.last().expect("a base");
    let n = rig.p.consensus.dip0003_height.to_u32() - 1 - top.height;
    let forks = [1, 2, 3].map(|salt| salted_padded_branch(&rig.p, top, n, salt, 6000));
    let [main, side, other] = &forks;
    for headers in [side, main, other] {
        rig.headers(headers);
    }
    for m in [main, other, side].into_iter().flatten() {
        rig.accept(m);
    }
    let ids = |b: &[Mined]| b.iter().map(|m| rig.id(m)).collect::<Vec<_>>();
    let (a, b, c) = (ids(main), ids(side), ids(other));
    let (an, bn, cn) = (a[a.len() - 1], b[b.len() - 1], c[c.len() - 1]);
    assert_eq!(tip(&rig), an);
    let r = rig.v.reader().clone();
    let cn_file = r.entry(cn).expect("an entry").file.expect("stored");
    let cn_file = u32::try_from(cn_file).expect("a file");
    assert!(cn_file < s.files.read(|f| f.last_file()), "cN's file is not the last");
    rig.on_v(|v| v.flush_now(FlushStateMode::Always));
    let mut exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(!exit.have_pruned, "nothing pruned before the restart");
    let mut ix = exit.chain.node_index().expect("node");
    ix.modify(a[0], |g| g.status = Status(g.status.bits() | Status::FAILED_VALID));
    for &id in &a[1..] {
        ix.modify(id, |g| g.status = Status(g.status.bits() | Status::FAILED_CHILD));
    }
    let recorded = tied_fallback(&mut exit.chain, an).tied_kept().clone();
    assert_eq!(sorted(recorded.iter().copied()), [cn]);
    let a_top = main.last().expect("aN").height;
    let first = prunable(&s, a_top);
    assert!(!first.contains(&cn_file));
    let before: Vec<(BlockId, u32)> = {
        let r = exit.chain.reader();
        let mut out = Vec::new();
        let mut at = r.lookup(&top.hash());
        while let Some(id) = at {
            let e = r.entry(id).expect("an entry");
            if e.file.is_some_and(|f| first.contains(&u32::try_from(f).expect("a file"))) {
                out.push((id, e.status.bits()));
            }
            at = e.prev;
        }
        out
    };
    assert!(!before.is_empty());
    s.files
        .mutate(|f| {
            f.rearm_check_for_pruning();
            Ok(())
        })
        .expect("armed");

    let handle = Arc::new(std::sync::OnceLock::new());
    let tap = Arc::new(AtDecisions {
        inner: Arc::new(RecordingObserver::default()),
        v: handle.clone(),
        watch: cn,
        seen: Mutex::default(),
    });
    let seams = Seams {
        prune: Box::new(FilesPruneHost {
            files: s.files.clone(),
            target: 1,
            prune_after_height: 0,
            min_blocks_to_keep: keep,
        }),
        obs: tap.clone(),
        ..Seams::default()
    };
    let cfg = RigConfig {
        before_init: Some(Box::new(move |v: &crate::chain::ChainHandle| {
            assert!(v.holds_for_startup_abc());
            assert!(handle.set(v.clone()).is_ok());
        })),
        ..s.config_with(seams)
    };
    let files = Box::new(s.block_files());
    let mut rig = Rig::restart_with(exit, files, an, cfg).expect("V restarts");
    assert_eq!(rig.init, Ok(Ok(())));
    assert!(!rig.v.holds_for_startup_abc(), "the hold is over");
    assert_eq!(tip(&rig), bn);
    assert!(rig.abort.messages().is_empty(), "{:?}", rig.abort.messages());

    let marks = tap.inner.marks();
    let decisions: Vec<Vec<u32>> = marks
        .iter()
        .filter_map(|m| match m {
            ObsMark::PruneDecision {
                files,
                manual: None,
                ..
            } => Some(files.clone()),
            _ => None,
        })
        .collect();
    let picked: Vec<(Vec<u32>, u32)> = marks
        .iter()
        .filter_map(|m| match m {
            ObsMark::PruneSelected {
                files,
                bound,
                ..
            } => Some((files.clone(), *bound)),
            _ => None,
        })
        .collect();
    let bound = a_top - keep;
    assert_eq!(picked, [(first.clone(), bound)], "one prune, at the first decision");
    let (head, later) = decisions.split_first().expect("a decision");
    assert_eq!(head, &first);
    assert!(!later.is_empty(), "later armed decisions in the hold");
    assert!(later.iter().all(Vec::is_empty), "{later:?}");
    let seen = tap.seen.lock().expect("seen").clone();
    assert_eq!(seen.len(), decisions.len());
    assert!(
        seen.iter().all(|&(holding, file, data)| holding == Some(true)
            && file == Some(cn_file as i32)
            && data),
        "{seen:?}"
    );

    rig.assert_check_block_index();
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(exit.have_pruned);
    assert!(first.iter().all(|&f| unlinked(&s, f)));
    let r = exit.chain.reader();
    for &(id, bits) in &before {
        let e = r.entry(id).expect("an entry");
        assert_eq!(e.status.bits(), bits & !(Status::HAVE_DATA | Status::HAVE_UNDO), "{id:?}");
        assert_eq!(e.file, None, "{id:?}");
    }
    assert_eq!(data_of(&exit.chain, other.last().expect("cN")), (Some(cn_file as i32), true));
}
