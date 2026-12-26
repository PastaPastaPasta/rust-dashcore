use super::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const T: LlmqType = LlmqType::LlmqTest;
const P: LlmqType = LlmqType::LlmqTestPlatform;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Error {
    Get,
    Open,
    Advance,
    Write,
}

#[derive(Default)]
struct Mem {
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    fail_get: bool,
    fail_open: bool,
    fail_after: Option<usize>,
    fail_write: bool,
    writes: Vec<RecSigBatch>,
}

impl RecSigKv for Mem {
    type Error = Error;

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
        if self.fail_get {
            return Err(Error::Get);
        }
        Ok(self.rows.get(key).cloned())
    }

    fn scan_from(&self, start: &[u8]) -> Result<RecSigScan<'_, Self::Error>, Self::Error> {
        if self.fail_open {
            return Err(Error::Open);
        }
        let rows = self.rows.range(start.to_vec()..).enumerate().map(|(i, (k, v))| {
            if self.fail_after.is_some_and(|n| i >= n) {
                Err(Error::Advance)
            } else {
                Ok((k.clone(), v.clone()))
            }
        });
        Ok(Box::new(rows))
    }

    fn write(&mut self, batch: RecSigBatch) -> Result<(), Self::Error> {
        if self.fail_write {
            return Err(Error::Write);
        }
        for op in &batch.ops {
            match op {
                RecSigOp::Put(key, value) => {
                    self.rows.insert(key.clone(), value.clone());
                }
                RecSigOp::Delete(key) => {
                    self.rows.remove(key);
                }
            }
        }
        self.writes.push(batch);
        Ok(())
    }
}

fn sig(t: LlmqType, id: u8, msg: u8, quorum: u8) -> RecoveredSig {
    RecoveredSig {
        llmq_type: t,
        quorum_hash: [quorum; 32].into(),
        id: [id; 32],
        msg_hash: [msg; 32],
        sig: [quorum; 96],
    }
}

fn db() -> RecSigDb<Mem> {
    RecSigDb::new(Mem::default(), P)
}
fn sample() -> RecoveredSig {
    sig(T, 1, 2, 3)
}

#[test]
fn has_for_signing_uses_platform_message_and_other_types_id() {
    let mut db = db();
    for t in [T, P] {
        let r = sig(t, 1, 2, 3);
        assert!(!db.has_for_signing(t, &r.id, &r.msg_hash).unwrap());
        db.write(&r, 100).unwrap();
        assert!(db.has_for_signing(t, &r.id, &r.msg_hash).unwrap());
        assert_eq!(db.has_for_signing(t, &r.id, &[4; 32]).unwrap(), t != P);
        assert!(!db.has_for_signing(t, &[5; 32], &r.msg_hash).unwrap());
    }
}

#[test]
fn has_recovered_sig() {
    let mut db = db();
    let r = sample();
    assert!(!db.has_recovered_sig(T, &r.id, &r.msg_hash).unwrap());
    db.write(&r, 100).unwrap();
    assert!(db.has_recovered_sig(T, &r.id, &r.msg_hash).unwrap());
    assert!(!db.has_recovered_sig(T, &r.id, &[4; 32]).unwrap());
    assert!(!db.has_recovered_sig(P, &r.id, &r.msg_hash).unwrap());
}

#[test]
fn has_for_id() {
    let mut db = db();
    let r = sample();
    assert!(!db.has_for_id(T, &r.id).unwrap());
    db.write(&r, 100).unwrap();
    assert!(db.has_for_id(T, &r.id).unwrap());
    db.write(&sig(P, 1, 2, 3), 100).unwrap();
    assert!(!db.has_for_id(P, &r.id).unwrap());
}

#[test]
fn has_for_session() {
    let mut db = db();
    let r = sample();
    assert!(!db.has_for_session(&r.sign_hash()).unwrap());
    db.write(&r, 100).unwrap();
    assert!(db.has_for_session(&r.sign_hash()).unwrap());
    assert!(!db.has_for_session(&sig(T, 1, 4, 3).sign_hash()).unwrap());
}

#[test]
fn has_for_hash() {
    let mut db = db();
    let r = sample();
    assert!(!db.has_for_hash(&r.hash()).unwrap());
    db.write(&r, 100).unwrap();
    assert!(db.has_for_hash(&r.hash()).unwrap());
    assert!(!db.has_for_hash(&[0; 32]).unwrap());
}

#[test]
fn get_by_hash() {
    let mut db = db();
    let r = sample();
    assert_eq!(db.get_by_hash(&r.hash()).unwrap(), None);
    db.write(&r, 100).unwrap();
    assert_eq!(db.get_by_hash(&r.hash()).unwrap(), Some(r.clone()));
    let p = sig(P, 1, 2, 3);
    db.write(&p, 100).unwrap();
    assert_eq!(db.get_by_hash(&p.hash()).unwrap(), Some(p));
    db.store_mut().rows.insert(keys::recovered_platform(&r.hash()), vec![0]);
    assert_eq!(db.get_by_hash(&r.hash()).unwrap(), Some(r));
}

#[test]
fn get_by_id() {
    let mut db = db();
    let r = sample();
    assert_eq!(db.get_by_id(T, &r.id).unwrap(), None);
    db.write(&r, 100).unwrap();
    assert_eq!(db.get_by_id(T, &r.id).unwrap(), Some(r));
    db.write(&sig(P, 1, 2, 3), 100).unwrap();
    assert_eq!(db.get_by_id(P, &[1; 32]).unwrap(), None);
}

#[test]
fn get() {
    let mut db = db();
    let r = sample();
    assert_eq!(db.get(T, &r.id, &r.msg_hash).unwrap(), None);
    db.write(&r, 100).unwrap();
    assert_eq!(db.get(T, &r.id, &r.msg_hash).unwrap(), Some(r.clone()));
    assert_eq!(db.get(T, &r.id, &[4; 32]).unwrap(), None);
    let p = sig(P, 1, 2, 3);
    db.write(&p, 100).unwrap();
    assert_eq!(db.get(P, &p.id, &p.msg_hash).unwrap(), Some(p));
}

#[test]
fn write_uses_core_record_and_value_bytes_without_erasing_votes() {
    let mut db = db();
    let r = sample();
    db.write_vote(T, &r.id, &r.msg_hash, 50).unwrap();
    db.write(&r, 0x01020304).unwrap();
    let rows = &db.store().rows;
    let expected = [vec![100], vec![3; 32], vec![1; 32], vec![2; 32], vec![3; 96]].concat();
    assert_eq!(rows[&keys::recovered(T, &r.id)], expected);
    assert_eq!(rows[&keys::recovered_message(T, &r.id, &r.msg_hash)], [4, 3, 2, 1]);
    let owner_and_time = [vec![100], vec![1; 32], vec![4, 3, 2, 1]].concat();
    assert_eq!(rows[&keys::recovered_hash(&r.hash())], owner_and_time);
    assert_eq!(rows[&keys::recovered_session(&r.sign_hash())], [4, 3, 2, 1]);
    assert_eq!(rows[&keys::mark_time(0x01020304, Mark::Hash, &r.hash())], [1]);
    assert_eq!(rows[&keys::mark_time(0x01020304, Mark::Session, &r.sign_hash())], [1]);
    assert_eq!(db.vote_for(T, &r.id).unwrap(), Some(r.msg_hash));
}

#[test]
fn truncate_retains_the_marks_until_their_own_age_is_up() {
    let mut db = db();
    let r = sample();
    db.write(&r, 10).unwrap();
    db.truncate(T, &r.id).unwrap();
    assert!(!db.has_for_id(T, &r.id).unwrap());
    assert!(!db.has_recovered_sig(T, &r.id, &r.msg_hash).unwrap());
    assert!(db.has_for_hash(&r.hash()).unwrap());
    assert!(db.has_for_session(&r.sign_hash()).unwrap());
    assert_eq!(db.get_by_hash(&r.hash()).unwrap(), None);
    assert!(db.store().rows.contains_key(&keys::recovered_time(10, T, &r.id)));
    db.cleanup_old(60, 70).unwrap();
    assert!(db.has_for_hash(&r.hash()).unwrap());
    assert!(db.has_for_session(&r.sign_hash()).unwrap());
    db.cleanup_old(60, 71).unwrap();
    assert!(db.store().rows.is_empty());
    let p = sig(P, 1, 2, 3);
    db.write(&p, 10).unwrap();
    db.truncate(P, &p.id).unwrap();
    assert_eq!(db.get(P, &p.id, &p.msg_hash).unwrap(), Some(p));
}

#[test]
fn cleanup_old_strict_boundary_and_order() {
    let mut db = db();
    for t in [T, P] {
        for time in [39, 40, 41] {
            db.write(&sig(t, time, time, 1), time as i64).unwrap();
        }
    }
    db.cleanup_old(60, 100).unwrap();
    for t in [T, P] {
        for time in [39, 40, 41] {
            let r = sig(t, time, time, 1);
            assert_eq!(db.has_recovered_sig(t, &r.id, &r.msg_hash).unwrap(), time >= 40);
            assert_eq!(db.has_for_hash(&r.hash()).unwrap(), time >= 40);
            assert_eq!(db.has_for_session(&r.sign_hash()).unwrap(), time >= 40);
        }
    }
    let writes = &db.store().writes;
    let last = &writes[writes.len() - 3..];
    for (batch, prefix) in last.iter().zip([b"\x04rs_h", b"\x04rs_p", b"\x04rs_r"]) {
        assert!(matches!(&batch.ops[0], RecSigOp::Delete(k) if k.starts_with(prefix)));
    }
}

#[test]
fn platform_messages_and_legacy_by_id_records() {
    for p in [P, LlmqType::Llmq100_67, LlmqType::Llmq25_67, LlmqType::LlmqDevnetPlatform] {
        let mut db = RecSigDb::new(Mem::default(), p);
        for msg in [1, 2, 3] {
            db.write(&sig(p, 1, msg, msg), 100).unwrap();
        }
        for msg in [1, 2, 3] {
            let r = sig(p, 1, msg, msg);
            assert!(db.has_recovered_sig(p, &r.id, &r.msg_hash).unwrap());
            assert_eq!(db.get(p, &r.id, &r.msg_hash).unwrap(), Some(r));
        }
        assert!(!db.has_for_id(p, &[1; 32]).unwrap());
        assert_eq!(db.get_by_id(p, &[1; 32]).unwrap(), None);
    }
    let r = sig(P, 2, 3, 4);
    let mut legacy = RecSigDb::new(Mem::default(), T);
    legacy.write(&r, 10).unwrap();
    let legacy_store = legacy.into_inner();
    let legacy = RecSigDb::new(legacy_store, P);
    assert!(legacy.has_for_id(P, &r.id).unwrap());
    assert!(legacy.has_recovered_sig(P, &r.id, &r.msg_hash).unwrap());
    assert_eq!(legacy.get(P, &r.id, &r.msg_hash).unwrap(), Some(r));
}

#[test]
fn has_voted() {
    let mut db = db();
    assert!(!db.has_voted(T, &[1; 32]).unwrap());
    db.write_vote(T, &[1; 32], &[2; 32], 10).unwrap();
    assert!(db.has_voted(T, &[1; 32]).unwrap());
    assert!(!db.has_voted(P, &[1; 32]).unwrap());
}

#[test]
fn vote_for() {
    let mut db = db();
    assert_eq!(db.vote_for(T, &[1; 32]).unwrap(), None);
    db.write_vote(T, &[1; 32], &[2; 32], 10).unwrap();
    assert_eq!(db.vote_for(T, &[1; 32]).unwrap(), Some([2; 32]));
}

#[test]
fn write_vote_keeps_prior_time_indexes() {
    let mut db = db();
    db.write_vote(T, &[1; 32], &[2; 32], 10).unwrap();
    db.write_vote(T, &[1; 32], &[3; 32], 20).unwrap();
    assert_eq!(db.vote_for(T, &[1; 32]).unwrap(), Some([3; 32]));
    assert!(db.store().rows.contains_key(&keys::vote_time(10, T, &[1; 32])));
    assert!(db.store().rows.contains_key(&keys::vote_time(20, T, &[1; 32])));
    db.cleanup_old_votes(60, 71).unwrap();
    assert_eq!(db.vote_for(T, &[1; 32]).unwrap(), None);
    assert!(db.store().rows.contains_key(&keys::vote_time(20, T, &[1; 32])));
}

#[test]
fn cleanup_old_votes_strict_boundary() {
    let mut db = db();
    for time in [39, 40, 41] {
        db.write_vote(T, &[time; 32], &[2; 32], time as i64).unwrap();
    }
    db.cleanup_old_votes(60, 100).unwrap();
    for time in [39, 40, 41] {
        assert_eq!(db.has_voted(T, &[time; 32]).unwrap(), time >= 40);
    }
}

#[test]
fn storage_errors_propagate_and_failed_batches_are_atomic() {
    let mut db = db();
    let r = sample();
    db.write(&r, 10).unwrap();
    db.kv.fail_get = true;
    assert_eq!(db.get_by_id(T, &r.id), Err(Error::Get));
    assert_eq!(db.has_for_hash(&r.hash()), Err(Error::Get));
    db.kv.fail_get = false;
    db.kv.fail_open = true;
    assert_eq!(db.cleanup_old(0, 100), Err(Error::Open));
    db.kv.fail_open = false;
    for platform in [false, true] {
        let mut db = RecSigDb::new(Mem::default(), P);
        let t = if platform {
            P
        } else {
            T
        };
        for n in [1, 2] {
            db.write(&sig(t, n, n, n), 10).unwrap();
        }
        db.write_vote(T, &[1; 32], &[2; 32], 10).unwrap();
        db.write_vote(T, &[2; 32], &[3; 32], 10).unwrap();
        let before = db.kv.rows.clone();
        db.kv.fail_after = Some(1);
        assert_eq!(db.cleanup_old(0, 100), Err(Error::Advance));
        assert_eq!(db.kv.rows, before);
        assert_eq!(db.cleanup_old_votes(0, 100), Err(Error::Advance));
        assert_eq!(db.kv.rows, before);
        db.kv.fail_after = None;
        db.kv.fail_write = true;
        assert_eq!(db.write(&sig(T, 3, 3, 3), 10), Err(Error::Write));
        assert_eq!(db.kv.rows, before);
    }
}

/// Each pass of the cleanup, once the marks without a time are done: its scan's error and its
/// read's error come back, and nothing is removed.
#[test]
fn each_cleanup_pass_returns_its_storage_errors() {
    for (t, marks) in [(T, true), (P, false), (T, false)] {
        let mut db = db();
        for n in [1, 2] {
            db.write(&sig(t, n, n, n), 10).unwrap();
        }
        db.cleanup_old(60, 60).unwrap();
        assert_eq!(db.untimed_scan, [None; 2]);
        // Without entries of the marks, their pass ends and the signatures' own is next.
        db.kv.rows.retain(|k, _| marks || !k.starts_with(b"\x04rs_e"));
        let before = db.kv.rows.clone();
        db.kv.fail_after = Some(1);
        assert_eq!(db.cleanup_old(60, 100), Err(Error::Advance), "{t:?} {marks}");
        assert_eq!(db.kv.rows, before);
        db.kv.fail_after = None;
        db.kv.fail_get = true;
        assert_eq!(db.cleanup_old(60, 100), Err(Error::Get), "{t:?} {marks}");
        assert_eq!(db.kv.rows, before);
        db.kv.fail_get = false;
        db.cleanup_old(60, 100).unwrap();
        assert!(!db.has_recovered_sig(t, &[1; 32], &[1; 32]).unwrap());
    }
}

#[test]
fn malformed_values_and_iterator_stop_match_core_reads() {
    let mut db = db();
    let r = sample();
    db.kv.rows.insert(keys::recovered(T, &r.id), vec![0]);
    assert!(db.has_for_id(T, &r.id).unwrap());
    assert_eq!(db.get_by_id(T, &r.id).unwrap(), None);
    db.write(&r, 10).unwrap();
    // GetKey fails on this short time key: later records must be left alone.
    db.kv.rows.insert(b"\x04rs_t\0\0\0\x01".to_vec(), vec![1]);
    db.cleanup_old(0, 100).unwrap();
    assert_eq!(db.get_by_id(T, &r.id).unwrap(), Some(r));
}

/// A type and an id.
type Owner = (u8, [u8; 32]);

// An independent logical transcription of v24.1.0-rc.3 signing.cpp:154-450. These maps model Core's
// records and indexes, including obsolete indexes left by overwrites and truncation;
// they do not call the DB implementation or its key codecs.
#[derive(Default)]
struct CoreModel {
    records: BTreeMap<(u8, [u8; 32]), RecoveredSig>,
    messages: BTreeMap<(u8, [u8; 32], [u8; 32]), u32>,
    times: BTreeSet<(u32, u8, [u8; 32])>,
    /// Each mark's owner and time.
    hashes: BTreeMap<[u8; 32], (Owner, u32)>,
    sessions: BTreeMap<[u8; 32], u32>,
    mark_times: BTreeSet<(u32, bool, [u8; 32])>,
    platform: BTreeMap<[u8; 32], RecoveredSig>,
    platform_messages: BTreeMap<(u8, [u8; 32], [u8; 32]), [u8; 32]>,
    platform_times: BTreeSet<(u32, [u8; 32])>,
    votes: BTreeMap<(u8, [u8; 32]), [u8; 32]>,
    vote_times: BTreeSet<(u32, u8, [u8; 32])>,
}

impl CoreModel {
    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:154-196 WriteRecoveredSig
    fn write(&mut self, r: &RecoveredSig, now: u32) {
        let t = r.llmq_type.to_base();
        if r.llmq_type == P {
            self.platform.insert(r.hash(), r.clone());
            self.platform_messages.insert((t, r.id, r.msg_hash), r.hash());
            self.platform_times.insert((now, r.hash()));
        } else {
            self.records.insert((t, r.id), r.clone());
            self.messages.insert((t, r.id, r.msg_hash), now);
            self.times.insert((now, t, r.id));
        }
        self.hashes.insert(r.hash(), ((t, r.id), now));
        self.sessions.insert(r.sign_hash(), now);
        self.mark_times.insert((now, false, r.hash()));
        self.mark_times.insert((now, true, r.sign_hash()));
    }

    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:198-214 RemoveRecoveredSig
    fn remove(&mut self, t: u8, id: [u8; 32]) {
        if let Some(r) = self.records.remove(&(t, id)) {
            self.messages.remove(&(r.llmq_type.to_base(), r.id, r.msg_hash));
        }
    }

    // Core: v24.1.0-rc.3 src/llmq/signing.cpp:231-254, :323-385 CleanupOldRecoveredSigs. The
    // sequences are shorter than one pass, so its bound plays no part here.
    fn cleanup(&mut self, end: u32) {
        let expired: Vec<_> =
            self.mark_times.iter().copied().filter(|(at, _, _)| *at < end).collect();
        for (at, session, hash) in expired {
            if session && self.sessions.get(&hash) == Some(&at) {
                self.sessions.remove(&hash);
            }
            if !session && self.hashes.get(&hash).is_some_and(|(_, time)| *time == at) {
                self.hashes.remove(&hash);
            }
            self.mark_times.remove(&(at, session, hash));
        }
        let expired: Vec<_> =
            self.platform_times.iter().copied().filter(|(at, _)| *at < end).collect();
        for (at, hash) in expired {
            if let Some(r) = self.platform.remove(&hash) {
                self.platform_messages.remove(&(r.llmq_type.to_base(), r.id, r.msg_hash));
            }
            self.platform_times.remove(&(at, hash));
        }
        let expired: Vec<_> = self.times.iter().copied().filter(|(at, _, _)| *at < end).collect();
        for (at, t, id) in expired {
            let written = self.records.get(&(t, id)).map(|r| self.messages[&(t, id, r.msg_hash)]);
            if written == Some(at) {
                self.remove(t, id);
            }
            self.times.remove(&(at, t, id));
        }
    }

    // Core: v24.0.0 src/llmq/signing.cpp:342-381 CleanupOldVotes
    fn cleanup_votes(&mut self, end: u32) {
        let expired: Vec<_> =
            self.vote_times.iter().copied().filter(|(at, _, _)| *at < end).collect();
        for (at, t, id) in expired {
            self.votes.remove(&(t, id));
            self.vote_times.remove(&(at, t, id));
        }
    }

    // Core: v24.0.0 src/llmq/signing.cpp:114-126 GetRecoveredSigByHash
    fn by_hash(&self, hash: &[u8; 32]) -> Option<RecoveredSig> {
        self.platform
            .get(hash)
            .cloned()
            .or_else(|| self.hashes.get(hash).and_then(|(k, _)| self.records.get(k)).cloned())
    }

    fn check(&self, db: &RecSigDb<Mem>, probes: &[RecoveredSig]) {
        assert_eq!(count(db, b"\x04rs_e"), self.mark_times.len());
        assert_eq!(count(db, b"\x04rs_t"), self.times.len());
        assert_eq!(count(db, b"\x04rs_u"), self.platform_times.len());
        for r in probes {
            let k = (r.llmq_type.to_base(), r.id);
            let m = (k.0, r.id, r.msg_hash);
            assert_eq!(db.has_for_id(r.llmq_type, &r.id).unwrap(), self.records.contains_key(&k));
            assert_eq!(db.get_by_id(r.llmq_type, &r.id).unwrap(), self.records.get(&k).cloned());
            assert_eq!(db.has_for_hash(&r.hash()).unwrap(), self.hashes.contains_key(&r.hash()));
            assert_eq!(
                db.has_for_session(&r.sign_hash()).unwrap(),
                self.sessions.contains_key(&r.sign_hash())
            );
            assert_eq!(db.get_by_hash(&r.hash()).unwrap(), self.by_hash(&r.hash()));
            assert_eq!(
                db.has_recovered_sig(r.llmq_type, &r.id, &r.msg_hash).unwrap(),
                self.messages.contains_key(&m)
                    || (r.llmq_type == P && self.platform_messages.contains_key(&m))
            );
            let result = if r.llmq_type == P && self.platform_messages.contains_key(&m) {
                self.by_hash(&self.platform_messages[&m])
            } else {
                self.records.get(&k).filter(|stored| stored.msg_hash == r.msg_hash).cloned()
            };
            assert_eq!(db.get(r.llmq_type, &r.id, &r.msg_hash).unwrap(), result);
            assert_eq!(db.has_voted(r.llmq_type, &r.id).unwrap(), self.votes.contains_key(&k));
            assert_eq!(db.vote_for(r.llmq_type, &r.id).unwrap(), self.votes.get(&k).copied());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, .. ProptestConfig::default() })]
    #[test]
    fn random_sequences_match_core_model(ops in prop::collection::vec((0u8..6, any::<bool>(), 1u8..4, 1u8..4, 1u8..3, 0u32..150, 0u32..70), 1..100)) {
        let mut db = db(); let mut model = CoreModel::default();
        let probes: Vec<_> = [T,P].into_iter().flat_map(|t| (1..4).flat_map(move |id| (1..4).flat_map(move |msg| (1..3).map(move |q| sig(t,id,msg,q))))).collect();
        for (op, platform, id, msg, q, now, age) in ops {
            let t = if platform { P } else { T }; let r = sig(t,id,msg,q);
            match op {
                0 | 1 => { db.write(&r, now as i64).unwrap(); model.write(&r, now); }
                2 => { db.truncate(t, &r.id).unwrap(); model.remove(t.to_base(), r.id); }
                3 => { db.cleanup_old(age as i64, now as i64).unwrap(); model.cleanup(now.wrapping_sub(age)); }
                4 => { db.write_vote(t, &r.id, &r.msg_hash, now as i64).unwrap(); model.votes.insert((t.to_base(),r.id),r.msg_hash); model.vote_times.insert((now,t.to_base(),r.id)); }
                _ => { db.cleanup_old_votes(age as i64, now as i64).unwrap(); model.cleanup_votes(now.wrapping_sub(age)); }
            }
            model.check(&db, &probes);
        }
    }
}

#[test]
fn platform_old_object_cleanup_erases_the_shared_message_index() {
    let mut db = db();
    let old = sig(P, 1, 2, 3);
    let mut newer = old.clone();
    newer.sig[0] ^= 1;
    db.write(&old, 10).unwrap();
    db.write(&newer, 100).unwrap();
    db.cleanup_old(60, 100).unwrap();
    assert!(!db.has_for_hash(&old.hash()).unwrap());
    assert!(db.has_for_hash(&newer.hash()).unwrap());
    assert_eq!(db.get_by_hash(&newer.hash()).unwrap(), Some(newer));
    assert!(!db.has_recovered_sig(P, &old.id, &old.msg_hash).unwrap());
    assert!(db.has_for_session(&old.sign_hash()).unwrap(), "written again since");
}

#[test]
fn platform_read_gate_uses_configured_type_after_reopening() {
    let mut original = db();
    let r = sig(P, 1, 2, 3);
    original.write(&r, 10).unwrap();
    let changed = RecSigDb::new(original.into_inner(), T);
    assert!(!changed.has_recovered_sig(P, &r.id, &r.msg_hash).unwrap());
    assert_eq!(changed.get(P, &r.id, &r.msg_hash).unwrap(), None);
    assert_eq!(changed.get_by_hash(&r.hash()).unwrap(), Some(r));
}

#[test]
fn write_pins_platform_time_and_vote_value_bytes() {
    let mut db = db();
    let p = sig(P, 1, 2, 3);
    db.write(&p, 0x01020304).unwrap();
    db.write_vote(T, &[5; 32], &[6; 32], 0x01020304).unwrap();
    let r = sample();
    db.write(&r, 0x01020304).unwrap();
    let rows = &db.store().rows;
    assert_eq!(rows[&keys::recovered_platform(&p.hash())], encode_sig(&p));
    assert_eq!(rows[&keys::recovered_platform_message(P, &p.id, &p.msg_hash)], p.hash());
    assert_eq!(rows[&keys::recovered_platform_time(0x01020304, &p.hash())], [1]);
    assert_eq!(rows[&keys::recovered_time(0x01020304, T, &r.id)], [1]);
    assert_eq!(rows[&keys::vote(T, &[5; 32])], [6; 32]);
    assert_eq!(rows[&keys::vote_time(0x01020304, T, &[5; 32])], [1]);
}

#[test]
fn over_long_time_keys_erase_the_reencoded_key_and_stay() {
    let mut db = db();
    let r = sample();
    let p = sig(P, 1, 2, 3);
    db.write(&r, 10).unwrap();
    db.write(&p, 10).unwrap();
    db.write_vote(T, &r.id, &r.msg_hash, 10).unwrap();
    let canonical = [
        keys::recovered_platform_time(10, &p.hash()),
        keys::recovered_time(10, T, &r.id),
        keys::vote_time(10, T, &r.id),
    ];
    let long: Vec<Vec<u8>> = canonical.iter().map(|k| [k.clone(), vec![0xaa]].concat()).collect();
    for key in &long {
        db.kv.rows.insert(key.clone(), vec![1]);
    }
    db.cleanup_old(60, 100).unwrap();
    db.cleanup_old_votes(60, 100).unwrap();
    for (canonical, long) in canonical.iter().zip(&long) {
        assert!(!db.store().rows.contains_key(canonical));
        assert!(db.store().rows.contains_key(long));
    }
    assert!(!db.has_for_id(T, &r.id).unwrap());
    assert!(!db.has_for_hash(&p.hash()).unwrap());
    assert!(!db.has_voted(T, &r.id).unwrap());
}

#[test]
fn short_platform_and_vote_time_keys_stop_their_scans() {
    let mut db = db();
    let p = sig(P, 1, 2, 3);
    db.write(&p, 10).unwrap();
    db.write_vote(T, &[1; 32], &[2; 32], 10).unwrap();
    db.kv.rows.insert(b"\x04rs_u\0\0\0\x01".to_vec(), vec![1]);
    db.kv.rows.insert(b"\x05rs_vt\0\0\0\x01".to_vec(), vec![1]);
    db.cleanup_old(0, 100).unwrap();
    db.cleanup_old_votes(0, 100).unwrap();
    assert_eq!(db.get_by_hash(&p.hash()).unwrap(), Some(p));
    assert!(db.has_voted(T, &[1; 32]).unwrap());
}

#[test]
fn platform_gate_compares_numeric_type_values() {
    let shadow = LlmqType::Unknown(P.to_base());
    let mut db = RecSigDb::new(Mem::default(), shadow);
    let p = sig(P, 1, 2, 3);
    db.write(&p, 10).unwrap();
    assert!(db.store().rows.contains_key(&keys::recovered_platform(&p.hash())));
    assert!(!db.has_for_id(P, &p.id).unwrap());
    assert!(db.has_recovered_sig(P, &p.id, &p.msg_hash).unwrap());
    assert_eq!(db.get(P, &p.id, &p.msg_hash).unwrap(), Some(p));
}

fn id_of(n: u32) -> [u8; 32] {
    let mut id = [0; 32];
    id[..4].copy_from_slice(&n.to_be_bytes());
    id
}

/// Writes `n` signatures of type `t` at time 10, each under its own id.
fn written(t: LlmqType, n: u32) -> RecSigDb<Mem> {
    let mut db = db();
    for i in 0..n {
        let mut r = sig(t, 1, 2, 3);
        r.id = id_of(i);
        db.write(&r, 10).unwrap();
    }
    db
}

fn count(db: &RecSigDb<Mem>, prefix: &[u8; 5]) -> usize {
    db.store().rows.keys().filter(|k| k.starts_with(prefix)).count()
}

// Core: v24.1.0-rc.3 src/llmq/signing.cpp:28-30 MAX_CLEANUP_ENTRIES
#[test]
fn a_pass_takes_a_thousand_entries_of_each_index_and_the_next_goes_on() {
    for (t, object, time) in [(T, b"\x04rs_r", b"\x04rs_t"), (P, b"\x04rs_p", b"\x04rs_u")] {
        let mut db = written(t, 1_250);
        let objects = count(&db, object);
        for (marks, left) in [(1_500, 250), (500, 0), (0, 0)] {
            db.cleanup_old(60, 100).unwrap();
            assert_eq!(count(&db, b"\x04rs_e"), marks);
            assert_eq!(count(&db, b"\x04rs_h") + count(&db, b"\x04rs_s"), marks);
            assert_eq!(count(&db, time), left);
            assert_eq!(count(&db, object), objects / 1_250 * left);
        }
        assert!(db.store().rows.is_empty());
    }
}

/// The marks of `r` as a version before v24.1 writes them.
fn untimed_marks(r: &RecoveredSig) -> [(Vec<u8>, Vec<u8>); 2] {
    [
        (keys::recovered_hash(&r.hash()), type_id(r.llmq_type, &r.id).to_vec()),
        (keys::recovered_session(&r.sign_hash()), vec![1]),
    ]
}

// Core: v24.1.0-rc.3 src/llmq/signing.cpp:291-321 MigrateLegacyMarkers
#[test]
fn marks_without_a_time_get_one_and_go_a_full_age_later() {
    let mut db = db();
    let n = 2_300;
    let sigs: Vec<_> = (0..n)
        .map(|i| {
            let mut r = sample();
            r.id = id_of(i);
            r
        })
        .collect();
    db.kv.rows.extend(sigs.iter().flat_map(untimed_marks));
    for (now, timed) in [(100, 2_000), (105, 4_000), (110, 4_600), (115, 4_600)] {
        db.cleanup_old(60, now).unwrap();
        assert_eq!(count(&db, b"\x04rs_e"), timed);
    }
    let r = &sigs[0];
    assert!(sigs.iter().all(|r| db.has_for_hash(&r.hash()).unwrap()));
    assert!(sigs.iter().all(|r| db.has_for_session(&r.sign_hash()).unwrap()));
    let value = &db.store().rows[&keys::recovered_hash(&r.hash())];
    assert_eq!(value[..33], type_id(T, &r.id));
    assert!([100u32, 105, 110].iter().any(|t| value[33..] == t.to_le_bytes()));
    for (now, left) in [(160, 4_600), (161, 2_600)] {
        for _ in 0..5 {
            db.cleanup_old(60, now).unwrap();
        }
        assert_eq!(count(&db, b"\x04rs_e"), left, "at {now}");
    }
    for _ in 0..5 {
        db.cleanup_old(60, 171).unwrap();
    }
    assert!(db.store().rows.is_empty());
}

#[test]
fn marks_without_a_time_are_looked_for_once_per_start() {
    let mut db = db();
    let (first, second) = (sample(), sig(T, 4, 5, 6));
    db.kv.rows.extend(untimed_marks(&first));
    db.kv.fail_write = true;
    assert_eq!(db.cleanup_old(60, 100), Err(Error::Write));
    db.kv.fail_write = false;
    db.cleanup_old(60, 101).unwrap();
    assert_eq!(count(&db, b"\x04rs_e"), 2, "the failed pass is done again");
    db.kv.rows.extend(untimed_marks(&second));
    db.cleanup_old(60, 110).unwrap();
    assert_eq!(count(&db, b"\x04rs_e"), 2);
    let mut db = RecSigDb::new(db.into_inner(), P);
    db.cleanup_old(60, 120).unwrap();
    assert_eq!(count(&db, b"\x04rs_e"), 4);
    db.cleanup_old(60, 162).unwrap();
    assert!(!db.has_for_hash(&first.hash()).unwrap());
    assert!(db.has_for_hash(&second.hash()).unwrap());
}

#[test]
fn a_signature_written_again_outlives_its_first_entries() {
    let first = sample();
    // The same message, then another one under the same id.
    for r in [first.clone(), sig(T, 1, 9, 3)] {
        let mut db = db();
        db.write(&first, 10).unwrap();
        db.truncate(T, &r.id).unwrap();
        db.write(&r, 50).unwrap();
        db.cleanup_old(60, 100).unwrap();
        assert_eq!(db.get_by_hash(&r.hash()).unwrap(), Some(r.clone()));
        assert!(db.has_for_session(&r.sign_hash()).unwrap());
        assert_eq!(db.has_for_hash(&first.hash()).unwrap(), r == first);
        assert!(!db.store().rows.contains_key(&keys::recovered_time(10, T, &r.id)));
        assert_eq!(count(&db, b"\x04rs_e"), 2);
        db.cleanup_old(60, 111).unwrap();
        assert!(db.store().rows.is_empty());
    }
}

// Core: v24.1.0-rc.3 src/llmq/signing.cpp:257-288 ReadRecoveredSigMarker
#[test]
fn a_mark_whose_value_is_neither_form_is_left_alone() {
    let mut db = db();
    let r = sample();
    let [(hash, owner), (session, _)] = untimed_marks(&r);
    for (hash_value, session_value) in [
        (vec![], vec![]),
        (owner[..32].to_vec(), vec![2]),
        ([&owner[..], &[1, 2, 3]].concat(), vec![1, 2, 3]),
        ([&owner[..], &[0; 5]].concat(), vec![0; 5]),
    ] {
        let rows = BTreeMap::from([
            (hash.clone(), hash_value),
            (session.clone(), session_value),
            (keys::mark_time(0, Mark::Hash, &r.hash()), vec![1]),
        ]);
        db.kv.rows = rows.clone();
        db.untimed_scan = [Some([0; 32]); 2];
        db.cleanup_old(60, 100).unwrap();
        assert_eq!(db.store().rows, rows.into_iter().filter(|(k, _)| k[4] != b'e').collect());
    }
}
