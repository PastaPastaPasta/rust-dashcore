//! Quorum proof chain wire format (`DASHNC02`), `ProofMerklePath` and `ProofTransaction`.

mod codec;
mod path;

#[cfg(test)]
mod codec_tests;
#[cfg(test)]
mod path_tests;

use std::fmt;

use dash_pkc::bls::BlsEagerSig;

pub use path::{ProofMerklePath, ProofTransaction};

// Core: v24.0.7 src/llmq/quorumproofdata.h:12-14
pub const MAX_PROOF_BYTES: usize = 1024 * 1024;
pub const MAX_PROOF_CERTIFICATES: usize = 4096;
pub const MAX_PROOF_HEADERS: usize = 4096;

// Core: v24.0.7 src/llmq/quorumproofs.cpp:63-66; src/streams.h:287; src/bls/bls.h:196
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofError(&'static str);

impl fmt::Display for ProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProofError {}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:63-66
fn require(condition: bool, message: &'static str) -> Result<(), ProofError> {
    condition.then_some(()).ok_or(ProofError(message))
}

// Core: v24.0.7 src/primitives/block.h:24-68 CBlockHeader (80 bytes)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofHeader(pub [u8; 80]);

impl ProofHeader {
    pub fn hash_prev_block(&self) -> [u8; 32] {
        std::array::from_fn(|i| self.0[4 + i])
    }

    pub fn hash_merkle_root(&self) -> [u8; 32] {
        std::array::from_fn(|i| self.0[36 + i])
    }
}

// Core: v24.0.7 src/llmq/quorumproofs.h:20-30
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProofState {
    pub network: u8,
    pub height: u32,
    pub block_hash: [u8; 32],
    pub masternode_root: [u8; 32],
    pub quorum_root: [u8; 32],
}

// Core: v24.0.7 src/llmq/quorumproofs.h:31-36
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofCertificate {
    pub height: u32,
    pub header: ProofHeader,
    pub signature: BlsEagerSig,
}

// Core: v24.0.7 src/llmq/quorumproofs.h:37-41
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofLink {
    pub certificate: ProofCertificate,
    pub mining: ProofTransaction,
    pub ancestors: Vec<ProofHeader>,
}

// Core: v24.0.7 src/llmq/quorumproofs.h:42-52
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumProofChain {
    pub anchor: ProofState,
    pub seed: Vec<u8>,
    pub seed_path: ProofMerklePath,
    pub links: Vec<ProofLink>,
    pub target: ProofCertificate,
    pub coinbase: ProofTransaction,
}
