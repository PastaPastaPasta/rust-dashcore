//! The node's own signing history in `masternode status`.

use std::collections::BTreeMap;
use std::sync::Arc;

use dash_dml::Dmn;
use dash_llmq::dkg::history::{
    SIGNING_HISTORY_WINDOW, SigningHistory, signing_history_expiring_until,
};
use dashd_quorums::dkg::SigningHistorySource;
use dashd_quorums::dkg::seams::BaseFacts;
use dashd_rpc::masternode::MnSigningHistory;

use crate::rpc::ChainSlot;

/// The DKG sessions of the types with an interval of 24 blocks gather at the same blocks, so
/// that they share the result.
const GATHER_INTERVAL: i32 = 24;

impl ChainSlot {
    /// Step 7c on a masternode: the signing history `masternode status` reads.
    pub fn set_signing_history(&self, source: Arc<dyn SigningHistorySource>) {
        let _ = self.signing_history.set(source);
    }

    pub(super) fn own_signing_history(&self, dmn: &Dmn) -> Option<MnSigningHistory> {
        let source = self.signing_history.get()?;
        let view = self.tip_view()?;
        let tip = BaseFacts {
            height: i32::try_from(view.snap.tip.tip_height).ok()?,
            hash: view.snap.tip.tip_hash,
        };
        gather(source.as_ref(), &tip, dmn)
    }
}

// Core: dashpay/dash#8207 src/rpc/masternode.cpp masternode_status
fn gather(
    source: &dyn SigningHistorySource,
    tip: &BaseFacts,
    dmn: &Dmn,
) -> Option<MnSigningHistory> {
    let height = tip.height - tip.height % GATHER_INTERVAL;
    let who = dmn.pro_tx_hash;
    let since = dmn.cold.registered_height.max(dmn.hot.pose_revived_height);
    let history = SigningHistory {
        records: source.records(tip, height)?,
        since: BTreeMap::from([(who, since)]),
    };
    let summary = history.summary(&who, signing_history_expiring_until(height));
    Some(MnSigningHistory {
        gathering_height: height,
        window: SIGNING_HISTORY_WINDOW,
        counted_since: summary.cutoff_height,
        valid_commitments: summary.valid,
        signed_commitments: summary.signed,
        recent_unsigned: summary.recent_unsigned,
        one_miss_away: summary.one_miss_from_voted_bad,
        expiring_soon: summary.voted_bad_after_expiry,
        at_risk: summary.at_risk(),
        voted_bad: summary.voted_bad,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use dash_dml::ProTxHash;
    use dash_llmq::dkg::history::{SigningRecord, SigningRecords};
    use dash_params::LlmqParams;
    use dash_primitives::BlockHash;

    use super::*;
    use crate::rpc::evo::protx::tests::dmn;

    /// Answers with its records and keeps what it was asked.
    struct Fixed {
        records: Option<Arc<SigningRecords>>,
        asked: Mutex<Vec<(i32, i32)>>,
    }

    impl SigningHistorySource for Fixed {
        fn signing_history(
            &self,
            _: &LlmqParams,
            _: &BaseFacts,
            _: &[ProTxHash],
        ) -> Option<SigningHistory> {
            panic!("a session's history was read")
        }

        fn records(&self, tip: &BaseFacts, height: i32) -> Option<Arc<SigningRecords>> {
            self.asked.lock().unwrap().push((tip.height, height));
            self.records.clone()
        }
    }

    fn masternode(registered: i32, revived: i32) -> Dmn {
        let mut dmn = (*dmn(1, 0)).clone();
        let mut cold = (*dmn.cold).clone();
        cold.registered_height = registered;
        dmn.cold = Arc::new(cold);
        dmn.hot.pose_revived_height = revived;
        dmn
    }

    fn at(height: i32) -> BaseFacts {
        BaseFacts {
            height,
            hash: BlockHash::from([7; 32]),
        }
    }

    fn source(heights: &[(i32, bool)]) -> Fixed {
        let records = heights.iter().map(|&(quorum_height, signed)| SigningRecord {
            quorum_height,
            signed,
        });
        let who = masternode(0, 0).pro_tx_hash;
        Fixed {
            records: Some(Arc::new(BTreeMap::from([(who, records.collect())]))),
            asked: Mutex::default(),
        }
    }

    // Core: dashpay/dash#8207 test/functional/feature_llmq_simplepose_capabilities.py
    #[test]
    fn the_history_is_gathered_at_the_last_multiple_of_24_and_counts_since_the_revival() {
        let heights = [(9_000, true), (9_500, false), (9_600, true), (9_900, false)];
        for (tip, gathered) in [(10_079, 10_056), (10_080, 10_080), (10_081, 10_080)] {
            let source = source(&heights);
            let history = gather(&source, &at(tip), &masternode(9_400, -1)).unwrap();
            assert_eq!(*source.asked.lock().unwrap(), [(tip, gathered)]);
            assert_eq!((history.gathering_height, history.window), (gathered, 4_032));
            assert_eq!((history.counted_since, history.valid_commitments), (9_400, 3));
            assert_eq!((history.signed_commitments, history.recent_unsigned), (1, 1));
        }
        let revived = gather(&source(&heights), &at(10_080), &masternode(9_400, 9_900)).unwrap();
        assert_eq!((revived.counted_since, revived.valid_commitments), (9_900, 0));
    }

    /// Without the signed records the rest is too little. They count as expiring up to a height
    /// that follows from the gathering block; from the tip it would be 23 blocks later.
    #[test]
    fn what_expires_is_measured_from_the_gathering_block() {
        let tip = 10_103;
        let until = signing_history_expiring_until(10_080);
        for (signed_at, expiring) in [(until, true), (until + 1, false)] {
            let mut heights = vec![(signed_at, true); 3];
            heights.extend([(until + 24, false); 6]);
            let history = gather(&source(&heights), &at(tip), &masternode(0, -1)).unwrap();
            assert!(!history.voted_bad);
            assert_eq!(history.expiring_soon, expiring, "signed at {signed_at}");
        }
    }

    #[test]
    fn records_that_cant_be_read_leave_the_history_out() {
        let source = Fixed {
            records: None,
            asked: Mutex::default(),
        };
        assert!(gather(&source, &at(10_080), &masternode(0, -1)).is_none());
    }
}
