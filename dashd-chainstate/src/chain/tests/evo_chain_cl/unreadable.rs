//! A stored block whose bytes on disk are damaged, where the evo state reads it back: it stops the
//! node, marks no block, and the node goes on once the file is whole again (V241-135; rc.3's
//! `BlockDataReadError`).

use dash_chain::Status;
use dash_primitives::SpecialPayload;

use super::*;
use crate::chain::reply::WaitError;

impl Run {
    /// Damages `h`'s stored header, or mends it when called again.
    fn damage(&self, h: u32) {
        let e = self.rig.v.reader().entry(self.id(h)).expect("indexed");
        assert_eq!(e.file, Some(0), "one block file");
        self.kept.flip_block_byte(e.data_pos + 40);
    }

    /// The heights of the first signed commitment, of a rotated quorum or not, whose work block
    /// carries a ChainLock: the block that mines it and the work block, 8 below the quorum's cycle
    /// base.
    fn quorum(&self, rotated: bool) -> (u32, u32) {
        let signed = |tx: &Arc<Tx>| {
            let Some(Ok(d)) = tx.payload() else {
                return None;
            };
            let SpecialPayload::QuorumCommitment(_) = d.payload() else {
                return None;
            };
            d.commitment().filter(|qc| !qc.is_null())?;
            // version(2) height(4), then version(2) type(1) quorum hash(32) index(2, if rotated).
            let raw = tx.to_mutable().extra_payload().clone();
            let indexed = matches!(raw[6], 2 | 4);
            if indexed != rotated {
                return None;
            }
            let index = if indexed {
                u32::from(raw[41])
            } else {
                0
            };
            Some((<[u8; 32]>::try_from(&raw[9..41]).expect("a hash"), index))
        };
        let mut found = self.blocks.iter().flat_map(|m| {
            m.block.txs().iter().filter_map(signed).filter_map(|(hash, index)| {
                let hash = BlockHash::from(hash);
                let base = self.blocks.iter().find(|b| b.hash() == hash).expect("the base").height;
                let work = base - index - 8;
                cbtx_cl(self.at(work)).filter(|(_, sig)| *sig != [0; 96]).map(|_| (m.height, work))
            })
        });
        found.next().expect("a quorum chosen by a ChainLock")
    }

    /// V has stopped with one report, `report` and the read of `h`, and has marked no block up to
    /// `m`, `m` included.
    fn assert_stopped(&self, m: u32, h: u32, report: &str) {
        let want = format!(
            "{report}: evo store read failed: Failed to read block {}: ",
            self.at(h).hash()
        );
        let reports = self.kept.reports();
        assert!(matches!(&reports[..], [(text, None)] if text.starts_with(&want)), "{reports:?}");
        for b in &self.blocks[..m as usize] {
            assert!(!self.rig.status(b).has(Status::FAILED_MASK), "{} is marked", b.height);
        }
    }

    /// V stops on `m` as [`Self::assert_stopped`] has it, and once `h`'s bytes are whole a
    /// restarted V connects `m` by itself and takes the rest of the run.
    fn stops_and_goes_on(self, m: u32, h: u32, report: &str) {
        self.stops_until(m, h, report, |run| run.damage(h));
    }

    /// The same, where `mend` makes `h` readable again.
    fn stops_until(mut self, m: u32, h: u32, report: &str, mend: impl FnOnce(&Run)) {
        self.rig.submit_stopping(self.at(m), "V stops on the unreadable block");
        self.assert_stopped(m, h, report);
        mend(&self);
        let exit = self.rig.stop();
        self.reopen_after(exit, m - 1);
        assert_eq!(tip(&self.rig), self.id(m), "the stored block connects at the start");
        for b in &self.blocks[m as usize..] {
            assert_eq!(self.submit(b), "ok", "{}", b.height);
        }
    }
}

/// The block whose ChainLock chooses a quorum's members: without the ChainLock they would be
/// others, the valid commitment would fail against their keys, and its block would keep the mark.
/// A restart leaves no members in memory. The run has only four masternodes, so its rotated
/// quorums have the same members either way: that case shows the stop alone.
// Core: v24.1.0-rc.3 src/llmq/utils.cpp:106 ModifierFromWorkBlockData
fn an_unreadable_work_block(rotated: bool) {
    let mut run = Run::new();
    let (mined, work) = run.quorum(rotated);
    run.connect_to(mined - 1);
    run.reopen(mined - 1);
    run.damage(work);
    run.stops_and_goes_on(mined, work, "quorum block processor: quorum members");
}

/// A block that cannot be read because no file descriptor is free stops a connecting node like a
/// damaged one: a lock or a signature can be dropped for it, a block's connection cannot.
#[test]
fn a_work_block_without_a_free_descriptor_stops_the_connection() {
    let mut run = Run::new();
    let (mined, work) = run.quorum(false);
    run.connect_to(mined - 1);
    run.reopen(mined - 1);
    let set = |run: &Run, fault| *run.watch.no_descriptor.lock().expect("no descriptor") = fault;
    let text = format!("Failed to read block {}: ", run.at(work).hash());
    set(&run, Some((run.id(work), text)));
    let report = "quorum block processor: quorum members";
    run.stops_until(mined, work, report, |run| set(run, None));
}

#[test]
fn an_unreadable_work_block_stops_the_node() {
    an_unreadable_work_block(false);
}

#[test]
fn a_rotated_quorums_unreadable_work_block_stops_the_node() {
    an_unreadable_work_block(true);
}

/// The parent of the first block after a start, whose ChainLock bounds the block's: without it
/// step 10 would skip both bounds.
// Core: v24.1.0-rc.3 src/evo/specialtxman.cpp:63 GetCoinbaseChainlock
#[test]
fn an_unreadable_parent_stops_the_node() {
    let mut run = Run::new();
    run.connect_to(309);
    run.reopen(309);
    run.damage(309);
    run.stops_and_goes_on(310, 309, "GetCoinbaseChainlock");
}

/// The same parent, read for a proposal: V stops there too, before any verdict on it.
// Core: v24.1.0-rc.3 src/validation.cpp:5603-5604 TestBlockValidity
#[test]
fn a_proposal_over_an_unreadable_parent_stops_the_node() {
    let mut run = Run::new();
    run.connect_to(309);
    run.reopen(309);
    run.damage(309);
    let tested = run.rig.v.test_block_validity(run.at(310).block.clone(), true, true).recv();
    assert!(matches!(tested, Err(WaitError::Disconnected)), "{tested:?}");
    run.assert_stopped(309, 309, "GetCoinbaseChainlock");
}
