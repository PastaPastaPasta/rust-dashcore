//! The lock managers' verifier seam (SB15 §2.8): the old engine, the masternode owner, no engine,
//! or nothing before Established. The old engine is the running client's; tests select the rest.

use std::net::SocketAddr;
use std::sync::Arc;

use dash_evo::locks::LockReject;
use dash_mnlist::{LockOutcome, VerifiedChainLock, VerifiedIsLock};
use dash_p2p_core::{ClSig, IsdLock};
use tokio::sync::{mpsc, oneshot, watch};

use super::driver::MnProbe;
use crate::client::mn_status::{MnCommand, MnHandle, MnStatus};
use crate::error::{SyncError, SyncResult};

/// How a lock manager verifies its locks. `O` is what its owner path holds.
pub(crate) enum LockSeam<O> {
    /// The old engine, through the manager's own checks.
    Engine,
    /// No engine, with masternode sync off: each lock reads `NoQuorum`.
    NoEngine(Arc<MnProbe>),
    /// Before Established: each lock is counted and dropped.
    Dropping(Arc<MnProbe>),
    /// The masternode owner, one command per lock.
    Owner(O),
}

/// What a manager does with a lock check's outcome (§2.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Verified,
    /// A signature its quorum's key rejects: terminal.
    Invalid,
    /// No verdict yet (`QuorumUnavailable`, `BlsUnsupported`, `UnknownCycle`): the retry set's.
    Retry,
    /// Held by the engine until headers reach it.
    Held,
    /// Any other outcome: terminal, with no penalty.
    Terminal,
}

/// The verdict on `r`; `Stopped` is the fail-stop.
pub(crate) fn verdict<T>(r: &Result<T, LockOutcome>) -> SyncResult<Verdict> {
    Ok(match r {
        Ok(_) => Verdict::Verified,
        Err(LockOutcome::Rejected(LockReject::InvalidSignature)) => Verdict::Invalid,
        Err(
            LockOutcome::Rejected(LockReject::QuorumUnavailable | LockReject::UnknownCycle)
            | LockOutcome::BlsUnsupported,
        ) => Verdict::Retry,
        Err(LockOutcome::Pending) => Verdict::Held,
        Err(LockOutcome::Stopped(e)) => {
            return Err(SyncError::MasternodeSyncFailed(format!("a lock check stopped: {e}")))
        }
        Err(_) => Verdict::Terminal,
    })
}

/// What a no-engine check answers.
pub(crate) fn no_quorum<T>() -> (Result<T, LockOutcome>, u64) {
    (Err(LockOutcome::Rejected(LockReject::NoQuorum)), 0)
}

/// A lock in a retry set: its peer, and `g_lock`, the `gen` on the reply to its last check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Retry {
    pub(crate) peer: SocketAddr,
    pub(crate) g_lock: u64,
}

impl Retry {
    /// Whether it is re-sent at `gen`: once per `gen` value past its own.
    pub(crate) fn due(&self, gen: u64) -> bool {
        self.g_lock < gen
    }
}

/// The owner's side of the seam: its commands, and its status, cloned before the first command.
pub(crate) struct OwnerSeam {
    cmd: mpsc::Sender<MnCommand>,
    status: watch::Receiver<MnStatus>,
    pub(crate) probe: Arc<MnProbe>,
}

impl OwnerSeam {
    pub(crate) fn new(handle: &MnHandle, probe: Arc<MnProbe>) -> Self {
        Self {
            cmd: handle.cmd.clone(),
            status: handle.status.clone(),
            probe,
        }
    }

    pub(crate) async fn chainlock(
        &self,
        cl: ClSig,
        peer: SocketAddr,
    ) -> SyncResult<(Result<VerifiedChainLock, LockOutcome>, u64)> {
        self.probe.lock_check(true);
        let (reply, answer) = oneshot::channel();
        self.cmd
            .send(MnCommand::VerifyChainLock {
                cl,
                peer,
                reply,
            })
            .await
            .map_err(|_| owner_stopped())?;
        #[cfg(test)]
        self.probe.retry_reply.pass().await;
        answer.await.map_err(|_| owner_stopped())
    }

    pub(crate) async fn clear_chainlock(&self, cl: ClSig) -> SyncResult<(bool, u64)> {
        self.ask(|reply| MnCommand::ClearPendingChainLock {
            cl,
            reply,
        })
        .await
    }

    pub(crate) async fn islock(
        &self,
        is: IsdLock,
        peer: SocketAddr,
    ) -> SyncResult<(Result<VerifiedIsLock, LockOutcome>, u64)> {
        self.probe.lock_check(false);
        self.ask(|reply| MnCommand::VerifyIsLock {
            is,
            peer,
            reply,
        })
        .await
    }

    async fn ask<T>(&self, cmd: impl FnOnce(oneshot::Sender<T>) -> MnCommand) -> SyncResult<T> {
        let (reply, answer) = oneshot::channel();
        self.cmd.send(cmd(reply)).await.map_err(|_| owner_stopped())?;
        answer.await.map_err(|_| owner_stopped())
    }

    /// Waits until the owner's `gen` is past `g` and returns it. The latest status is read first,
    /// so a publication since the reply that carried `g` is not missed.
    pub(crate) async fn wake(&mut self, g: u64) -> SyncResult<u64> {
        let status = self.status.wait_for(|s| s.gen > g || s.stopped).await;
        match status.map(|s| (!s.stopped).then_some(s.gen)) {
            Ok(Some(gen)) => Ok(gen),
            _ => Err(owner_stopped()),
        }
    }
}

fn owner_stopped() -> SyncError {
    SyncError::MasternodeSyncFailed("the masternode owner stopped".into())
}
