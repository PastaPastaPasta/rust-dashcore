//! The BLS scheme context (A1 §1.4.1 and R4; DEC-24 D2; DEC-71).
//!
//! No scheme is kept for the process, as in Core since dashpay/dash#8145 (v24.1). A value is
//! written, read and signed under the basic scheme unless one of these rules says otherwise:
//!
//! | Value | Scheme |
//! |---|---|
//! | the quorum commitments of block `h` | [`bls_ctx_for_block`]`(params, h)`: legacy iff `h < V19Height` (`BLSSchemeAfter(pindex->pprev)`, `llmq/blockprocessor.cpp` v24.1.0:252) |
//! | the operator signature of a special transaction | [`bls_ctx_after`] of the block's parent, or of the tip for the mempool and a template (`SpecialTxRules::bls_scheme`, `validation.cpp` v24.1.0:7876) |
//! | an operator key in a payload, a list state or an SML entry; a commitment's own fields | by the record's version (`BlsSchemeSource`) |
//! | a lock given to `verifychainlock` or `verifyislock` | by its block, else basic and then legacy (`rpc/quorums.cpp` v24.1.0:1260-1266) |
//!
//! So a ChainLock, an InstantSend lock, a signature share, a recovered signature, an asset
//! unlock's `quorumSig`, an MnHF signal's `sig`, a DKG message, MNAUTH, a CbTx's
//! `bestCLSignature` and every RPC field without a rule above are basic at every height. No DKG
//! session starts at a base V19 is not active after.
//!
//! The library functions still take a [`BlsCtx`] where v24.0 took its process-wide flag: the
//! recorded chains and messages from before V19 are read with them. A lock message's signature
//! takes it more than once, so the `locks` functions take the reads as named fields
//! (`locks::LockSchemes`, `locks::IslockSchemes`, `locks::ClsigHashSchemes`; LQ3a D26). The node
//! passes [`BlsCtx::BASIC`] to all of them.
//!
//! **Where the context is applied (DEC-71).** A BLS field's *decode* never reads the
//! context: version-sourced and always-basic fields decode under their own scheme, and the
//! others (the CbTx `bestCLSignature`, the asset-unlock `quorumSig`) decode
//! scheme-free, because Core's reject verdict does not depend on the scheme. The scheme is
//! resolved **at use**: verification, re-serialization for a hash, the commitment hash's public
//! key bytes. Every function that uses such a value takes the `BlsCtx` of its call site, e.g.
//! [`crate::ctx::EvoCtx::bls`] inside block processing.

use dash_consensus::BlockId;
use dash_consensus::ctx::{Deployment, DeploymentView};
use dash_params::BuriedDeployment;

pub use dash_consensus::ctx::bls_ctx_for_block;
pub use dash_pkc::bls::{BlsCtx, BlsSchemeKind, BlsSchemeSource};

/// `BLSSchemeAfter(block)`, the scheme in force for the block after `block`: legacy iff V19 is not
/// active after it. `None` is genesis's null `pindexPrev`.
// Core: deploymentstatus.h v24.1.0:35-39
pub fn bls_ctx_after(deployments: &dyn DeploymentView, block: Option<BlockId>) -> BlsCtx {
    let v19 = Deployment::Buried(BuriedDeployment::V19);
    BlsCtx::from_legacy(!deployments.active_after(block, v19))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V19 active from height 10.
    struct V19At10;

    impl DeploymentView for V19At10 {
        fn active_after(&self, prev: Option<BlockId>, _: Deployment) -> bool {
            prev.is_some_and(|BlockId(h)| h + 1 >= 10)
        }

        fn active_at(&self, BlockId(h): BlockId, _: Deployment) -> bool {
            h >= 10
        }
    }

    #[test]
    fn the_tip_context_switches_after_the_block_before_v19() {
        // Block 9 is processed under legacy (`bls_ctx_for_block`), and once it is the tip the
        // flag is basic, because V19 is active after it.
        assert!(bls_ctx_after(&V19At10, None).is_legacy());
        assert!(bls_ctx_after(&V19At10, Some(BlockId(8))).is_legacy());
        assert!(!bls_ctx_after(&V19At10, Some(BlockId(9))).is_legacy());
        assert!(!bls_ctx_after(&V19At10, Some(BlockId(10))).is_legacy());
    }
}
