//! The two passes of a rotated InstantSend type against v24.1.0-rc.3
//! `instantsend/net_instantsend.cpp` (Core PR 8101): only the current set accepts, and only a lock
//! that names the cycle of the quorum it selects.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use dash_consensus::BlockId;
use dash_consensus::primitives::{OutPoint, P2pCommitment, TxHash};
use dash_evo::llmq::{LlmqCommitment, VerifiedQuorum, commitment_version};
use dash_evo::locks::{
    Pass, QuorumScan, QuorumStatus, ScanLookup, ScannedQuorum, islock_request_id, sign_hash,
};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_pkc::bls::BlsSchemeKind;
use dash_pkc::bls::core::{public_key, sign};
use dash_types::codec::BaseCodec;

use super::*;
use crate::is::LockedTx;
use crate::is::s3_fixtures::{BASIC, Event, Rig, TestRng, entry, secret};

const INTERVAL: u32 = 24;

fn params() -> ChainSetup {
    let params =
        ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().expect("regtest");
    let llmq = params.consensus.llmq(is_type(&params)).expect("configured");
    assert!(llmq.use_rotation);
    assert_eq!((u32::from(llmq.dkg_interval), llmq.signing_active_quorum_count), (INTERVAL, 2));
    params
}

fn is_type(params: &ChainSetup) -> LlmqType {
    params.consensus.llmq_type_dip0024_instant_send
}

/// Quorum `index` of the cycle at height `24 * cycle`: its base block's tag and its key's.
fn quorum(cycle: u8, index: u8) -> u8 {
    2 * cycle + index
}

/// The cycle block, which is also the base of the cycle's quorum 0.
fn cycle_block(cycle: u8) -> [u8; 32] {
    [quorum(cycle, 0); 32]
}

/// A chain at `tip` whose cycles each have two quorums, active from the cycle's 12th block.
struct Rotated {
    tip: u32,
}

impl QuorumScanView for Rotated {
    type Error = String;

    fn tip_height(&self) -> u32 {
        self.tip
    }

    fn scan(&self, t: LlmqType, start: u32) -> Result<ScanLookup, String> {
        let cycle = u8::try_from((start + 12) / INTERVAL - 1).expect("small");
        let entries = [0, 1].map(|index| {
            let n = quorum(cycle, index);
            let mut bytes = Vec::new();
            commitment_version(true, true).encode(&mut bytes);
            bytes.push(t.to_base());
            bytes.extend([n; 32]);
            i16::from(index).encode(&mut bytes);
            bytes.extend([0, 0]);
            bytes.extend(public_key(&secret(n)).to_bytes(BlsSchemeKind::Basic));
            bytes.extend([0; 32 + 96 + 96]);
            let qc = LlmqCommitment::decode(&mut &bytes[..]).expect("a commitment");
            let qc = P2pCommitment::new(qc).expect("the side-car builds");
            ScannedQuorum::verified(BlockId(n.into()), VerifiedQuorum::mined(&qc))
        });
        Ok(ScanLookup::Held(QuorumScan {
            rotation_enabled: true,
            entries: entries.into(),
        }))
    }

    fn scan_at_tip(&self, _: LlmqType, _: usize) -> Result<ScanLookup, String> {
        unreachable!("a pass scans from its start block")
    }

    fn block_height(&self, hash: &BlockHash) -> Result<Option<u32>, String> {
        let n = u32::from(hash.as_bytes()[0]);
        Ok(Some(n / 2 * INTERVAL + n % 2))
    }

    fn quorum(&self, _: LlmqType, _: &QuorumHash) -> Result<Option<QuorumStatus>, String> {
        unreachable!("a rotated lock's quorum is selected")
    }
}

impl IsQuorumView for Rotated {
    fn cycle_hash(&self, quorum: &QuorumHash, interval: u32) -> Result<BlockHash, String> {
        assert_eq!(interval, INTERVAL);
        Ok(BlockHash::from(cycle_block(quorum.as_bytes()[0] / 2)))
    }
}

impl IsPassView for Rotated {
    type Error = String;

    fn with_pass<T: Send + 'static>(
        &self,
        f: impl PassBody<String, T>,
    ) -> Result<T, IsNetError<String>> {
        f(self, BASIC)
    }
}

/// [`Rotated`] whose first scan fails with `error`; [`NO_DESCRIPTOR`] is a missing descriptor.
struct FirstScanFails {
    inner: Rotated,
    failed: AtomicBool,
    error: &'static str,
}

const NO_DESCRIPTOR: &str = "no descriptor";

fn first_scan_fails(error: &'static str) -> FirstScanFails {
    FirstScanFails {
        inner: Rotated {
            tip: 140,
        },
        failed: AtomicBool::new(false),
        error,
    }
}

impl QuorumScanView for FirstScanFails {
    type Error = String;

    fn tip_height(&self) -> u32 {
        self.inner.tip_height()
    }

    fn scan(&self, t: LlmqType, start: u32) -> Result<ScanLookup, String> {
        if !self.failed.swap(true, Ordering::Relaxed) {
            return Err(self.error.into());
        }
        self.inner.scan(t, start)
    }

    fn scan_at_tip(&self, t: LlmqType, count: usize) -> Result<ScanLookup, String> {
        self.inner.scan_at_tip(t, count)
    }

    fn block_height(&self, hash: &BlockHash) -> Result<Option<u32>, String> {
        self.inner.block_height(hash)
    }

    fn quorum(&self, t: LlmqType, hash: &QuorumHash) -> Result<Option<QuorumStatus>, String> {
        self.inner.quorum(t, hash)
    }
}

impl IsQuorumView for FirstScanFails {
    fn cycle_hash(&self, quorum: &QuorumHash, interval: u32) -> Result<BlockHash, String> {
        self.inner.cycle_hash(quorum, interval)
    }

    fn no_descriptor(&self, e: &String) -> Option<String> {
        (e == NO_DESCRIPTOR).then(|| e.clone())
    }
}

impl IsPassView for FirstScanFails {
    type Error = String;

    fn with_pass<T: Send + 'static>(
        &self,
        f: impl PassBody<String, T>,
    ) -> Result<T, IsNetError<String>> {
        f(self, BASIC)
    }
}

/// Source `node`'s lock `tag`, naming cycle `names` and signed by the quorum of cycle `signed`
/// that its request id selects.
fn queued(node: NodeId, tag: u8, names: u8, signed: u8) -> PendingIsLockEntry {
    let params = params();
    let txid = TxHash::from([tag; 32]);
    let inputs = vec![OutPoint::new(txid, 7)];
    let id = islock_request_id(&inputs);
    let index = (id[31] >> 6) & 1;
    let n = quorum(signed, index);
    let hash = sign_hash(is_type(&params), &QuorumHash::from([n; 32]), &id, txid.as_bytes());
    let sig = sign(&secret(n), &hash, BlsSchemeKind::Basic).to_bytes(BlsSchemeKind::Basic);
    entry(node, LockedTx::new(1, inputs, txid, cycle_block(names).into(), sig.into()))
}

fn run(tip: u32, pend: &[PendingIsLockEntry]) -> Vec<Event> {
    let rig = Rig::with_params(params(), false);
    rig.net
        .process_pending_is_locks(
            &Rotated {
                tip,
            },
            pend.to_vec(),
            &mut TestRng(3),
        )
        .expect("two passes");
    rig.events()
}

fn accepted(lock: &PendingIsLockEntry) -> [Event; 2] {
    [
        Event::Process(lock.node_id, lock.islock_hash),
        Event::PushRecSig(*lock.islock.txid().as_bytes()),
    ]
}

/// Cycle 5's lock is accepted while its quorums are active, in the next cycle until the new
/// quorums are mined, and after that, when its sign height is the last block before cycle 6.
#[test]
fn a_lock_of_its_own_cycle_is_accepted_on_the_current_pass() {
    let lock = queued(1, 1, 5, 5);
    for tip in [132, 143, 144, 145, 155, 156, 200] {
        assert_eq!(run(tip, std::slice::from_ref(&lock)), accepted(&lock), "tip {tip}");
    }
}

/// Between cycle 6's first block and its quorums cycle 5's still sign. A copy of their lock that
/// names cycle 6 is dropped with no score and no second pass, and costs its source nothing else.
#[test]
fn a_lock_naming_another_cycle_is_dropped_unscored_and_not_retried() {
    let (altered, valid) = (queued(1, 1, 6, 5), queued(1, 2, 5, 5));
    let pend = [altered.clone(), valid.clone()];
    let rig = Rig::with_params(params(), false);
    let targets = rig
        .net
        .batch_targets(
            &Rotated {
                tip: 150,
            },
            Pass::Current,
            &pend,
        )
        .unwrap();
    assert!(matches!(targets[..], [BatchTarget::OtherCycle, BatchTarget::Push { .. }]));
    let retry = rig.net.process_pending_instant_send_locks(
        &Rotated {
            tip: 150,
        },
        Pass::Current,
        &pend,
        &mut TestRng(3),
    );
    assert_eq!(retry.unwrap(), BTreeSet::new());
    assert_eq!(run(150, &pend), accepted(&valid));
}

/// A lock of cycle 4 that names cycle 5 fails on the current set and verifies on the previous one:
/// not accepted, no recovered signature kept, and its source not scored.
#[test]
fn the_previous_set_spares_the_source_and_accepts_nothing() {
    let older = queued(1, 1, 5, 4);
    assert!(run(140, std::slice::from_ref(&older)).is_empty());
    let rig = Rig::with_params(params(), false);
    let pend = [older];
    let targets = rig
        .net
        .batch_targets(
            &Rotated {
                tip: 140,
            },
            Pass::Previous,
            &pend,
        )
        .unwrap();
    let data =
        rig.net.build_verification_batch(Pass::Previous, BASIC, &pend, targets, &mut TestRng(3));
    assert_eq!(data.verify_count, 1);
    assert!(data.rec_sig(&pend[0].islock_hash).is_none());
}

/// Forged locks fail both passes: their source is scored once, and its valid lock is accepted.
#[test]
fn a_forged_lock_scores_its_source_and_leaves_its_valid_lock() {
    let valid = queued(1, 2, 5, 5);
    let pend = [queued(1, 1, 5, 9), valid.clone(), queued(1, 3, 5, 9), queued(2, 4, 5, 4)];
    let mut want = accepted(&valid).to_vec();
    want.push(Event::Misbehaving(1, OLD_ACTIVE_SET_FAILURE_MISBEHAVIOR_SCORE));
    assert_eq!(run(140, &pend), want);
}

/// A lock whose quorum no file descriptor is free to read is dropped with no score and no second
/// pass, and the pass goes on with the next one. Any other fault ends the pass.
#[test]
fn a_lock_without_a_free_descriptor_is_dropped_unscored_and_not_retried() {
    let pend = [queued(1, 1, 5, 9), queued(1, 2, 5, 5)];
    let process = |error| {
        let rig = Rig::with_params(params(), false);
        let view = first_scan_fails(error);
        let r = rig.net.process_pending_is_locks(&view, pend.to_vec(), &mut TestRng(3));
        (r, rig.events())
    };
    let (r, events) = process(NO_DESCRIPTOR);
    r.expect("the pass goes on");
    assert_eq!(events, accepted(&pend[1]), "the forged lock is never checked");
    let (r, events) = process("damaged");
    assert!(matches!(r, Err(IsNetError::View(e)) if e == "damaged"));
    assert!(events.is_empty());

    let rig = Rig::with_params(params(), false);
    let view = first_scan_fails(NO_DESCRIPTOR);
    let process = || {
        let pend = pend[1..].to_vec();
        rig.net.process_pending_is_locks(&view, pend, &mut TestRng(3)).expect("a pass");
        rig.events()
    };
    assert!(process().is_empty());
    assert_eq!(process(), accepted(&pend[1]), "the same lock again");
}
