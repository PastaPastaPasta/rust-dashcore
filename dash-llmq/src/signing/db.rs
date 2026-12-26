//! Core's recovered-signature and signing-vote database.

use dash_consensus::primitives::CoreWrite;
use dash_evo::locks::wire::RecoveredSig;
use dash_params::LlmqType;
use dash_types::Numeric;

use super::keys::{self, Mark};

/// How many index entries one pass of a cleanup looks at. A lookup waits while a cleanup runs, so
/// a backlog goes over several passes: each erases what it looked at and the next goes on there.
/// Core also writes a batch early at 16 MiB, which a thousand entries never reach.
// Core: v24.1.0-rc.3 src/llmq/signing.cpp:28-30
const MAX_CLEANUP_ENTRIES: usize = 1000;

/// One operation in an atomic recovered-signature DB update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecSigOp {
    /// Stores the value under the raw key, replacing any previous value.
    Put(Vec<u8>, Vec<u8>),
    /// Removes the raw key; removing an absent key is not an error.
    Delete(Vec<u8>),
}

/// An ordered list of puts and deletes, applied atomically by [`RecSigKv::write`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecSigBatch {
    pub ops: Vec<RecSigOp>,
}

impl RecSigBatch {
    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.ops.push(RecSigOp::Put(key, value));
    }

    pub fn delete(&mut self, key: Vec<u8>) {
        self.ops.push(RecSigOp::Delete(key));
    }
}

/// A fallible cursor over raw, deobfuscated Core key/value bytes.
pub type RecSigScan<'a, E> = Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), E>> + 'a>;

/// Ordered byte storage used by Core's recsig database.
pub trait RecSigKv {
    type Error;

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error>;
    /// Rows are in ascending byte-key order, beginning at `start` (inclusive), and all come
    /// from one consistent snapshot taken when the cursor opens: rows written after that are
    /// not returned. Callers must drop the iterator before writing. Both opening and advancing
    /// the cursor can fail.
    fn scan_from(&self, start: &[u8]) -> Result<RecSigScan<'_, Self::Error>, Self::Error>;
    /// Applies all operations in order, atomically; an error leaves the store unchanged.
    fn write(&mut self, batch: RecSigBatch) -> Result<(), Self::Error>;
}

/// Core's `CRecoveredSigsDb`, without its LRU caches. Time and Platform policy are injected.
pub struct RecSigDb<K> {
    kv: K,
    platform_type: LlmqType,
    /// Where the scan for marks without a time goes on, `rs_h` then `rs_s`; None once it is
    /// through. Only an older version writes such marks, and it can't run while we do, so one
    /// scan per process finds them all.
    // Core: v24.1.0-rc.3 src/llmq/signing.h:130-132 m_legacy_scan_resume
    untimed_scan: [Option<[u8; 32]>; 2],
}

impl<K> RecSigDb<K> {
    /// Uses the chain's configured Platform quorum type for both reads and writes. Pass the
    /// effective value after any devnet `-llmqplatform` override, not the network default.
    // Core: v24.0.0 src/llmq/signing.cpp:24-27 CRecoveredSigsDb
    pub fn new(kv: K, platform_type: LlmqType) -> Self {
        Self {
            kv,
            platform_type,
            untimed_scan: [Some([0; 32]); 2],
        }
    }

    /// Returns the underlying store.
    pub fn into_inner(self) -> K {
        self.kv
    }

    /// Borrows the underlying store.
    pub fn store(&self) -> &K {
        &self.kv
    }

    /// Mutably borrows the underlying store.
    pub fn store_mut(&mut self) -> &mut K {
        &mut self.kv
    }

    /// Core compares the numeric enum values, so a non-canonical `Unknown(n)` still matches.
    fn is_platform(&self, t: LlmqType) -> bool {
        t.to_base() == self.platform_type.to_base()
    }
}

impl<K: RecSigKv> RecSigDb<K> {
    /// Platform compares `(type, id, msg)`; other quorum types compare `(type, id)`.
    // Core: v24.0.0 src/llmq/signing.cpp:664-668 CSigningManager::HasRecoveredSigForSigning
    pub fn has_for_signing(
        &self,
        t: LlmqType,
        id: &[u8; 32],
        msg: &[u8; 32],
    ) -> Result<bool, K::Error> {
        if self.is_platform(t) {
            self.has_recovered_sig(t, id, msg)
        } else {
            self.has_for_id(t, id)
        }
    }

    // Core: v24.0.0 src/llmq/signing.cpp:31-39 HasRecoveredSig
    pub fn has_recovered_sig(
        &self,
        t: LlmqType,
        id: &[u8; 32],
        msg: &[u8; 32],
    ) -> Result<bool, K::Error> {
        if self.is_platform(t)
            && self.kv.get(&keys::recovered_platform_message(t, id, msg))?.is_some()
        {
            return Ok(true);
        }
        Ok(self.kv.get(&keys::recovered_message(t, id, msg))?.is_some())
    }

    // Core: v24.0.0 src/llmq/signing.cpp:41-59 HasRecoveredSigForId
    pub fn has_for_id(&self, t: LlmqType, id: &[u8; 32]) -> Result<bool, K::Error> {
        Ok(self.kv.get(&keys::recovered(t, id))?.is_some())
    }

    // Core: v24.0.0 src/llmq/signing.cpp:61-77 HasRecoveredSigForSession
    pub fn has_for_session(&self, sign_hash: &[u8; 32]) -> Result<bool, K::Error> {
        Ok(self.kv.get(&keys::recovered_session(sign_hash))?.is_some())
    }

    // Core: v24.0.0 src/llmq/signing.cpp:79-95 HasRecoveredSigForHash
    pub fn has_for_hash(&self, hash: &[u8; 32]) -> Result<bool, K::Error> {
        Ok(self.kv.get(&keys::recovered_hash(hash))?.is_some())
    }

    // Core: v24.0.0 src/llmq/signing.cpp:97-112 ReadRecoveredSig
    fn read_recovered_sig(
        &self,
        t: LlmqType,
        id: &[u8; 32],
    ) -> Result<Option<RecoveredSig>, K::Error> {
        Ok(self.kv.get(&keys::recovered(t, id))?.and_then(|value| decode_sig(&value)))
    }

    // Core: v24.0.0 src/llmq/signing.cpp:114-126 GetRecoveredSigByHash
    pub fn get_by_hash(&self, hash: &[u8; 32]) -> Result<Option<RecoveredSig>, K::Error> {
        if let Some(sig) =
            self.kv.get(&keys::recovered_platform(hash))?.and_then(|v| decode_sig(&v))
        {
            return Ok(Some(sig));
        }
        let Some((t, id)) =
            self.kv.get(&keys::recovered_hash(hash))?.and_then(|v| keys::decode_type_id(&v))
        else {
            return Ok(None);
        };
        self.read_recovered_sig(t, &id)
    }

    // Core: v24.0.0 src/llmq/signing.cpp:128-131 GetRecoveredSigById
    pub fn get_by_id(&self, t: LlmqType, id: &[u8; 32]) -> Result<Option<RecoveredSig>, K::Error> {
        self.read_recovered_sig(t, id)
    }

    // Core: v24.0.0 src/llmq/signing.cpp:133-144 GetRecoveredSig
    pub fn get(
        &self,
        t: LlmqType,
        id: &[u8; 32],
        msg: &[u8; 32],
    ) -> Result<Option<RecoveredSig>, K::Error> {
        if self.is_platform(t)
            && let Some(hash) = self
                .kv
                .get(&keys::recovered_platform_message(t, id, msg))?
                .and_then(|value| value.get(..32).and_then(|v| v.try_into().ok()))
        {
            return self.get_by_hash(&hash);
        }
        Ok(self.read_recovered_sig(t, id)?.filter(|sig| sig.msg_hash == *msg))
    }

    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:154-196 WriteRecoveredSig
    pub fn write(&mut self, sig: &RecoveredSig, now_s: i64) -> Result<(), K::Error> {
        let hash = sig.hash();
        let now = now_s as u32;
        let mut batch = RecSigBatch::default();
        if self.is_platform(sig.llmq_type) {
            batch.put(keys::recovered_platform(&hash), encode_sig(sig));
            batch.put(
                keys::recovered_platform_message(sig.llmq_type, &sig.id, &sig.msg_hash),
                hash.to_vec(),
            );
            batch.put(keys::recovered_platform_time(now, &hash), vec![1]);
        } else {
            batch.put(keys::recovered(sig.llmq_type, &sig.id), encode_sig(sig));
            batch.put(
                keys::recovered_message(sig.llmq_type, &sig.id, &sig.msg_hash),
                now.to_le_bytes().to_vec(),
            );
            batch.put(keys::recovered_time(now, sig.llmq_type, &sig.id), vec![1]);
        }
        let owner = type_id(sig.llmq_type, &sig.id);
        put_mark(&mut batch, Mark::Hash, &hash, Some(&owner), now);
        put_mark(&mut batch, Mark::Session, &sig.sign_hash(), None, now);
        self.kv.write(batch)
    }

    /// Removes the by-id records; the marks go by their own age.
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:198-214 RemoveRecoveredSig
    fn remove_recovered_sig(
        batch: &mut RecSigBatch,
        t: LlmqType,
        id: &[u8; 32],
        msg_hash: &[u8; 32],
    ) {
        batch.delete(keys::recovered(t, id));
        batch.delete(keys::recovered_message(t, id, msg_hash));
    }

    /// Removes by-id records, retaining hash/session indexes for late-share filtering.
    /// Fresh Platform records are unaffected, as they have no by-id record.
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:219-229 TruncateRecoveredSig
    pub fn truncate(&mut self, t: LlmqType, id: &[u8; 32]) -> Result<(), K::Error> {
        let Some(sig) = self.read_recovered_sig(t, id)? else {
            return Ok(());
        };
        let mut batch = RecSigBatch::default();
        Self::remove_recovered_sig(&mut batch, t, id, &sig.msg_hash);
        self.kv.write(batch)
    }

    /// The entries of a time index before `end_time`, from its first on, at most a pass's worth.
    fn expired<T>(
        &self,
        start: &[u8],
        end_time: u32,
        decode: impl Fn(&[u8]) -> Option<(u32, T)>,
    ) -> Result<Vec<(u32, T)>, K::Error> {
        let mut entries = Vec::new();
        for row in self.kv.scan_from(start)?.take(MAX_CLEANUP_ENTRIES) {
            let (key, _) = row?;
            match decode(&key) {
                Some((time, entry)) if time < end_time => entries.push((time, entry)),
                _ => break,
            }
        }
        Ok(entries)
    }

    /// Gives a time to the marks an older version left without one: they get one full age from
    /// now, as theirs isn't known.
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:291-321 MigrateLegacyMarkers
    fn time_untimed_marks(&mut self, mark: Mark, now: u32) -> Result<(), K::Error> {
        let Some(from) = self.untimed_scan[mark as usize] else {
            return Ok(());
        };
        let mut batch = RecSigBatch::default();
        let mut next = None;
        for (examined, row) in self.kv.scan_from(&mark.key(&from))?.enumerate() {
            let (key, value) = row?;
            let Some(hash) = mark.decode_key(&key) else {
                break;
            };
            if examined == MAX_CLEANUP_ENTRIES {
                next = Some(hash);
                break;
            }
            if let Some(MarkValue {
                owner,
                time: None,
            }) = MarkValue::decode(mark, &value)
            {
                put_mark(&mut batch, mark, &hash, owner, now);
            }
        }
        self.kv.write(batch)?;
        self.untimed_scan[mark as usize] = next;
        Ok(())
    }

    /// Removes the marks that are too old. An entry of a mark written again since only goes
    /// itself.
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:323-349 CleanupOldMarkers
    fn cleanup_marks(&mut self, end_time: u32) -> Result<(), K::Error> {
        let start = keys::mark_time(0, Mark::Hash, &[0; 32]);
        let entries = self.expired(&start, end_time, |key| {
            keys::decode_mark_time(key).map(|(time, mark, hash)| (time, (mark, hash)))
        })?;
        let mut batch = RecSigBatch::default();
        for (time, (mark, hash)) in entries {
            let key = mark.key(&hash);
            let stored = self.kv.get(&key)?;
            if stored.and_then(|v| MarkValue::decode(mark, &v)?.time) == Some(time) {
                batch.delete(key);
            }
            batch.delete(keys::mark_time(time, mark, &hash));
        }
        self.kv.write(batch)
    }

    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:231-254 CleanupOldPlatformSigs
    fn cleanup_old_platform(&mut self, end_time: u32) -> Result<(), K::Error> {
        let start = keys::recovered_platform_time(0, &[0; 32]);
        let mut batch = RecSigBatch::default();
        for (time, hash) in self.expired(&start, end_time, keys::decode_platform_time)? {
            if let Some(sig) =
                self.kv.get(&keys::recovered_platform(&hash))?.and_then(|v| decode_sig(&v))
            {
                batch.delete(keys::recovered_platform(&hash));
                batch.delete(keys::recovered_platform_message(
                    sig.llmq_type,
                    &sig.id,
                    &sig.msg_hash,
                ));
            }
            // Core erases the decoded key re-serialized, not the stored bytes.
            batch.delete(keys::recovered_platform_time(time, &hash));
        }
        self.kv.write(batch)
    }

    /// Removes the marks, the Platform signatures and the others, in this order, that were
    /// written before `now_s - max_age`. A signature goes only by the entry of its own write
    /// time, so an entry left by an earlier one under the same id doesn't take it along.
    /// Each batch is atomic; an error can follow earlier successful batches.
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:351-385 CleanupOldRecoveredSigs
    pub fn cleanup_old(&mut self, max_age: i64, now_s: i64) -> Result<(), K::Error> {
        for mark in Mark::ALL {
            self.time_untimed_marks(mark, now_s as u32)?;
        }
        let end_time = now_s.wrapping_sub(max_age) as u32;
        self.cleanup_marks(end_time)?;
        self.cleanup_old_platform(end_time)?;
        let start = keys::recovered_time(0, LlmqType::from_base(0), &[0; 32]);
        let entries = self.expired(&start, end_time, |key| {
            keys::decode_typed_time(key, b"rs_t").map(|(time, t, id)| (time, (t, id)))
        })?;
        let mut batch = RecSigBatch::default();
        for (time, (t, id)) in entries {
            if let Some(sig) = self.read_recovered_sig(t, &id)?
                && self
                    .kv
                    .get(&keys::recovered_message(t, &id, &sig.msg_hash))?
                    .and_then(|v| Some(u32::from_le_bytes(*v.first_chunk()?)))
                    == Some(time)
            {
                Self::remove_recovered_sig(&mut batch, t, &id, &sig.msg_hash);
            }
            batch.delete(keys::recovered_time(time, t, &id));
        }
        self.kv.write(batch)
    }

    // Core: v24.0.0 src/llmq/signing.cpp:318-322 HasVotedOnId
    pub fn has_voted(&self, t: LlmqType, id: &[u8; 32]) -> Result<bool, K::Error> {
        Ok(self.kv.get(&keys::vote(t, id))?.is_some())
    }

    // Core: v24.0.0 src/llmq/signing.cpp:324-328 GetVoteForId
    pub fn vote_for(&self, t: LlmqType, id: &[u8; 32]) -> Result<Option<[u8; 32]>, K::Error> {
        Ok(self
            .kv
            .get(&keys::vote(t, id))?
            .and_then(|v| v.get(..32).and_then(|b| b.try_into().ok())))
    }

    // Core: v24.0.0 src/llmq/signing.cpp:330-340 WriteVoteForId
    pub fn write_vote(
        &mut self,
        t: LlmqType,
        id: &[u8; 32],
        msg: &[u8; 32],
        now_s: i64,
    ) -> Result<(), K::Error> {
        let mut batch = RecSigBatch::default();
        batch.put(keys::vote(t, id), msg.to_vec());
        batch.put(keys::vote_time(now_s as u32, t, id), vec![1]);
        self.kv.write(batch)
    }

    // Core: v24.0.0 src/llmq/signing.cpp:342-381 CleanupOldVotes
    pub fn cleanup_old_votes(&mut self, max_age: i64, now_s: i64) -> Result<(), K::Error> {
        let end_time = now_s.wrapping_sub(max_age) as u32;
        let mut batch = RecSigBatch::default();
        {
            let cursor =
                self.kv.scan_from(&keys::vote_time(0, LlmqType::from_base(0), &[0; 32]))?;
            for row in cursor {
                let (key, _) = row?;
                let Some((time, t, id)) = keys::decode_typed_time(&key, b"rs_vt") else {
                    break;
                };
                if time >= end_time {
                    break;
                }
                batch.delete(keys::vote_time(time, t, &id));
                batch.delete(keys::vote(t, &id));
            }
        }
        if batch.ops.is_empty() {
            return Ok(());
        }
        self.kv.write(batch)
    }
}

fn type_id(t: LlmqType, id: &[u8; 32]) -> [u8; 33] {
    let mut out = [t.to_base(); 33];
    out[1..].copy_from_slice(id);
    out
}

/// Writes a mark with its time, and the time index's entry for it. `rs_h` also names the type and
/// id of its signature.
// Core: v24.1.0-rc.3 src/llmq/signing.cpp:176-187 WriteRecoveredSig
fn put_mark(
    batch: &mut RecSigBatch,
    mark: Mark,
    hash: &[u8; 32],
    owner: Option<&[u8; 33]>,
    now: u32,
) {
    let value = [owner.map_or(&[][..], |o| &o[..]), &now.to_le_bytes()].concat();
    batch.put(mark.key(hash), value);
    batch.put(keys::mark_time(now, mark, hash), vec![1]);
}

/// A mark's stored value; no time in one written before v24.1.
struct MarkValue<'a> {
    owner: Option<&'a [u8; 33]>,
    time: Option<u32>,
}

impl<'a> MarkValue<'a> {
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:257-288 ReadRecoveredSigMarker
    fn decode(mark: Mark, value: &'a [u8]) -> Option<Self> {
        let (owner, time) = match mark {
            Mark::Hash => {
                let (owner, rest) = value.split_first_chunk()?;
                (Some(owner), rest)
            }
            Mark::Session if value == [1] => (None, &[][..]),
            Mark::Session if value.is_empty() => return None,
            Mark::Session => (None, value),
        };
        let time = match time {
            [] => None,
            time => Some(u32::from_le_bytes(time.try_into().ok()?)),
        };
        Some(Self {
            owner,
            time,
        })
    }
}

// Core: v24.0.0 src/llmq/signing.h:96-101 CRecoveredSig::SerializationOp
fn encode_sig(sig: &RecoveredSig) -> Vec<u8> {
    let mut out = Vec::with_capacity(RecoveredSig::LEN);
    out.write(&[sig.llmq_type.to_base()]);
    out.write(sig.quorum_hash.as_bytes());
    out.write(&sig.id);
    out.write(&sig.msg_hash);
    out.write(&sig.sig);
    out
}

// Core: v24.0.0 src/llmq/signing.cpp:97-112 ReadRecoveredSig
fn decode_sig(value: &[u8]) -> Option<RecoveredSig> {
    RecoveredSig::decode(&mut &value[..])
}

#[cfg(test)]
mod tests;
