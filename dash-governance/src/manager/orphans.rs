use std::cmp::Ordering;

use dash_primitives::GovVote;

use crate::manager::MAX_ORPHAN_VOTES;
use crate::manager::cache::CacheMultiMap;
use crate::tally::{OutpointKey, outpoint_key};
use crate::vote::{self, SigKey, SigMemo};

/// `governance::OrphanVote`. Its order leaves out the time, so that a parent keeps one vote per
/// masternode, signal, outcome and signing key.
// Core: governance/governance.h:48-64, governance/governance.cpp:129-135 v24.1.0-rc.3
#[derive(Clone, Debug)]
pub(super) struct OrphanItem {
    pub(super) vote: GovVote,
    pub(super) expiry: i64,
    /// The verdict from when the vote came in; none for a vote from the file.
    pub(super) memo: SigMemo,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Slot(OutpointKey, i32, i32, bool);

/// Which key a kept vote verifies with: only the voting key makes a compact signature.
// Core: governance/governance.cpp:53-58 v24.1.0-rc.3 UsesVotingKey
fn uses_voting_key(v: &GovVote) -> bool {
    vote::signal(v) == vote::SIGNAL_FUNDING && v.sig().len() == vote::COMPACT_SIG_SIZE
}

impl OrphanItem {
    pub(super) fn new(vote: GovVote, expiry: i64) -> Self {
        Self {
            vote,
            expiry,
            memo: SigMemo::default(),
        }
    }

    /// A vote whose signature `key` has verified.
    pub(super) fn verified(vote: &GovVote, expiry: i64, key: SigKey) -> Self {
        let mut item = Self::new(vote.clone(), expiry);
        item.memo.store(key, vote, true);
        item
    }

    fn slot(&self) -> Slot {
        Slot(
            outpoint_key(&self.vote.masternode_outpoint()),
            vote::signal(&self.vote),
            vote::outcome(&self.vote),
            uses_voting_key(&self.vote),
        )
    }
}

impl PartialEq for OrphanItem {
    fn eq(&self, other: &Self) -> bool {
        self.slot() == other.slot()
    }
}
impl Eq for OrphanItem {}
impl PartialOrd for OrphanItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrphanItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.slot().cmp(&other.slot())
    }
}

/// `cmmapOrphanVotes`: bounded multi-item store keyed by parent hash.
// Core: governance/governance.h:180-199, governance/governance.cpp:141 v24.1.0-rc.3
#[derive(Clone, Debug)]
pub(super) struct OrphanStore(CacheMultiMap<[u8; 32], OrphanItem>);

impl Default for OrphanStore {
    fn default() -> Self {
        Self(CacheMultiMap::new(MAX_ORPHAN_VOTES as usize))
    }
}

impl OrphanStore {
    /// Keeps `item` in its slot, unless a vote that is not older, not past its expiry at `now`
    /// and still `valid` with its key (the voting key when true) is there.
    // Core: governance/governance.cpp:60-72 v24.1.0-rc.3 InsertOrphanVote
    pub(super) fn insert(
        &mut self,
        parent: [u8; 32],
        item: OrphanItem,
        now: i64,
        valid: impl FnOnce(&OrphanItem, bool) -> bool,
    ) {
        if let Some(kept) = self.0.find(&parent, &item)
            && kept.expiry >= now
            && kept.vote.time() >= item.vote.time()
            && valid(kept, uses_voting_key(&kept.vote))
        {
            return;
        }
        self.replace(parent, item);
    }
    fn replace(&mut self, parent: [u8; 32], item: OrphanItem) {
        self.0.erase_value(&parent, &item);
        self.0.insert(parent, item);
    }
    pub(super) fn get_all(&self, parent: &[u8; 32]) -> Vec<&OrphanItem> {
        self.0.get_all(parent)
    }
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
    #[cfg(test)]
    pub(super) fn parents(&self) -> impl Iterator<Item = &[u8; 32]> {
        self.0.keys()
    }
    pub(super) fn erase_parent(&mut self, parent: &[u8; 32]) {
        self.0.erase(parent);
    }
    pub(super) fn erase_item(&mut self, parent: &[u8; 32], item: &OrphanItem) {
        self.0.erase_value(parent, item);
    }
    // Core: governance/governance.cpp:575-584 v24.1.0-rc.3
    pub(super) fn cleanup(&mut self, now: i64) -> Vec<[u8; 32]> {
        let expired: Vec<_> = self
            .0
            .items()
            .filter(|(_, item)| item.expiry < now)
            .map(|(p, item)| (*p, item.clone()))
            .collect();
        for (p, item) in &expired {
            self.0.erase_value(p, item);
        }
        expired.into_iter().map(|(p, _)| p).collect()
    }
    // Core: cachemultimap.h:199-203 v24.0.7
    pub(super) fn export(&self) -> Vec<([u8; 32], (GovVote, i64))> {
        self.0.items().map(|(p, i)| (*p, (i.vote.clone(), i.expiry))).collect()
    }
    /// The file's newest up to the capacity; of a slot's votes in an earlier version's file, the
    /// one it took last stays.
    // Core: governance/governance.h:239-240 v24.1.0-rc.3
    pub(super) fn import(&mut self, mut items: Vec<([u8; 32], (GovVote, i64))>) {
        items.truncate(self.0.max_size());
        self.0 = CacheMultiMap::new(self.0.max_size());
        for (parent, (vote, expiry)) in items.into_iter().rev() {
            self.replace(parent, OrphanItem::new(vote, expiry));
        }
    }
    #[cfg(test)]
    pub(super) fn set_max_size(&mut self, max_size: usize) {
        self.0.set_max_size(max_size);
    }
    #[cfg(test)]
    pub(super) fn max_size(&self) -> usize {
        self.0.max_size()
    }
}
