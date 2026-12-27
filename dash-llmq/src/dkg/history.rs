//! A member's signing history (Core v24.1, DKG-01): how many of the recent commitments it was a
//! valid member of it also signed, and whom `VerifyConnectionAndMinProtoVersions` votes against
//! for too few.

use std::collections::BTreeMap;
use std::sync::Arc;

use dash_evo::types::ProTxHash;

/// `SIGNING_HISTORY_WINDOW`: the blocks the history covers, about a week of mainnet.
// Core: v24.1.0-rc.3 src/active/dkgsession.cpp:29
pub const SIGNING_HISTORY_WINDOW: i32 = 4032;

/// `SIGNING_HISTORY_MIN_COMMITMENTS`: a member with fewer commitments is not judged.
// Core: v24.1.0-rc.3 src/active/dkgsession.cpp:30
const SIGNING_HISTORY_MIN_COMMITMENTS: usize = 6;

/// `SigningRecord`: one commitment its masternode was a valid member of.
// Core: v24.1.0-rc.3 src/llmq/blockprocessor.h:51-54
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigningRecord {
    /// The height of the quorum's base block.
    pub quorum_height: i32,
    /// Whether the masternode signed the commitment.
    pub signed: bool,
}

/// `SigningRecords`: the records of each masternode that has any.
pub type SigningRecords = BTreeMap<ProTxHash, Vec<SigningRecord>>;

/// The records with, for each member the masternode list at the quorum base holds, the height
/// its history starts after: the greater of its `nRegisteredHeight` and `nPoSeRevivedHeight`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningHistory {
    /// `GetSigningRecords`' result.
    pub records: Arc<SigningRecords>,
    /// The members in the list at the quorum base. Members of a rotated quorum keep the state
    /// they had when their quarter was built, so this is not the session's member state.
    pub since: BTreeMap<ProTxHash, i32>,
}

/// The commitments a member was valid in, and those of them it signed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SigningCounts {
    pub(crate) valid: usize,
    pub(crate) signed: usize,
}

impl SigningCounts {
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:52-55 HasInsufficientSigningHistory
    const fn insufficient(self) -> bool {
        self.valid >= SIGNING_HISTORY_MIN_COMMITMENTS && 4 * self.signed <= self.valid
    }
}

/// `SelectSigningHistoryVotes`' result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HistoryVotes {
    /// The members to vote against.
    Cast(BTreeMap<ProTxHash, SigningCounts>),
    /// This many votes would leave too few members, so none is cast.
    Dropped(usize),
}

impl SigningHistory {
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:33-50 CountSignedCommitments
    fn counts(&self, pro_tx: &ProTxHash) -> SigningCounts {
        let mut counts = SigningCounts::default();
        let (Some(records), Some(since)) = (self.records.get(pro_tx), self.since.get(pro_tx))
        else {
            return counts;
        };
        for record in records.iter().filter(|r| r.quorum_height > *since) {
            counts.valid += 1;
            counts.signed += usize::from(record.signed);
        }
        counts
    }

    /// The `candidates` (the members not yet voted bad) to vote against, unless the votes would
    /// leave fewer than `min_size` of them.
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:57-75 SelectSigningHistoryVotes
    pub(crate) fn votes(&self, candidates: &[ProTxHash], min_size: usize) -> HistoryVotes {
        let votes: BTreeMap<_, _> = candidates
            .iter()
            .map(|who| (*who, self.counts(who)))
            .filter(|(_, counts)| counts.insufficient())
            .collect();
        if !votes.is_empty() && candidates.len() - votes.len() < min_size {
            return HistoryVotes::Dropped(votes.len());
        }
        HistoryVotes::Cast(votes)
    }
}

#[cfg(test)]
mod tests;
