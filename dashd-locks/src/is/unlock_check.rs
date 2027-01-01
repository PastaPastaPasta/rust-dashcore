//! The InstantSend signer's question about an asset unlock: may it be locked now? The answer
//! needs the mempool and V together, so it is one turn of V.

use std::sync::Arc;

use dash_consensus::Tx;
use dashd_chainstate::chain::reply::reply;
use dashd_chainstate::chain::{AdmissionFault, ChainCommand, ChainHandle, Fatal};
use dashd_mempool::accept::unlock_lock::{check_can_lock_asset_unlock, unlock_index};
use dashd_mempool::api::MempoolHandle;

pub use dashd_mempool::accept::unlock_lock::UnlockLock;

/// Why an asset unlock's check has no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnlockFault {
    /// V has stopped or is stopping.
    Stopped,
    /// Core's exception, which nothing on the signer's threads catches.
    Uncaught(String),
}

/// `CheckCanLockAssetUnlock`, less its log line.
pub trait IsUnlockCheck: Send + Sync {
    /// Whether `tx`, a platform transfer, may be locked. It may wait for V, so it is never called
    /// on a thread with the no-wait mark, nor under a lock V takes.
    ///
    /// # Errors
    ///
    /// See [`UnlockFault`].
    // Core: v24.0.7 src/instantsend/signing.cpp:212-263
    fn check(&self, tx: &Tx) -> Result<UnlockLock, UnlockFault>;
}

/// [`IsUnlockCheck`] over the node's V and mempool. Without a mempool no asset unlock is in one.
pub struct ChainUnlockCheck {
    pub chain: ChainHandle,
    pub pool: Option<Arc<dyn MempoolHandle>>,
}

/// The signer's answer: a masternode list this node does not have refuses the lock, as a rejected
/// transaction does. A fatal fault is V's.
// Core: v24.1.0-rc.3 src/instantsend/signing.cpp:236-246
fn answer_of(
    checked: Result<UnlockLock, AdmissionFault>,
) -> Result<Result<UnlockLock, UnlockFault>, Fatal> {
    match checked {
        Ok(checked) => Ok(Ok(checked)),
        Err(AdmissionFault::LocalState(e)) => Ok(Ok(UnlockLock::Refused(e))),
        Err(AdmissionFault::Unavailable(e) | AdmissionFault::DbError(e)) => {
            Ok(Err(UnlockFault::Uncaught(e)))
        }
        Err(AdmissionFault::Fatal(fatal)) => Err(fatal),
    }
}

impl IsUnlockCheck for ChainUnlockCheck {
    fn check(&self, tx: &Tx) -> Result<UnlockLock, UnlockFault> {
        if let Err(refused) = unlock_index(tx) {
            return Ok(refused);
        }
        let Some(pool) = self.pool.clone() else {
            return Ok(UnlockLock::Refused("not in mempool".to_owned()));
        };
        let tx = Tx::new(tx.raw().clone());
        let (send, answer) = reply();
        let sent = self.chain.send(ChainCommand::MempoolRead(Box::new(move |turn| {
            send.send(answer_of(check_can_lock_asset_unlock(&*pool, turn, &tx))?);
            Ok(())
        })));
        if sent.is_err() {
            return Err(UnlockFault::Stopped);
        }
        answer.recv().unwrap_or(Err(UnlockFault::Stopped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_list_refuses_the_lock() {
        let what = || "no answer".to_owned();
        let answer = |fault| answer_of(Err(fault));
        assert_eq!(answer_of(Ok(UnlockLock::Lockable)), Ok(Ok(UnlockLock::Lockable)));
        assert_eq!(answer(AdmissionFault::LocalState(what())), Ok(Ok(UnlockLock::Refused(what()))));
        for fault in [AdmissionFault::Unavailable(what()), AdmissionFault::DbError(what())] {
            assert_eq!(answer(fault), Ok(Err(UnlockFault::Uncaught(what()))));
        }
        let fatal = Fatal::new("planted");
        assert_eq!(answer(AdmissionFault::Fatal(fatal.clone())), Err(fatal));
    }
}
