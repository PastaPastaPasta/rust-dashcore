//! `VerifyEvoSnapshotCbTx` (O9b S6b-0): a snapshot's content checked against its base block's CbTx.

use dash_evo::cbtx::{CBTX_VERSION_CLSIG_AND_BALANCE, CBTX_VERSION_MERKLE_ROOT_QUORUMS};
use dash_evo::sml::merkle_root_quorums_from_hashes;
use dash_primitives::CoinbaseCommitment;
use dash_types::Numeric as _;

use super::EvoSnapshot;
use crate::blockprocessor::commitment_hash;
use crate::codec::{CodecError, NetInfoValidity};
use crate::sml::merkle_root_mn_list_full;

impl EvoSnapshot {
    /// `VerifyEvoSnapshotCbTx`: [`EvoSnapshot::validate`] (not in canonical mode), then the base
    /// block's CbTx against the content, refusing at the first mismatch with Core's text: the
    /// height is the list's; `merkleRootMNList` is the list's simplified-list root; from version
    /// 2, `merkleRootQuorums` is the root of the active commitments' hashes, byte-sorted; from
    /// version 3, the credit-pool balance is the pool's `locked`. A mutated tree is a mismatch,
    /// as in Core.
    ///
    /// A CbTx field its version lacks reads as Core's default, zero.
    // Core: evo/snapshot.cpp:415 VerifyEvoSnapshotCbTx
    pub fn verify_cbtx(
        &self,
        cbtx: &CoinbaseCommitment,
        net: &dyn NetInfoValidity,
    ) -> Result<(), CodecError> {
        self.validate(false, net)?;
        if cbtx.height().to_u32().cast_signed() != self.mn_list.height() {
            return Err(CodecError::new("evo snapshot coinbase height mismatch"));
        }
        // `mn_list.to_sml()->CalcMerkleRoot(&mutated)`; only a mutated tree is an error here.
        if merkle_root_mn_list_full(&self.mn_list).ok() != Some(cbtx.merkle_root_mn_list()) {
            return Err(CodecError::new("evo snapshot masternode merkle root mismatch"));
        }
        if cbtx.version().to_base() >= CBTX_VERSION_MERKLE_ROOT_QUORUMS {
            let hashes = self
                .quorums
                .iter()
                .flat_map(|data| &data.active_commitments)
                .map(|entry| commitment_hash(&entry.commitment))
                .collect();
            if merkle_root_quorums_from_hashes(hashes).ok()
                != Some(cbtx.merkle_root_quorums().unwrap_or_default())
            {
                return Err(CodecError::new("evo snapshot quorum merkle root mismatch"));
            }
        }
        if cbtx.version().to_base() >= CBTX_VERSION_CLSIG_AND_BALANCE
            && self.credit_pool.locked != cbtx.credit_pool_balance().unwrap_or(0)
        {
            return Err(CodecError::new("evo snapshot credit pool balance mismatch"));
        }
        Ok(())
    }
}
