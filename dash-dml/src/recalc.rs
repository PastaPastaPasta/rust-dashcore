//! Verification of stored DML diffs against snapshots (`evodb verify`).

use dash_primitives::BlockHash;

use crate::process::DISK_SNAPSHOT_PERIOD;
use crate::{DmlReader, MnList, StoreError};

/// Core's `CDeterministicMNManager::RecalcDiffsResult`.
// Core: evo/deterministicmns.cpp:1191 CDeterministicMNManager::RecalculateAndRepairDiffs
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecalcDiffsResult {
    pub start_height: i32,
    pub stop_height: i32,
    pub diffs_recalculated: usize,
    pub snapshots_verified: usize,
    pub verification_errors: Vec<String>,
    pub repair_errors: Vec<String>,
}

/// First Core snapshot height at or below `start` (clamped at `dip3`).
// Core: evo/deterministicmns.cpp:1312 CDeterministicMNManager::CollectSnapshotBlocks
fn snapshot_start_height(dip3: i32, start: i32) -> i32 {
    let s = start.max(dip3);
    (s - s.rem_euclid(DISK_SNAPSHOT_PERIOD)).max(dip3)
}

/// Core's `CollectSnapshotBlocks` heights: `dip3` and every multiple of 576 above it up to `stop`.
// Core: evo/deterministicmns.cpp:1312 CDeterministicMNManager::CollectSnapshotBlocks
pub fn snapshot_heights(dip3: i32, start: i32, stop: i32) -> Vec<i32> {
    let mut h = Some(snapshot_start_height(dip3, start));
    let mut out = Vec::new();
    while let Some(cur) = h.filter(|&cur| cur <= stop) {
        out.push(cur);
        h = (cur / DISK_SNAPSHOT_PERIOD + 1).checked_mul(DISK_SNAPSHOT_PERIOD);
    }
    out
}

fn decode_opt<T>(res: Result<Option<T>, StoreError>) -> Result<Option<T>, StoreError> {
    res.or_else(|e| matches!(e, StoreError::Decode(_)).then_some(None).ok_or(e))
}

/// The verify half of Core's `RecalculateAndRepairDiffs` and `VerifySnapshotPair`.
// Core: evo/deterministicmns.cpp:1191 RecalculateAndRepairDiffs, :1362 VerifySnapshotPair
pub fn verify_diffs<R: DmlReader + ?Sized>(
    store: &R,
    dip3: i32,
    mut start: i32,
    stop: i32,
    ancestor: impl Fn(i32) -> Option<BlockHash>,
    repair: bool,
) -> Result<RecalcDiffsResult, StoreError> {
    let mut res = RecalcDiffsResult::default();
    (res.start_height, res.stop_height) = (start, stop);
    if start < dip3 {
        if stop < dip3 || ancestor(dip3).is_none() {
            res.verification_errors
                .push(format!("Stop height {stop} is below DIP0003 activation height {dip3}"));
            return Ok(res);
        }
        (start, res.start_height) = (dip3, dip3);
    }
    let snaps: Vec<_> = snapshot_heights(dip3, start, stop)
        .into_iter()
        .map_while(|h| Some((h, ancestor(h)?)))
        .collect();
    if snaps.len() < 2 {
        let msg = match snaps.len() {
            0 => "Could not find starting snapshot".into(),
            n => format!("Need at least 2 snapshots, found {n}"),
        };
        res.verification_errors.push(msg);
        return Ok(res);
    }
    'pairs: for i in 0..snaps.len() - 1 {
        let ((from_h, from_hash), (to_h, to_hash)) = (snaps[i], snaps[i + 1]);
        let from_snap = decode_opt(store.mn_list_snapshot(&from_hash))?;
        let to_snap = decode_opt(store.mn_list_snapshot(&to_hash))?;
        let (mut list, to_snap) = match (from_snap, to_snap) {
            (Some(f), Some(t)) => ((*f).clone(), t),
            (None, Some(t)) if from_h == dip3 => (MnList::new(from_hash, from_h, 0), t),
            (f, _) => {
                let h = if f.is_none() && from_h != dip3 {
                    from_h
                } else {
                    to_h
                };
                let msg = format!(
                    "CRITICAL: Snapshot missing at height {h}. \
                     This cannot be repaired by this tool - full reindex required."
                );
                if repair {
                    res.repair_errors.push(msg);
                } else {
                    res.verification_errors.push(msg);
                }
                return Ok(res);
            }
        };
        for h in (from_h + 1)..=to_h {
            let Some(hash) = ancestor(h) else {
                res.verification_errors.push(format!("Failed to get ancestor at height {h}"));
                continue 'pairs;
            };
            let Some(diff) = decode_opt(store.mn_list_diff(&hash))? else {
                res.verification_errors.push(format!("Failed to read diff at height {h}"));
                continue 'pairs;
            };
            let mut record = (*diff).clone();
            record.height = h;
            if let Err(err) = list.apply_record(hash, &record) {
                res.verification_errors
                    .push(format!("Exception during verification: {}", err.core_message()));
                continue 'pairs;
            }
        }
        if list.is_equal(&to_snap) {
            res.snapshots_verified += 1;
        } else {
            res.verification_errors.push(format!(
                "Verification failed between snapshots at heights {from_h} and {to_h}: \
                 Applied diffs do not match target snapshot"
            ));
        }
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use dash_consensus::ChainAncestry as _;

    use super::*;
    use crate::diff::DmlDelta;
    use crate::store::{EvoDelta, MemEvoStore};
    use crate::testkit::{MemChain, dmn};
    use crate::{MnListDiff, MnListDiffRecord, MnType};

    struct FaultStore<R> {
        inner: R,
        decode_diffs: BTreeSet<BlockHash>,
        decode_snaps: BTreeSet<BlockHash>,
        omit_diffs: BTreeSet<BlockHash>,
        omit_snaps: BTreeSet<BlockHash>,
        override_diffs: BTreeMap<BlockHash, Arc<MnListDiffRecord>>,
        io_fail: Option<BlockHash>,
    }

    impl<R> FaultStore<R> {
        fn new(inner: R) -> Self {
            Self {
                inner,
                decode_diffs: BTreeSet::new(),
                decode_snaps: BTreeSet::new(),
                omit_diffs: BTreeSet::new(),
                omit_snaps: BTreeSet::new(),
                override_diffs: BTreeMap::new(),
                io_fail: None,
            }
        }
    }

    impl<R: DmlReader> DmlReader for FaultStore<R> {
        fn mn_list_snapshot(&self, block: &BlockHash) -> Result<Option<Arc<MnList>>, StoreError> {
            if self.io_fail == Some(*block) {
                return Err(StoreError::read("injected io fault"));
            }
            if self.decode_snaps.contains(block) {
                return Err(StoreError::decode("corrupt snapshot"));
            }
            if self.omit_snaps.contains(block) {
                return Ok(None);
            }
            self.inner.mn_list_snapshot(block)
        }

        fn mn_list_diff(
            &self,
            block: &BlockHash,
        ) -> Result<Option<Arc<MnListDiffRecord>>, StoreError> {
            if self.io_fail == Some(*block) {
                return Err(StoreError::read("injected io fault"));
            }
            if self.decode_diffs.contains(block) {
                return Err(StoreError::decode("corrupt diff"));
            }
            if self.omit_diffs.contains(block) {
                return Ok(None);
            }
            if let Some(diff) = self.override_diffs.get(block) {
                return Ok(Some(Arc::clone(diff)));
            }
            self.inner.mn_list_diff(block)
        }

        fn has_dual_chainstate_marker(&self) -> Result<bool, StoreError> {
            self.inner.has_dual_chainstate_marker()
        }
    }

    fn build_chain(
        dip3: i32,
        tip: i32,
        write_dip3_snap: bool,
    ) -> (MemChain, MemEvoStore, Vec<BlockHash>) {
        let mut chain = MemChain::new();
        let tip_id = chain.extend(chain.genesis(), tip as u32);
        let hashes: Vec<BlockHash> = (0..=tip)
            .map(|h| chain.header(chain.ancestor(tip_id, h as u32).unwrap()).hash)
            .collect();
        let mut store = MemEvoStore::new();
        let mut prev = MnList::default_pre_dip3();
        for h in dip3..=tip {
            let block = hashes[h as usize];
            let mut next = prev.clone().with_block_hash(block).with_height(h);
            if h == dip3 + 1 {
                next.try_add(dmn(1, MnType::Regular), true).unwrap();
            } else if h == 576 + 1 {
                next.try_add(dmn(2, MnType::Regular), true).unwrap();
            }
            let record = Arc::new(MnListDiffRecord::build(&prev, &next));
            let is_snap =
                h % DISK_SNAPSHOT_PERIOD == 0 || (write_dip3_snap && h == dip3) || h == dip3 + 1;
            let delta = EvoDelta {
                block,
                height: h as u32,
                dml: Some(DmlDelta {
                    block,
                    height: h,
                    record,
                    snapshot: is_snap.then(|| Arc::new(next.clone())),
                }),
                mined_commitments: Vec::new(),
                credit_data: None,
                credit_pool: None,
                mnhf_signals: None,
                erased_mined: Vec::new(),
                evo_tip: Some(block),
            };
            store.apply(&delta).unwrap();
            prev = next;
        }
        (chain, store, hashes)
    }

    #[test]
    fn snapshot_heights_match_core_for_regtest_testnet_mainnet() {
        assert_eq!(snapshot_heights(432, 432, 1800), vec![432, 576, 1152, 1728]);
        assert_eq!(snapshot_heights(432, 500, 1800), vec![432, 576, 1152, 1728]);
        assert_eq!(snapshot_heights(432, 576, 1800), vec![576, 1152, 1728]);
        assert_eq!(snapshot_heights(432, 600, 1800), vec![576, 1152, 1728]);
        assert_eq!(snapshot_heights(432, 432, 1152), vec![432, 576, 1152]);
        assert_eq!(snapshot_heights(432, 576, 576), vec![576]);
        assert_eq!(snapshot_heights(7000, 7000, 8700), vec![7000, 7488, 8064, 8640]);
        assert_eq!(snapshot_heights(7000, 7100, 8100), vec![7000, 7488, 8064]);
        assert_eq!(
            snapshot_heights(1_028_160, 1_028_160, 1_029_400),
            vec![1_028_160, 1_028_736, 1_029_312]
        );
        assert_eq!(
            snapshot_heights(1_028_160, 1_028_200, 1_029_400),
            vec![1_028_160, 1_028_736, 1_029_312]
        );
    }

    #[test]
    fn verify_clean_range_start_inside_period_and_clamping() {
        let (chain, store, hashes) = build_chain(432, 1200, true);
        let view = store.view(&chain);
        let lookup = |h: i32| usize::try_from(h).ok().and_then(|i| hashes.get(i).copied());

        let r = verify_diffs(&view, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.start_height, 432);
        assert_eq!(r.stop_height, 1200);
        assert_eq!(r.diffs_recalculated, 0);
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());
        assert!(r.repair_errors.is_empty());

        let r = verify_diffs(&view, 432, 500, 1200, lookup, false).unwrap();
        assert_eq!(r.start_height, 500);
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());

        let r = verify_diffs(&view, 432, 100, 1200, lookup, false).unwrap();
        assert_eq!(r.start_height, 432);
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());

        let r = verify_diffs(&view, 432, 100, 400, lookup, false).unwrap();
        assert_eq!(r.start_height, 100);
        assert_eq!(r.stop_height, 400);
        assert_eq!(r.snapshots_verified, 0);
        assert_eq!(
            r.verification_errors,
            vec!["Stop height 400 is below DIP0003 activation height 432"]
        );

        let r = verify_diffs(&view, 432, 432, 500, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 0);
        assert_eq!(r.verification_errors, vec!["Need at least 2 snapshots, found 1"]);

        let r = verify_diffs(&view, 432, 432, 1200, |_| None, false).unwrap();
        assert_eq!(r.verification_errors, vec!["Could not find starting snapshot"]);

        let gap = |h: i32| (h != 450).then(|| lookup(h)).flatten();
        let r = verify_diffs(&view, 432, 432, 1200, gap, false).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert_eq!(r.verification_errors, vec!["Failed to get ancestor at height 450"]);
    }

    #[test]
    fn a_missing_first_snapshot_above_dip3_is_critical() {
        let (chain, store, hashes) = build_chain(432, 1200, false);
        let lookup = |h: i32| usize::try_from(h).ok().and_then(|i| hashes.get(i).copied());
        for undecodable in [false, true] {
            let mut fault = FaultStore::new(store.view(&chain));
            if undecodable {
                fault.decode_snaps.insert(hashes[576]);
            } else {
                fault.omit_snaps.insert(hashes[576]);
            }
            let r = verify_diffs(&fault, 432, 576, 1200, lookup, false).unwrap();
            assert_eq!((r.start_height, r.snapshots_verified), (576, 0));
            assert_eq!(
                r.verification_errors,
                vec![
                    "CRITICAL: Snapshot missing at height 576. \
                     This cannot be repaired by this tool - full reindex required."
                ]
            );
        }
    }

    #[test]
    fn missing_and_undecodable_snapshots_follow_core_rules() {
        let (chain, store, hashes) = build_chain(432, 1200, false);
        let view = store.view(&chain);
        let lookup = |h: i32| usize::try_from(h).ok().and_then(|i| hashes.get(i).copied());

        let r = verify_diffs(&view, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());

        let mut fault = FaultStore::new(store.view(&chain));
        fault.decode_snaps.insert(hashes[432]);
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());

        let mut fault = FaultStore::new(store.view(&chain));
        fault.omit_snaps.insert(hashes[576]);
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 0);
        assert_eq!(
            r.verification_errors,
            vec![
                "CRITICAL: Snapshot missing at height 576. \
                 This cannot be repaired by this tool - full reindex required."
            ]
        );

        let mut fault = FaultStore::new(store.view(&chain));
        fault.decode_snaps.insert(hashes[1152]);
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, true).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert!(r.verification_errors.is_empty());
        assert_eq!(
            r.repair_errors,
            vec![
                "CRITICAL: Snapshot missing at height 1152. \
                 This cannot be repaired by this tool - full reindex required."
            ]
        );
    }

    #[test]
    fn missing_undecodable_altered_and_failing_diffs_and_io_fault() {
        let (chain, store, hashes) = build_chain(432, 1200, true);
        let lookup = |h: i32| usize::try_from(h).ok().and_then(|i| hashes.get(i).copied());

        let mut fault = FaultStore::new(store.view(&chain));
        fault.omit_diffs.insert(hashes[450]);
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert_eq!(r.verification_errors, vec!["Failed to read diff at height 450"]);

        let mut fault = FaultStore::new(store.view(&chain));
        fault.decode_diffs.insert(hashes[451]);
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert_eq!(r.verification_errors, vec!["Failed to read diff at height 451"]);

        let mut fault = FaultStore::new(store.view(&chain));
        fault.override_diffs.insert(
            hashes[433],
            Arc::new(MnListDiffRecord {
                height: 433,
                total_registered_after: 0,
                diff: MnListDiff::default(),
                collision_buckets_after: Vec::new(),
            }),
        );
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert_eq!(
            r.verification_errors,
            vec![
                "Verification failed between snapshots at heights 432 and 576: \
                 Applied diffs do not match target snapshot"
            ]
        );

        let mut fault = FaultStore::new(store.view(&chain));
        fault.override_diffs.insert(
            hashes[440],
            Arc::new(MnListDiffRecord {
                height: 440,
                total_registered_after: 1,
                diff: MnListDiff {
                    removed: vec![7],
                    ..MnListDiff::default()
                },
                collision_buckets_after: Vec::new(),
            }),
        );
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 1);
        assert_eq!(
            r.verification_errors,
            vec!["Exception during verification: ApplyDiff: can't find a removed masternode, id=7"]
        );

        let mut fault = FaultStore::new(store.view(&chain));
        let mut wrong_h =
            (*store.view(&chain).mn_list_diff(&hashes[576]).unwrap().unwrap()).clone();
        wrong_h.height = 9999;
        fault.override_diffs.insert(hashes[576], Arc::new(wrong_h));
        let r = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap();
        assert_eq!(r.snapshots_verified, 2);
        assert!(r.verification_errors.is_empty());

        let mut fault = FaultStore::new(store.view(&chain));
        fault.io_fail = Some(hashes[450]);
        let err = verify_diffs(&fault, 432, 432, 1200, lookup, false).unwrap_err();
        assert!(matches!(err, StoreError::Read { .. }), "{err:?}");
    }
}
