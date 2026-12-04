//! O2b-5q's `fx` names on the records tap (DESIGN-O2b-5 §3 item 3, L3's rulings Q1 and Q4 on
//! HANDBACK-5q-p2): `snap`, `qc_unmine` and `qc_remine`, rendered from each attempt's effect log
//! in emission order, a `D`'s included.
//!
//! [`FxSink`] journals what each attempt it records rendered, and [`FxJournal::merge`] adds that to
//! the attempt's record once the tap's lines are read: the InstantSend source's `fx` (5f's, "`Some`
//! is the whole fx") stays as the log wrote it, and these entries follow it. An attempt whose
//! finish failed, or whose log did not all apply, renders nothing, so its record keeps the log's
//! `fx`, absent on a `D`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use dash_consensus::hash::sha256d;
use dash_evo::Effect;
use dash_statedigest::{Effect as Fx, Hash256, Kind, Record, Value};
use dash_types::Numeric as _;
use dashd_chainstate::chain::{ConnectCx, Fatal};
use dashd_chainstate::connect::{DigestAttempt, DigestSink, EffectCoverage, FinishReport};
use dashd_chainstate::evo::codec::encode_quorum_snapshot;
use dashd_chainstate::evo::node::take_last_disconnect_report;

/// One recorded attempt: a disconnect's or a connect's, its block, and what it rendered.
struct Journaled {
    disconnect: bool,
    height: u32,
    block: Hash256,
    fx: Option<Vec<Fx>>,
}

/// What every [`FxSink`] of one session recorded and [`merge`](Self::merge) has not taken.
#[derive(Clone, Default)]
pub(crate) struct FxJournal(Arc<Mutex<VecDeque<Journaled>>>);

impl FxJournal {
    /// Each outcome record in `records` with its attempt's entries after the `fx` it carries (or
    /// as its `fx`), its attempt matched in order by kind, height and block. Attempts journaled
    /// before the matched one wrote no record, so they are dropped. A record with no matching
    /// attempt is left as it is.
    pub(crate) fn merge(&self, records: &mut [Record]) {
        let mut journal = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for record in records {
            let Record::Outcome(o) = record else {
                continue;
            };
            let disconnect = match o.kind() {
                Kind::Connect | Kind::Reject => false,
                Kind::Disconnect => true,
                _ => continue,
            };
            let Some(at) = journal.iter().position(|j| {
                j.disconnect == disconnect && i64::from(j.height) == o.id.h && j.block == o.id.b
            }) else {
                continue;
            };
            journal.drain(..at);
            let Some(j) = journal.pop_front() else {
                continue;
            };
            let Some(entries) = j.fx else {
                continue;
            };
            let mut fx = match o.o().get("fx") {
                Some(Value::Arr(fx)) => fx.clone(),
                _ => Vec::new(),
            };
            fx.extend(entries.iter().map(Fx::to_value));
            o.o_mut().set("fx", Value::Arr(fx)).expect("an fx value");
        }
    }
}

/// The records tap's sink: each attempt's 5q entries journaled, then `inner`'s record.
pub(crate) struct FxSink {
    pub(crate) inner: Box<dyn DigestSink>,
    pub(crate) journal: FxJournal,
}

impl DigestSink for FxSink {
    fn record(&mut self, cx: &ConnectCx<'_>, attempt: &DigestAttempt<'_>) -> Result<(), Fatal> {
        let j = match attempt {
            DigestAttempt::Connect(c) => Journaled {
                disconnect: false,
                height: c.at.height,
                block: Hash256::from_wire_bytes(*c.at.hash.as_bytes()),
                fx: c.outcome.as_ref().ok().and_then(|_| render(c.finish)),
            },
            DigestAttempt::Disconnect(d) => Journaled {
                disconnect: true,
                height: d.at.height,
                block: Hash256::from_wire_bytes(*d.at.hash.as_bytes()),
                fx: take_last_disconnect_report(&d.at.hash)
                    .filter(|_| d.outcome.is_ok())
                    .and_then(|r| render(&r)),
            },
        };
        self.journal.0.lock().unwrap_or_else(PoisonError::into_inner).push_back(j);
        self.inner.record(cx, attempt)
    }
}

/// The 5q entries of a finish whose whole log applied, in emission order; `None` otherwise.
fn render(report: &FinishReport) -> Option<Vec<Fx>> {
    let EffectCoverage::Known {
        emitted,
        completed,
    } = &report.effects
    else {
        return None;
    };
    (report.result.is_ok() && *completed == emitted.len())
        .then(|| emitted.iter().filter_map(landed).collect())
}

/// An effect's `fx` entry if its name is 5q's (O8 §6): `StoreQuorumSnapshot` is `snap` with
/// `SerializeHash(CQuorumSnapshot)`, `EraseMineableCommitment` `qc_unmine` and
/// `ReinsertMineableCommitment` `qc_remine`.
// Core: src/statedigest.h EffectSnapshot, llmq/snapshot.cpp StoreSnapshotForBlock,
// llmq/blockprocessor.cpp UndoBlock and RemoveMineableCommitmentsForBlock at the pin
fn landed(effect: &Effect) -> Option<Fx> {
    match effect {
        Effect::StoreQuorumSnapshot {
            llmq_type,
            cycle_base,
            snapshot,
        } => Some(Fx::Snap {
            quorum_type: i64::from(llmq_type.to_base()),
            cycle_base: Hash256::from_wire_bytes(*cycle_base.as_bytes()),
            snapshot: Hash256::from_wire_bytes(sha256d(&encode_quorum_snapshot(snapshot))),
        }),
        Effect::EraseMineableCommitment {
            llmq_type,
            quorum_hash,
            ..
        } => Some(Fx::QcUnmine {
            quorum_type: i64::from(llmq_type.to_base()),
            quorum_hash: Hash256::from_wire_bytes(*quorum_hash.as_bytes()),
        }),
        Effect::ReinsertMineableCommitment {
            commitment,
        } => Some(Fx::QcRemine {
            quorum_type: i64::from(commitment.llmq_type().to_base()),
            quorum_hash: Hash256::from_wire_bytes(*commitment.quorum_hash().as_bytes()),
        }),
        Effect::RemoveConflictingIsLock {
            ..
        }
        | Effect::ResetPlatformBan {
            ..
        }
        | Effect::NotifyMnListChanged {
            ..
        } => None,
    }
}

#[cfg(test)]
mod tests {
    use dash_statedigest::{Ident, Origin, Outcome};

    use super::*;

    fn unmine(n: u8) -> Fx {
        Fx::QcUnmine {
            quorum_type: 100,
            quorum_hash: Hash256::from_display_bytes([n; 32]),
        }
    }

    fn journaled(height: u32, n: u8, fx: Option<Vec<Fx>>) -> Journaled {
        Journaled {
            disconnect: false,
            height,
            block: Hash256::from_display_bytes([n; 32]),
            fx,
        }
    }

    /// O2b-5q r1 m6: an attempt journaled with no record (its record failed, or the session ended
    /// mid-attempt) is dropped when a later attempt's record is merged, and that record keeps its
    /// own fx; a record of another block gets nothing.
    #[test]
    fn an_unrecorded_attempt_does_not_keep_a_later_record_from_its_fx() {
        let journal = FxJournal::default();
        journal.0.lock().expect("journal").extend([
            journaled(10, 1, Some(vec![unmine(7)])),
            journaled(11, 2, Some(vec![unmine(8)])),
        ]);
        let record = |h: i64, n: u8| {
            Record::Outcome(Outcome::connect(Ident {
                h,
                b: Hash256::from_display_bytes([n; 32]),
                org: Origin::Tip,
            }))
        };
        let mut records = vec![record(11, 3), record(11, 2)];
        journal.merge(&mut records);
        let fx = |r: &Record| match r {
            Record::Outcome(o) => o.o().get("fx").cloned(),
            _ => None,
        };
        assert_eq!(fx(&records[0]), None, "another block at the height");
        assert_eq!(fx(&records[1]), Some(Value::Arr(vec![unmine(8).to_value()])));
        assert!(journal.0.lock().expect("journal").is_empty(), "the unrecorded attempt dropped");
    }
}
