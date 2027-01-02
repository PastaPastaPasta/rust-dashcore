use std::sync::Arc;

use dash_clock::Clock;
use dash_evo::bls::BlsCtx;
use dash_num::Hash256;
use dash_p2p_core::{ClSig, InvType, Inventory};
use dash_types::Numeric;
use dashd_p2p::processing::chainlock_seen::{SeenChainLocksCleanup, SeenChainLocksMap};
use dashd_p2p::processing::registry::MessageProcessingResult;
use dashd_p2p::processing::seams::ChainLocks;

pub use self::traits::{
    ChainLockSig, ClChain, ClRelay, ClSigsSnapshot, ClVerdict, ClVerify, Stopped,
};

pub mod coinbase;
#[cfg(test)]
mod fakes;
pub mod first_seen;
pub mod reads;
pub mod seen;
pub mod signer;
pub mod traits;

/// Core's `ChainlockHandler`. Its threads share it unlocked: only the seen set has a lock, which is
/// free while [`Self::process`] waits for V, and V checks the height again when it records.
pub struct ChainLockHandler<C: ClChain, V: ClVerify> {
    chain: C,
    verify: V,
    seen: SeenChainLocksMap,
    enabled: Box<dyn Fn() -> bool + Send + Sync>,
}

impl<C: ClChain, V: ClVerify> ChainLockHandler<C, V> {
    pub fn new(
        chain: C,
        verify: V,
        clock: Arc<dyn Clock>,
        enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            chain,
            verify,
            seen: SeenChainLocksMap::new(clock),
            enabled: Box::new(enabled),
        }
    }

    pub fn cleanup(&self) -> SeenChainLocksCleanup {
        self.seen.cleanup()
    }

    pub fn seen_len(&self) -> usize {
        self.seen.len()
    }

    pub fn verifier(&self) -> &V {
        &self.verify
    }

    /// The coinbase route's entry: the caller reads the signature at processing time and uses no
    /// peer (`from = -1`); the result goes to `relay`, as Core's `PostProcessMessage(.., -1)`.
    // Core: net_processing.cpp:2167-2169 at v24.0.0
    pub fn process_external(&self, sig: Arc<ChainLockSig>, hash: &[u8; 32], relay: &impl ClRelay) {
        let _ = self.try_process_external(sig, hash, relay);
    }

    /// [`Self::process_external`], with `Err(Stopped)` when `intake`, `verify` or `record` found
    /// V stopped: the lock was then not processed to its end, and `relay` heard nothing.
    pub fn try_process_external(
        &self,
        sig: Arc<ChainLockSig>,
        hash: &[u8; 32],
        relay: &impl ClRelay,
    ) -> Result<(), Stopped> {
        relay.post(self.process(-1, sig, hash)?);
        Ok(())
    }

    /// `ProcessNewChainLock` for the peer `from`, or -1 for none; `Err(Stopped)` as in
    /// [`Self::try_process_external`].
    // Core: chainlock/handler.cpp:133-183 ProcessNewChainLock at v24.0.0
    pub fn process(
        &self,
        from: i64,
        sig: Arc<ChainLockSig>,
        hash: &[u8; 32],
    ) -> Result<MessageProcessingResult, Stopped> {
        let best_height = self.chain.intake()?;
        if !self.seen.insert(*hash) || sig.height <= best_height {
            return Ok(MessageProcessingResult::default());
        }
        match self.verify.verify(&sig) {
            ClVerdict::Valid => {}
            ClVerdict::Stopped => return Err(Stopped),
            ClVerdict::Ahead => {
                // It says nothing about the lock or the peer: a later announcement is fetched.
                // Core: v24.1.0-rc.3 src/chainlock/handler.cpp:171-179
                tracing::debug!(
                    target: "chainlocks",
                    "ChainlockHandler::ProcessNewChainLock -- CLSIG (ChainLockSig(nHeight={}, \
                     blockHash={})) is ahead of our active chain, peer={from}",
                    sig.height,
                    sig.block_hash,
                );
                self.seen.remove(hash);
                return Ok(MessageProcessingResult::default());
            }
            ClVerdict::Unavailable(error) => {
                // Nothing was checked: the lock may come again.
                self.seen.remove(hash);
                tracing::warn!(target: "chainlocks", %error, from, "ChainLock verification unavailable");
                return Ok(MessageProcessingResult::default());
            }
            ClVerdict::Corrupt(error) => {
                self.chain.abort_node(error);
                return Ok(MessageProcessingResult::default());
            }
            verdict @ (ClVerdict::NoQuorum | ClVerdict::Invalid) => {
                // Core: v24.1.0-rc.3 src/chainlock/handler.cpp:180-188
                tracing::debug!(
                    target: "chainlocks",
                    "ChainlockHandler::ProcessNewChainLock -- invalid CLSIG \
                     (ChainLockSig(nHeight={}, blockHash={})), status={} peer={from}",
                    sig.height,
                    sig.block_hash,
                    i32::from(verdict == ClVerdict::Invalid),
                );
                return Ok(if from == -1 {
                    MessageProcessingResult::default()
                } else {
                    MessageProcessingResult::misbehaving(10, "")
                });
            }
        }
        static SWITCH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        static WIRE: std::sync::OnceLock<ClSig> = std::sync::OnceLock::new();
        let switch = SWITCH.get_or_init(|| std::env::var_os("LAT_SWITCH").map(Into::into));
        let wire = WIRE.get_or_init(|| sig.to_wire(BlsCtx::BASIC));
        if switch.as_ref().is_some_and(|off| off.exists()) {
            for _ in 0..2 {
                let again = ChainLockSig::from_wire(std::hint::black_box(wire), BlsCtx::BASIC);
                assert!(std::hint::black_box(again).is_ok_and(|sig| sig.sig.is_valid()));
            }
        }
        Ok(if self.chain.record(sig, hash, from)? {
            MessageProcessingResult::relay(Inventory::new(
                InvType::ClSig,
                Hash256::from_lendian(*hash),
            ))
        } else {
            MessageProcessingResult::default()
        })
    }
}

impl<C: ClChain, V: ClVerify> ChainLocks for ChainLockHandler<C, V> {
    fn is_enabled(&self) -> bool {
        (self.enabled)()
    }

    // Core: chainlock/handler.cpp:76 AlreadyHave at v24.0.0
    fn already_have(&self, hash: &[u8; 32]) -> bool {
        self.seen.contains(hash) || self.chain.reads().best_hash == *hash
    }

    // Core: chainlock/handler.cpp:133 ProcessNewChainLock at v24.0.0
    fn process_new_chainlock(
        &mut self,
        from: i64,
        sig: Arc<ChainLockSig>,
        hash: &[u8; 32],
    ) -> MessageProcessingResult {
        self.process(from, sig, hash).unwrap_or_default()
    }

    fn chainlock_by_hash(&self, hash: &[u8; 32], write: BlsCtx) -> Option<ClSig> {
        self.chain.reads().by_hash(hash, write)
    }

    fn best_chainlock(&self, write: BlsCtx) -> Option<ClSig> {
        self.chain.reads().best.as_ref().map(|sig| sig.to_wire(write))
    }
}
