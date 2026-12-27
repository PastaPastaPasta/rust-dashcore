//! A member's signing history (Core v24.1, DKG-01): how many of the recent commitments it was a
//! valid member of it also signed, whom `VerifyConnectionAndMinProtoVersions` votes against for
//! too few, and what a masternode's operator is told about its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use dash_evo::types::ProTxHash;

/// `SIGNING_HISTORY_WINDOW`: the blocks the history covers, about a week of mainnet.
// Core: v24.1.0-rc.3 src/active/dkgsession.cpp:29
pub const SIGNING_HISTORY_WINDOW: i32 = 4032;

/// `SIGNING_HISTORY_EXPIRY_LOOKAHEAD`: how far ahead [`SigningHistory::summary`] looks for records
/// that leave the window, about a day of mainnet.
// Core: dashpay/dash#8207 src/active/dkgsession.h
const SIGNING_HISTORY_EXPIRY_LOOKAHEAD: i32 = 576;

/// `SIGNING_HISTORY_RECENT_UNSIGNED_WARNING`.
// Core: dashpay/dash#8207 src/active/dkgsession.cpp
const SIGNING_HISTORY_RECENT_UNSIGNED_WARNING: usize = 2;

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
    fn add(&mut self, record: &SigningRecord) {
        self.valid += 1;
        self.signed += usize::from(record.signed);
    }

    /// With one more commitment that isn't signed.
    const fn with_a_miss(self) -> Self {
        Self {
            valid: self.valid + 1,
            signed: self.signed,
        }
    }

    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:52-55 HasInsufficientSigningHistory
    const fn insufficient(self) -> bool {
        self.valid >= SIGNING_HISTORY_MIN_COMMITMENTS && 4 * self.signed <= self.valid
    }
}

/// `SigningHistorySummary`: where a masternode stands with its own history.
// Core: dashpay/dash#8207 src/active/dkgsession.h
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigningHistorySummary {
    /// Only quorums based after this height count; -1 for a masternode not in the list.
    pub cutoff_height: i32,
    /// The commitments it was a valid member of.
    pub valid: usize,
    /// Those of them it signed.
    pub signed: usize,
    /// The unsigned commitments of quorums based after the most recent signed one.
    pub recent_unsigned: usize,
    /// Whether the history gets it voted bad.
    pub voted_bad: bool,
    /// Whether one more unsigned commitment would, now or while the expiring records leave.
    pub one_miss_from_voted_bad: bool,
    /// Whether it would at some point while the expiring records leave, without another one.
    pub voted_bad_after_expiry: bool,
}

impl SigningHistorySummary {
    /// Heading towards being voted bad, but not there yet.
    // Core: dashpay/dash#8207 src/active/dkgsession.cpp IsSigningHistoryAtRisk
    pub const fn at_risk(&self) -> bool {
        !self.voted_bad
            && (self.voted_bad_after_expiry
                || self.one_miss_from_voted_bad
                || self.recent_unsigned >= SIGNING_HISTORY_RECENT_UNSIGNED_WARNING
                || (self.valid >= SIGNING_HISTORY_MIN_COMMITMENTS && 2 * self.signed < self.valid))
    }
}

/// The height until which the records gathered at `gathering_height` count as expiring.
// Core: dashpay/dash#8207 src/active/dkgsession.cpp SigningHistoryExpiringUntil
pub const fn signing_history_expiring_until(gathering_height: i32) -> i32 {
    gathering_height - SIGNING_HISTORY_WINDOW + SIGNING_HISTORY_EXPIRY_LOOKAHEAD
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
        for record in self.counted(pro_tx) {
            counts.add(record);
        }
        counts
    }

    /// The records of quorums based after the masternode's registration or last revival.
    // Core: dashpay/dash#8207 src/active/dkgsession.cpp CountedSigningRecords
    fn counted(&self, pro_tx: &ProTxHash) -> impl Iterator<Item = &SigningRecord> + Clone {
        let since = self.since.get(pro_tx).copied();
        let records = self.records.get(pro_tx).into_iter().flatten();
        records.filter(move |r| since.is_some_and(|since| r.quorum_height > since))
    }

    /// Where `pro_tx` stands, if the records of quorums based until `expiring_until` leave the
    /// window one height after the other. Quorums of different types share base heights, so the
    /// records of one height have no order: they leave together, and none is after another.
    // Core: dashpay/dash#8207 src/active/dkgsession.cpp SummarizeSigningHistory
    pub fn summary(&self, pro_tx: &ProTxHash, expiring_until: i32) -> SigningHistorySummary {
        let counted = self.counted(pro_tx);
        let mut left = self.counts(pro_tx);
        let last_signed = counted.clone().filter(|r| r.signed).map(|r| r.quorum_height).max();
        let recent =
            |r: &&SigningRecord| !r.signed && last_signed.is_none_or(|h| r.quorum_height > h);
        let voted_bad = left.insufficient();
        let mut summary = SigningHistorySummary {
            cutoff_height: self.since.get(pro_tx).copied().unwrap_or(-1),
            valid: left.valid,
            signed: left.signed,
            recent_unsigned: counted.clone().filter(recent).count(),
            voted_bad,
            one_miss_from_voted_bad: left.with_a_miss().insufficient(),
            voted_bad_after_expiry: false,
        };
        let mut expiring = BTreeMap::<i32, SigningCounts>::new();
        for record in counted.filter(|r| r.quorum_height <= expiring_until) {
            expiring.entry(record.quorum_height).or_default().add(record);
        }
        for leaving in expiring.values() {
            left.valid -= leaving.valid;
            left.signed -= leaving.signed;
            summary.voted_bad_after_expiry |= left.insufficient();
            summary.one_miss_from_voted_bad |= left.with_a_miss().insufficient();
        }
        summary.one_miss_from_voted_bad &= !voted_bad;
        summary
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
