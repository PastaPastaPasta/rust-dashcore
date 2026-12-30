//! `PruneBlockFilesManual` through V's `Flush` command, and `GetPruneHeight` after it, on `-fastprune`
//! block files. Every history here is clean.

use super::super::support::regtest_keep;
use super::*;

/// The padded blocks: several files, the lowest more than `MinBlocksToKeep()` below the tip.
const BLOCKS: u32 = 400;

/// Each file's size and last height, the current file last.
fn file_facts(s: &Stores) -> Vec<(u64, u32)> {
    s.files.read(|f| {
        (0..=f.last_file())
            .map(|n| f.file_info(n).map_or((0, 0), |i| (i.size, i.height_last)))
            .collect()
    })
}

// Core: v24.0.2 src/node/blockstorage.cpp:167-189 FindFilesToPruneManual
/// The files Core's manual selection takes at `tip` for `height`: every file but the current one,
/// with data, whose last block is at most `min(height, tip − MinBlocksToKeep())`.
fn manual_selection(files: &[(u64, u32)], height: u32, tip: u32) -> Vec<u32> {
    let bound = height.min(tip - regtest_keep());
    let current = u32::try_from(files.len() - 1).expect("a file count");
    (0..current)
        .filter(|&n| {
            let (size, last) = files[n as usize];
            size != 0 && last <= bound
        })
        .collect()
}

/// What a class R read sees after a call.
#[derive(Debug)]
struct Facts {
    have_pruned: bool,
    /// `GetPruneHeight()`.
    prune_height: Option<u32>,
    /// Each block's `BLOCK_HAVE_DATA`, by height.
    data: Vec<bool>,
}

/// One class R read over `hashes`, genesis first and the tip last.
fn facts(rig: &Rig, hashes: &[BlockHash]) -> Facts {
    let hashes = hashes.to_vec();
    let read = rig.v.query(move |q| {
        let r = q.chain.reader();
        let ids: Vec<BlockId> = hashes.iter().map(|h| r.lookup(h).expect("indexed")).collect();
        let tip = *ids.last().expect("a tip");
        Facts {
            have_pruned: q.have_pruned,
            prune_height: q.prune_height(tip),
            data: ids
                .iter()
                .map(|&id| r.entry(id).expect("an entry").status.has(Status::HAVE_DATA))
                .collect(),
        }
    });
    read.recv().expect("V answers")
}

/// Genesis and `chain`'s hashes, by height.
fn hashes(rig: &Rig, chain: &[Mined]) -> Vec<BlockHash> {
    std::iter::once(&rig.genesis).chain(chain).map(Mined::hash).collect()
}

/// After a prune of `picked`, the files' state before any prune being `files`: those files are
/// unlinked and the others kept, the blocks they held have no data and the rest keep theirs,
/// `have_pruned` and the stored `pruned_files` flag are set, and the prune height is their last
/// block's.
fn assert_pruned(
    s: &Stores,
    rig: &Rig,
    hashes: &[BlockHash],
    files: &[(u64, u32)],
    picked: &[u32],
) {
    let top = picked.iter().map(|&n| files[n as usize].1).max().expect("a selection");
    for n in 0..u32::try_from(files.len()).expect("a file count") {
        assert_eq!(unlinked(s, n), picked.contains(&n), "file {n}");
    }
    let after = facts(rig, hashes);
    assert!(after.have_pruned);
    for (height, &data) in after.data.iter().enumerate() {
        assert_eq!(data, height > top as usize, "height {height}");
    }
    assert_eq!(after.prune_height, Some(top));
    assert!(Meta::read(&*s.db).expect("meta").pruned_files);
}

/// Before any prune there is no prune height. A manual prune at a height below
/// `tip − MinBlocksToKeep()` takes the files up to that height, and its reply is held while W is
/// at the prune's unlink: it comes once the files are unlinked, the cleared entries have no data,
/// `have_pruned` is set and `pruned_files` is stored, and the prune height is then the pruned
/// files' last block. A second at the tip is bounded by `MinBlocksToKeep()` instead. That block
/// stored again, as `getblockfrompeer` brings it, has no undo data and stays the prune height.
#[test]
fn a_manual_prune_replies_once_its_files_are_unlinked_and_cleared() {
    let s = Stores::pruned();
    let off = Arc::new(AtomicBool::new(false));
    let (mut rig, chain, obs) = pruned_node(&s, BLOCKS, 0, &off);
    let tip = chain.last().expect("a tip").height;
    let (files, hashes) = (file_facts(&s), hashes(&rig, &chain));
    let before = facts(&rig, &hashes);
    assert!(!before.have_pruned);
    assert!(before.data.iter().all(|&d| d), "every block stored");
    assert_eq!(before.prune_height, None, "before any prune");
    assert!(!Meta::read(&*s.db).expect("meta").pruned_files);

    let height = files[0].1;
    assert!(height < tip - regtest_keep(), "the manual height binds");
    let picked = manual_selection(&files, height, tip);
    assert_eq!(picked, [0]);
    s.fs.unlink.arm();
    let held = ReleaseOnDrop(&s.fs.unlink);
    let reply = rig.v.prune_block_files_manual(height);
    assert!(s.fs.unlink.wait_held(), "W at the prune's unlink");
    assert!(reply.recv_timeout(Duration::from_millis(200)).is_none(), "no reply before the unlink");
    s.fs.unlink.release();
    drop(held);
    assert_eq!(reply.recv_timeout(PROMPT), Some(Ok(())));
    assert_pruned(&s, &rig, &hashes, &files, &picked);

    let wider = manual_selection(&files, tip, tip);
    assert!(wider.len() > picked.len(), "MinBlocksToKeep() allows more: {wider:?}");
    assert_eq!(rig.v.prune_block_files_manual(tip).recv(), Ok(()));
    let rest: Vec<u32> = wider.iter().copied().filter(|n| !picked.contains(n)).collect();
    assert_eq!(selected(&obs.marks()), [picked.clone(), rest], "the second takes only the rest");
    assert_pruned(&s, &rig, &hashes, &files, &wider);
    let last = facts(&rig, &hashes).prune_height.expect("pruned");
    rig.accept(&chain[last as usize - 1]);
    let again = facts(&rig, &hashes);
    assert!(again.data[last as usize], "stored again");
    assert_eq!(again.prune_height, Some(last), "no undo data");
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(exit.have_pruned);
    rig.assert_no_abort();
}

/// While a dump's evo section reads block files, an automatic prune is left for a later flush and
/// a manual one waits; both then take the files they would have taken.
#[test]
fn a_prune_during_a_dump_s_section_comes_after_it() {
    for manual in [false, true] {
        let s = Stores::pruned();
        let on = Arc::new(AtomicBool::new(false));
        let (mut rig, chain, obs) = pruned_node(&s, BLOCKS, 1, &on);
        let tip = chain.last().expect("a tip").height;
        let (files, hashes) = (file_facts(&s), hashes(&rig, &chain));
        let picked = manual_selection(&files, tip, tip);
        assert!(!picked.is_empty());
        let hold = s.hub.hold_prune();
        let reply = if manual {
            let reply = rig.v.prune_block_files_manual(tip);
            assert!(reply.recv_timeout(Duration::from_millis(200)).is_none(), "it waits");
            drop(hold);
            reply
        } else {
            on.store(true, Ordering::SeqCst);
            s.files
                .mutate(|f| {
                    f.rearm_check_for_pruning();
                    Ok(())
                })
                .expect("armed");
            assert_eq!(rig.v.flush(FlushStateMode::Always).recv(), Ok(()));
            assert!(selected(&obs.marks()).is_empty(), "left armed");
            assert!(s.files.read(|f| f.check_for_pruning()), "left armed");
            drop(hold);
            rig.v.flush(FlushStateMode::Always)
        };
        assert_eq!(reply.recv_timeout(PROMPT), Some(Ok(())));
        assert_eq!(selected(&obs.marks()), std::slice::from_ref(&picked));
        assert_pruned(&s, &rig, &hashes, &files, &picked);
        let exit = rig.stop();
        assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
        rig.assert_no_abort();
    }
}

/// A manual height of 0 is none, as Core's `nManualPruneHeight > 0` reads it, and so is a plain
/// NONE flush: with the automatic check off, neither decides, selects or unlinks anything, and
/// no block is pruned.
#[test]
fn a_manual_height_of_0_and_none_prune_nothing() {
    let s = Stores::pruned();
    let off = Arc::new(AtomicBool::new(false));
    let (mut rig, chain, obs) = pruned_node(&s, BLOCKS, 0, &off);
    let tip = chain.last().expect("a tip").height;
    let (files, hashes) = (file_facts(&s), hashes(&rig, &chain));
    assert!(!manual_selection(&files, tip, tip).is_empty(), "a manual height would prune");
    assert_eq!(rig.v.prune_block_files_manual(0).recv(), Ok(()));
    assert_eq!(rig.v.flush(FlushStateMode::None).recv(), Ok(()));
    let marks = obs.marks();
    assert!(!marks.iter().any(|m| matches!(m, ObsMark::PruneDecision { .. })), "{marks:?}");
    assert!(selected(&marks).is_empty());
    for n in 0..u32::try_from(files.len()).expect("a file count") {
        assert!(!unlinked(&s, n), "file {n}");
    }
    let after = facts(&rig, &hashes);
    assert!(!after.have_pruned);
    assert!(after.data.iter().all(|&d| d), "every block stored");
    assert_eq!(after.prune_height, None);
    assert!(!Meta::read(&*s.db).expect("meta").pruned_files);
    let exit = rig.stop();
    assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
    assert!(!exit.have_pruned);
    rig.assert_no_abort();
}
