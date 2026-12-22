use dash_consensus::hash::sha256d;
use dash_params::LlmqType;

use super::{
    MAX_PROOF_CERTIFICATES, MAX_PROOF_HEADERS, ProofError, ProofState, QuorumProofChain, coinbase,
    parse_commitment, parse_mining_payload, require,
};

impl QuorumProofChain {
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:382-418
    pub fn verify(&self, trusted: &ProofState) -> Result<ProofState, ProofError> {
        let min_height = if self.anchor.network == 0 {
            1_987_776
        } else {
            905_100
        };
        require(
            self.anchor == *trusted
                && self.anchor.height >= min_height
                && self.anchor.height <= i32::MAX as u32
                && self.anchor.block_hash != [0; 32]
                && self.anchor.quorum_root != [0; 32],
            "untrusted snapshot",
        )?;
        // Core: v24.0.7 src/llmq/quorumproofs.cpp:388
        require(self.anchor.network <= 1, "unsupported proof network")?;
        let kind = if self.anchor.network == 0 {
            LlmqType::Llmq400_60
        } else {
            LlmqType::Llmq50_60
        };
        let mut signer = parse_commitment(&self.seed, kind)?;
        require(
            self.seed_path.verify(sha256d(&self.seed), self.anchor.quorum_root),
            "seed membership",
        )?;
        require(self.links.len() < MAX_PROOF_CERTIFICATES, "certificate limit")?;
        let mut height = self.anchor.height;
        let mut remaining = MAX_PROOF_HEADERS;
        for link in &self.links {
            require(link.certificate.verify(&signer, height, kind), "ChainLock signature/height")?;
            require(
                link.ancestors.len() <= remaining
                    && (link.ancestors.len() as u64) < u64::from(link.certificate.height),
                "ancestor budget/height",
            )?;
            remaining -= link.ancestors.len();
            let mut descendant = &link.certificate.header;
            for ancestor in link.ancestors.iter().rev() {
                require(descendant.hash_prev_block() == ancestor.hash(), "ancestor continuity")?;
                descendant = ancestor;
            }
            require(
                link.mining.path.index != 0 && link.mining.verify(descendant),
                "mining inclusion",
            )?;
            let mining = parse_mining_payload(&link.mining.transaction)?;
            require(mining.envelope_ok, "quorum transaction envelope")?;
            require(
                mining.payload_ok
                    && mining.version == 1
                    && u64::from(mining.height)
                        == u64::from(link.certificate.height) - link.ancestors.len() as u64,
                "quorum mining height",
            )?;
            let next = parse_commitment(&mining.commitment, kind)?;
            require(next.quorum_hash() != signer.quorum_hash(), "redundant signer")?;
            signer = next;
            height = link.certificate.height;
        }
        require(self.target.verify(&signer, height, kind), "final ChainLock signature/height")?;
        let cb = coinbase(&self.coinbase, &self.target)?;
        Ok(ProofState {
            network: self.anchor.network,
            height: self.target.height,
            block_hash: self.target.header.hash(),
            masternode_root: cb.merkle_root_mn_list,
            quorum_root: cb.merkle_root_quorums,
        })
    }
}
