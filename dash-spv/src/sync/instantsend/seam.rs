//! InstantSend locks through the verifier seam (SB15 §2.8): `VerifyIsLock { is, peer }`, and the
//! bounded pending set retried on each lock's own generation.

use std::net::SocketAddr;
use std::time::{Instant, SystemTime};

use dash_mnlist::{LockOutcome, VerifiedIsLock};
use dashcore::ephemerealdata::instant_lock::InstantLock;

use super::manager::{InstantLockEntry, PendingInstantLock};
use super::InstantSendManager;
use crate::bridge::messages::isdlock_to_base;
use crate::client::chain::{no_quorum, verdict, LockSeam, Retry, Verdict};
use crate::error::{SyncError, SyncResult};
use crate::storage::BlockHeaderStorage;
use crate::sync::SyncEvent;

impl<H: BlockHeaderStorage> InstantSendManager<H> {
    /// An `isdlock` from `peer` through the seam. An invalid lock is not penalised.
    pub(super) async fn instantlock_by_seam(
        &mut self,
        instantlock: &InstantLock,
        peer: SocketAddr,
    ) -> SyncResult<Vec<SyncEvent>> {
        if matches!(self.seam, LockSeam::Engine) {
            return self.process_instantlock(instantlock).await;
        }
        if self.instantlocks.contains_key(&instantlock.txid) {
            return Ok(vec![]);
        }
        let (r, gen) = match &self.seam {
            LockSeam::Engine => return Ok(vec![]),
            LockSeam::Dropping(probe) => {
                probe.lock_dropped();
                return Ok(vec![]);
            }
            LockSeam::NoEngine(probe) => {
                probe.no_engine();
                no_quorum()
            }
            LockSeam::Owner(o) => match isdlock_to_base(instantlock) {
                Ok(is) => o.islock(is, peer).await?,
                Err(e) => {
                    tracing::warn!("an InstantLock from {peer} does not bridge: {e}");
                    return Ok(vec![]);
                }
            },
        };
        Ok(vec![self.on_islock(instantlock, peer, r, gen)?])
    }

    /// A lock check's outcome (§2.8): `Ok` validates the lock; `QuorumUnavailable`,
    /// `BlsUnsupported` and `UnknownCycle` keep it in the retry set, one entry per txid, with
    /// `g_lock` from this reply; any other outcome is terminal, with no penalty. Only a validated
    /// lock or a retry-set entry is cached as seen, so a later delivery of a terminal lock's txid
    /// is checked again.
    pub(crate) fn on_islock(
        &mut self,
        instantlock: &InstantLock,
        peer: SocketAddr,
        r: Result<VerifiedIsLock, LockOutcome>,
        gen: u64,
    ) -> SyncResult<SyncEvent> {
        let verdict = verdict(&r)?;
        let txid = instantlock.txid;
        let at = self
            .pending_instantlocks
            .iter()
            .position(|p| p.retry.is_some() && p.instant_lock.txid == txid);
        let retry = Retry {
            peer,
            g_lock: gen,
        };
        match (verdict, at) {
            (Verdict::Retry, Some(i)) => self.pending_instantlocks[i].retry = Some(retry),
            (Verdict::Retry, None) => self.queue_pending(PendingInstantLock::new(
                instantlock.clone(),
                Instant::now(),
                Some(retry),
            )),
            (_, Some(i)) => {
                self.pending_instantlocks.remove(i);
            }
            (_, None) => {}
        }
        self.progress.update_pending(self.pending_instantlocks.len());
        let validated = verdict == Verdict::Verified;
        match verdict {
            Verdict::Verified | Verdict::Retry => {
                if validated {
                    self.progress.add_valid(1);
                }
                match self.instantlocks.get_mut(&txid) {
                    Some(entry) => entry.validated |= validated,
                    None => self.store_instantlock(
                        txid,
                        InstantLockEntry {
                            received_at: SystemTime::now(),
                            validated,
                        },
                    ),
                }
            }
            Verdict::Invalid | Verdict::Held | Verdict::Terminal => {
                self.progress.add_invalid(1);
                if self.instantlocks.get(&txid).is_some_and(|entry| !entry.validated) {
                    self.instantlocks.remove(&txid);
                }
            }
        }
        Ok(SyncEvent::InstantLockReceived {
            instant_lock: instantlock.clone(),
            validated,
        })
    }

    /// Waits until the owner's `gen` passes the least `g_lock` in the pending set, then sends each
    /// lock whose `g_lock` is below it again, one command each, and takes each one's outcome. The
    /// events of the locks that verified; none while no lock waits.
    pub(crate) async fn retry_locks(&mut self) -> SyncResult<Vec<SyncEvent>> {
        let LockSeam::Owner(o) = &mut self.seam else {
            return Ok(vec![]);
        };
        let Some(least) =
            self.pending_instantlocks.iter().filter_map(|p| p.retry).map(|r| r.g_lock).min()
        else {
            return Ok(vec![]);
        };
        let gen = o.wake(least).await?;
        let due: Vec<(InstantLock, Retry)> = self
            .pending_instantlocks
            .iter()
            .filter_map(|p| Some((p.instant_lock.clone(), p.retry.filter(|r| r.due(gen))?)))
            .collect();
        let mut events = Vec::new();
        for (lock, retry) in due {
            let is = isdlock_to_base(&lock)
                .map_err(|e| SyncError::Validation(format!("a held InstantLock: {e}")))?;
            let LockSeam::Owner(o) = &self.seam else {
                break;
            };
            let (r, g) = o.islock(is, retry.peer).await?;
            let event = self.on_islock(&lock, retry.peer, r, g)?;
            if matches!(
                event,
                SyncEvent::InstantLockReceived {
                    validated: true,
                    ..
                }
            ) {
                events.push(event);
            }
        }
        Ok(events)
    }
}
