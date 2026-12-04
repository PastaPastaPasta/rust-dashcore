//! ChainLocks through the verifier seam (SB15 §2.8): `VerifyChainLock { cl, peer }`, its outcome
//! table with the held mark's rows, and the retry set on each lock's own generation.

use std::net::SocketAddr;
use std::sync::Arc;

use dash_chain::{ChainLockRef, ClOutcome};
use dash_mnlist::{LockOutcome, VerifiedChainLock};
use dash_p2p_core::ClSig;
use dashcore::ephemerealdata::chain_lock::ChainLock;

use super::ChainLockManager;
use crate::bridge::messages::{clsig_from_base, clsig_to_base};
use crate::client::chain::{
    no_quorum, report_mn_misbehaviour, verdict, ClReply, HeaderHandle, LockSeam, MnMisbehaviour,
    OwnerSeam, PendingVerified, Retry, Verdict,
};
use crate::error::{SyncError, SyncResult};
use crate::network::NetworkManager;
use crate::storage::{BlockHeaderStorage, MetadataStorage};
use crate::sync::SyncEvent;

/// The CL manager's owner path.
pub(crate) struct ClOwner {
    pub(crate) seam: OwnerSeam,
    /// Step 7.
    headers: HeaderHandle,
    /// The choke point's network.
    network: Arc<dyn NetworkManager>,
    /// The newest unverified lock above the best verified one, until a newer lock verifies.
    pub(crate) retry: Option<(ChainLock, Retry)>,
    /// The height of the best lock verified.
    best: Option<i32>,
    /// The last lock whose terminal or `Ok` outcome was acted on.
    acted: Option<ChainLock>,
}

/// The path a lock check came by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    Peer,
    /// The held mark's check on a tip change.
    Ready,
    Retry,
}

impl ClOwner {
    pub(crate) fn new(
        seam: OwnerSeam,
        headers: HeaderHandle,
        network: Arc<dyn NetworkManager>,
    ) -> Self {
        Self {
            seam,
            headers,
            network,
            retry: None,
            best: None,
            acted: None,
        }
    }

    /// Admits `lock` on its check's `gen`: it is the entry when it is the entry already, or
    /// newer than it, and above the best verified lock.
    fn admit(&mut self, lock: &ChainLock, peer: SocketAddr, g_lock: u64) {
        let height = lock.block_height;
        let newest = self
            .retry
            .as_ref()
            .is_none_or(|(entry, _)| entry == lock || entry.block_height < height);
        if newest && self.best.is_none_or(|best| i64::from(best) < i64::from(height)) {
            self.retry = Some((
                lock.clone(),
                Retry {
                    peer,
                    g_lock,
                },
            ));
        }
    }

    /// Step 7 for `v`, attributed to `peer`.
    async fn step7(&self, v: &VerifiedChainLock, peer: Option<SocketAddr>) -> SyncResult<ClReply> {
        let height = u32::try_from(v.height)
            .map_err(|_| SyncError::Validation(format!("a ChainLock at {}", v.height)))?;
        self.seam.probe.step7(height, peer);
        self.headers
            .apply_chainlock(ChainLockRef {
                height,
                hash: v.block_hash,
            })
            .await
            .map_err(|e| SyncError::InvalidState(format!("step 7: {e}")))
    }
}

impl<H: BlockHeaderStorage, M: MetadataStorage> ChainLockManager<H, M> {
    /// A `clsig` from `peer` through the seam.
    pub(super) async fn chainlock_by_seam(
        &mut self,
        chainlock: &ChainLock,
        peer: SocketAddr,
    ) -> SyncResult<Vec<SyncEvent>> {
        match &self.seam {
            LockSeam::Engine => return self.process_chainlock(chainlock).await,
            LockSeam::Dropping(probe) => {
                probe.lock_dropped();
                return Ok(vec![]);
            }
            LockSeam::NoEngine(probe) => probe.no_engine(),
            LockSeam::Owner(_) => {}
        }
        if !self.chainlocks_enabled() {
            return Ok(vec![]);
        }
        let (r, gen) = match &self.seam {
            LockSeam::Owner(o) => match clsig_to_base(chainlock) {
                Ok(cl) => o.seam.chainlock(cl, peer).await?,
                Err(e) => {
                    tracing::warn!("a ChainLock from {peer} does not bridge: {e}");
                    return Ok(vec![]);
                }
            },
            _ => no_quorum(),
        };
        Ok(vec![self.on_chainlock(chainlock, Some(peer), r, gen).await?])
    }

    /// A ready lock checked by the owner on the tip change's pin.
    pub(crate) async fn pending_verified(
        &mut self,
        checked: PendingVerified,
    ) -> SyncResult<SyncEvent> {
        let cl = clsig_from_base(&checked.cl)
            .map_err(|e| SyncError::Validation(format!("a held ChainLock: {e}")))?;
        self.check(&cl, checked.peer, checked.outcome, checked.gen, Via::Ready).await
    }

    /// A peer's lock check's outcome (§2.8): `Ok` runs step 7 attributed to `peer`, then
    /// `ClearPendingChainLock`, and the lock reads validated only when step 7 moved the floor; an
    /// invalid signature is reported to the choke point when there is a peer; `QuorumUnavailable`
    /// and `BlsUnsupported` with a peer go to the retry set; `Pending` refreshes a matching retry
    /// entry's `g_lock`; any other outcome is terminal.
    pub(crate) async fn on_chainlock(
        &mut self,
        chainlock: &ChainLock,
        peer: Option<SocketAddr>,
        r: Result<VerifiedChainLock, LockOutcome>,
        gen: u64,
    ) -> SyncResult<SyncEvent> {
        self.check(chainlock, peer, r, gen, Via::Peer).await
    }

    /// `on_chainlock`'s rows, but a ready check's or a retry's terminal or `Ok` outcome for the
    /// lock last acted on is acted on once: no second report or count, and `Ok` only clears. The
    /// held mark follows owner patch Q1, so its `BlsUnsupported` is not admitted to the retry set.
    async fn check(
        &mut self,
        chainlock: &ChainLock,
        peer: Option<SocketAddr>,
        r: Result<VerifiedChainLock, LockOutcome>,
        gen: u64,
        via: Via,
    ) -> SyncResult<SyncEvent> {
        let verdict = verdict(&r)?;
        let height = chainlock.block_height;
        let mut floor = false;
        let mut repeat = false;
        if let LockSeam::Owner(o) = &mut self.seam {
            let leaves = |entry: &ChainLock| match verdict {
                Verdict::Verified => entry.block_height <= height,
                Verdict::Invalid | Verdict::Terminal => entry == chainlock,
                Verdict::Retry | Verdict::Held => false,
            };
            if o.retry.as_ref().is_some_and(|(entry, _)| leaves(entry)) {
                o.retry = None;
            }
            let acts = matches!(verdict, Verdict::Verified | Verdict::Invalid | Verdict::Terminal);
            repeat = acts && via != Via::Peer && o.acted.as_ref() == Some(chainlock);
            let held_bls = via == Via::Ready && matches!(r, Err(LockOutcome::BlsUnsupported));
            match (verdict, &r, peer) {
                (Verdict::Verified, Ok(v), _) => {
                    o.best = o.best.max(Some(v.height));
                    if !repeat {
                        let reply = o.step7(v, peer).await?;
                        #[cfg(any(test, feature = "test-utils"))]
                        {
                            use crate::client::chain::crash_at::{reach, CrashPoint};
                            o.seam.probe.step7_reply.pass().await;
                            o.seam.probe.step7_outcomes.lock().push(reply.outcome.clone());
                            reach(CrashPoint::PendingClAfterStep7);
                        }
                        floor = matches!(reply.outcome, ClOutcome::Floor { .. });
                    }
                    let cl = clsig_to_base(chainlock)
                        .map_err(|e| SyncError::Validation(e.to_string()))?;
                    let (_cleared, _) = o.seam.clear_chainlock(cl).await?;
                    #[cfg(any(test, feature = "test-utils"))]
                    o.seam.probe.cleared.lock().push(_cleared);
                }
                (Verdict::Invalid, _, Some(peer)) if !repeat => {
                    let reported = report_mn_misbehaviour(
                        &*o.network,
                        peer,
                        MnMisbehaviour::ChainLockSignature,
                    )
                    .await;
                    o.seam.probe.reported(peer, reported);
                }
                (Verdict::Retry, _, Some(peer)) if !held_bls => o.admit(chainlock, peer, gen),
                (Verdict::Held, _, _) => {
                    if let Some((_, entry)) = o.retry.as_mut().filter(|(lock, _)| lock == chainlock)
                    {
                        entry.g_lock = gen;
                    }
                }
                _ => {}
            }
            if acts {
                o.acted = Some(chainlock.clone());
            }
        }
        match verdict {
            Verdict::Verified if floor => {
                self.progress.add_valid(1);
                self.progress.update_best_validated_height(height);
            }
            Verdict::Invalid | Verdict::Terminal if !repeat => self.progress.add_invalid(1),
            _ => {}
        }
        Ok(SyncEvent::ChainLockReceived {
            chain_lock: chainlock.clone(),
            validated: floor,
        })
    }

    /// Waits until the owner's `gen` passes the retry entry's `g_lock`, then sends it again, once,
    /// and takes its outcome. The event of a lock for which step 7 moved the floor; none while the
    /// set is empty.
    pub(crate) async fn retry_locks(&mut self) -> SyncResult<Vec<SyncEvent>> {
        let LockSeam::Owner(o) = &mut self.seam else {
            return Ok(vec![]);
        };
        let Some((lock, retry)) = o.retry.clone() else {
            return Ok(vec![]);
        };
        let gen = o.seam.wake(retry.g_lock).await?;
        if !retry.due(gen) {
            return Ok(vec![]);
        }
        let cl: ClSig = clsig_to_base(&lock)
            .map_err(|e| SyncError::Validation(format!("a held ChainLock: {e}")))?;
        let (r, g) = o.seam.chainlock(cl, retry.peer).await?;
        let event = self.check(&lock, Some(retry.peer), r, g, Via::Retry).await?;
        let verified = matches!(
            event,
            SyncEvent::ChainLockReceived {
                validated: true,
                ..
            }
        );
        Ok(verified.then_some(event).into_iter().collect())
    }
}
