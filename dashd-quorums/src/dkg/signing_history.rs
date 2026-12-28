//! `CQuorumBlockProcessor::GetSigningRecords` (Core v24.1): for every masternode, which of the
//! commitments mined in the last week it was a valid member of, and which of those it signed.
//!
//! The DKG sessions of a cycle ask at the same block, so the first gathers under the lock and the
//! others find its result. The first gathering of a node reads some 900 commitments on mainnet
//! and the members of each quorum; later ones read the members of the new quorums only.
//! `masternode status` asks too and shares both the lock and the results, so a session waits for at
//! most one gathering of its own size.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use dash_consensus::primitives::{P2pCommitment, commitment_hash};
use dash_evo::types::ProTxHash;
use dash_llmq::dkg::history::{
    SIGNING_HISTORY_WINDOW, SigningHistory, SigningRecord, SigningRecords,
};
use dash_params::{LlmqParams, LlmqType};
use dash_primitives::BlockHash;

use super::types::BaseFacts;

/// The results kept: `m_signing_records_cache`'s size.
// Core: v24.1.0-rc.3 src/llmq/blockprocessor.h:140
const RECORDS_KEPT: usize = 4;

/// The commitments read in one call of [`HistoryReads::commitments`], a turn of V: few, so that a
/// block or another caller does not wait for the whole gathering.
const COMMITMENTS_PER_READ: usize = 8;

/// The signing history `VerifyConnectionAndMinProtoVersions` votes on.
pub trait SigningHistorySource: Send + Sync {
    /// The records at the last block at or below `base` that starts a DKG interval of `params`,
    /// and the start of each of `members`' histories in the list at `base`. `None` when Core's
    /// `GetSigningRecords` returns none.
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:337-339, :379
    fn signing_history(
        &self,
        params: &LlmqParams,
        base: &BaseFacts,
        members: &[ProTxHash],
    ) -> Option<SigningHistory>;

    /// The records at the block at `height` below `tip`, for `masternode status`.
    // Core: dashpay/dash#8207 src/rpc/masternode.cpp masternode_status
    fn records(&self, tip: &BaseFacts, height: i32) -> Option<Arc<SigningRecords>>;
}

/// A quorum with a mined commitment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryQuorum {
    /// Its type.
    pub llmq_type: LlmqType,
    /// Its base block.
    pub base: BaseFacts,
}

/// The chain reads of a gathering. Each answers `None` when the block it is asked about has left
/// the active chain, a store read failed or the node is stopping: the history is then
/// unavailable, and the session votes without it.
pub trait HistoryReads: Send + Sync {
    /// The block at `height` in `base`'s ancestry, if it is on the active chain.
    fn gather_block(&self, base: &BaseFacts, height: i32) -> Option<BaseFacts>;
    /// The quorums of every type with more than one member that were mined until `at`, the
    /// newest that cover `window` blocks, oldest first within a type.
    fn quorums(&self, at: &BaseFacts, window: i32) -> Option<Vec<HistoryQuorum>>;
    /// The commitment each of `quorums` has in `at`'s ancestry, in their order.
    fn commitments(
        &self,
        at: &BaseFacts,
        quorums: &[HistoryQuorum],
    ) -> Option<Vec<Arc<P2pCommitment>>>;
    /// `GetAllQuorumMembers`.
    fn members(&self, quorum: &HistoryQuorum) -> Option<Vec<ProTxHash>>;
    /// For each of `members` in the masternode list at `base`, the greater of its
    /// `nRegisteredHeight` and `nPoSeRevivedHeight`.
    fn since(&self, base: &BaseFacts, members: &[ProTxHash]) -> Option<BTreeMap<ProTxHash, i32>>;
}

/// `ValidMemberSigners`: a commitment's valid members, each with whether it signed.
type ValidMemberSigners = Arc<[(ProTxHash, bool)]>;

#[derive(Default)]
struct Caches {
    /// `m_signing_records_cache`, the most recently used last.
    records: VecDeque<((BlockHash, i32), Arc<SigningRecords>)>,
    /// `m_valid_member_signers_cache`: by commitment hash, with the quorum base's height.
    signers: BTreeMap<[u8; 32], (i32, ValidMemberSigners)>,
}

impl Caches {
    fn cached(&mut self, key: &(BlockHash, i32)) -> Option<Arc<SigningRecords>> {
        let at = self.records.iter().position(|(k, _)| k == key)?;
        let hit = self.records.remove(at)?;
        let records = Arc::clone(&hit.1);
        self.records.push_back(hit);
        Some(records)
    }
}

/// `GetSigningRecords` with its caches, over the node's chain.
pub struct SigningHistories<R> {
    reads: R,
    caches: Mutex<Caches>,
}

impl<R: HistoryReads> SigningHistories<R> {
    /// Nothing gathered yet.
    pub fn new(reads: R) -> Self {
        Self {
            reads,
            caches: Mutex::new(Caches::default()),
        }
    }

    // Core: v24.1.0-rc.3 src/llmq/blockprocessor.cpp:1049-1069 GetValidMemberSigners
    fn valid_member_signers(
        &self,
        signers: &mut BTreeMap<[u8; 32], (i32, ValidMemberSigners)>,
        quorum: &HistoryQuorum,
        qc: &P2pCommitment,
    ) -> Option<ValidMemberSigners> {
        let hash = commitment_hash(qc);
        if let Some((_, known)) = signers.get(&hash) {
            return Some(Arc::clone(known));
        }
        let members = self.reads.members(quorum)?;
        let (valid, signed) = (qc.valid_members(), qc.signers());
        let mut list = Vec::new();
        for (i, who) in (0u64..).zip(members) {
            // A bitset with fewer bits than the quorum has members: Core's `members.size()` checks.
            if valid.get(i)? {
                list.push((who, signed.get(i)?));
            } else {
                signed.get(i)?;
            }
        }
        let list = ValidMemberSigners::from(list);
        signers.insert(hash, (quorum.base.height, Arc::clone(&list)));
        Some(list)
    }

    /// The lock stays taken throughout, so that sessions starting at one block gather once. Core's
    /// last check, that every commitment read is still in `at`'s ancestry, is in
    /// [`HistoryReads::commitments`], which reads no other. The members of a quorum follow from its
    /// base block, so a gathering is the same whatever chain is active while it runs.
    ///
    /// The block at `height` below `base` is tested against the active chain under the lock, before
    /// the cache too: another session may have gathered while this one waited for the lock.
    // Core: v24.1.0-rc.3 src/llmq/blockprocessor.cpp:1071-1144 GetSigningRecords
    fn signing_records(
        &self,
        base: &BaseFacts,
        height: i32,
        window: i32,
    ) -> Option<Arc<SigningRecords>> {
        let mut caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
        let at = &self.reads.gather_block(base, height)?;
        let key = (at.hash, window);
        if let Some(records) = caches.cached(&key) {
            return Some(records);
        }
        let min_height = at.height - window;
        let mut quorums = self.reads.quorums(at, window)?;
        quorums.retain(|q| q.base.height > min_height);
        let mut records = SigningRecords::new();
        for quorums in quorums.chunks(COMMITMENTS_PER_READ) {
            let commitments = self.reads.commitments(at, quorums)?;
            for (quorum, qc) in quorums.iter().zip(&commitments) {
                let signers = self.valid_member_signers(&mut caches.signers, quorum, qc)?;
                for (who, signed) in signers.iter() {
                    records.entry(*who).or_default().push(SigningRecord {
                        quorum_height: quorum.base.height,
                        signed: *signed,
                    });
                }
            }
        }
        // Sessions of types with a longer DKG interval gather at an older block.
        caches.signers.retain(|_, (height, _)| *height > min_height - window);
        let records = Arc::new(records);
        caches.records.push_back((key, Arc::clone(&records)));
        if caches.records.len() > RECORDS_KEPT {
            caches.records.pop_front();
        }
        Some(records)
    }
}

impl<R: HistoryReads> SigningHistorySource for SigningHistories<R> {
    fn signing_history(
        &self,
        params: &LlmqParams,
        base: &BaseFacts,
        members: &[ProTxHash],
    ) -> Option<SigningHistory> {
        let height = base.height - base.height % i32::from(params.dkg_interval);
        Some(SigningHistory {
            records: self.signing_records(base, height, SIGNING_HISTORY_WINDOW)?,
            since: self.reads.since(base, members)?,
        })
    }

    fn records(&self, tip: &BaseFacts, height: i32) -> Option<Arc<SigningRecords>> {
        self.signing_records(tip, height, SIGNING_HISTORY_WINDOW)
    }
}

#[cfg(test)]
mod tests;
