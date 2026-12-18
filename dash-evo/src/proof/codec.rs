use dash_pkc::bls::{BlsEagerSig, BlsSchemeKind, BlsSchemeSource};

use super::*;

// Core: v24.0.7 src/llmq/quorumproofs.cpp:32; src/streams.h:287; src/bls/bls.h:196
const PROOF_MAGIC: [u8; 8] = *b"DASHNC02";
const END_OF_DATA: ProofError = ProofError("DataStream::read(): end of data: iostream error");
const MALLEABLE_BLS: ProofError = ProofError("malleable BLS object: iostream error");

// Core: v24.0.7 src/streams.h:280-290
fn take<'a>(buf: &mut &'a [u8], n: usize) -> Result<&'a [u8], ProofError> {
    let (head, tail) = buf.split_at_checked(n).ok_or(END_OF_DATA)?;
    *buf = tail;
    Ok(head)
}

fn read_array<const N: usize>(buf: &mut &[u8]) -> Result<[u8; N], ProofError> {
    let (head, tail) = buf.split_first_chunk::<N>().ok_or(END_OF_DATA)?;
    *buf = tail;
    Ok(*head)
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:68-73
fn write_blob(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ProofError> {
    require(bytes.len() <= MAX_PROOF_BYTES, "proof blob limit")?;
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:75-83
fn read_blob(buf: &mut &[u8], limit: usize) -> Result<Vec<u8>, ProofError> {
    let size = u32::from_le_bytes(read_array(buf)?) as usize;
    require(size <= limit && size <= buf.len(), "proof blob length")?;
    Ok(take(buf, size)?.to_vec())
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:85-90
fn write_path(out: &mut Vec<u8>, path: &ProofMerklePath) -> Result<(), ProofError> {
    require(path.siblings.len() <= 17, "proof path limit")?;
    out.extend_from_slice(&path.index.to_le_bytes());
    out.extend_from_slice(&path.count.to_le_bytes());
    out.push(path.siblings.len() as u8);
    path.siblings.iter().for_each(|h| out.extend_from_slice(h));
    Ok(())
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:92-101
fn read_path(buf: &mut &[u8]) -> Result<ProofMerklePath, ProofError> {
    let index = u32::from_le_bytes(read_array(buf)?);
    let count = u32::from_le_bytes(read_array(buf)?);
    let size = usize::from(read_array::<1>(buf)?[0]);
    require(size <= 17 && size * 32 <= buf.len(), "proof path length")?;
    Ok(ProofMerklePath {
        index,
        count,
        siblings: (0..size).map(|_| read_array(buf)).collect::<Result<_, _>>()?,
    })
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:103-108
fn write_transaction(out: &mut Vec<u8>, tx: &ProofTransaction) -> Result<(), ProofError> {
    require(tx.transaction.len() <= 100_000, "proof transaction limit")?;
    write_blob(out, &tx.transaction)?;
    write_path(out, &tx.path)
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:110-116
fn read_transaction(buf: &mut &[u8]) -> Result<ProofTransaction, ProofError> {
    Ok(ProofTransaction {
        transaction: read_blob(buf, 100_000)?,
        path: read_path(buf)?,
    })
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:118-122; src/bls/bls.h:133-138, :170-175
fn write_certificate(out: &mut Vec<u8>, cert: &ProofCertificate) {
    out.extend_from_slice(&cert.height.to_le_bytes());
    out.extend_from_slice(&cert.header.0);
    out.extend_from_slice(&cert.signature.to_bytes(BlsSchemeKind::Basic));
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:124-130; src/bls/bls.h:184-204
fn read_certificate(buf: &mut &[u8]) -> Result<ProofCertificate, ProofError> {
    Ok(ProofCertificate {
        height: u32::from_le_bytes(read_array(buf)?),
        header: ProofHeader(read_array(buf)?),
        signature: BlsEagerSig::decode(
            &read_array::<96>(buf)?,
            BlsSchemeSource::Version(BlsSchemeKind::Basic),
        )
        .map_err(|_| MALLEABLE_BLS)?,
    })
}

impl QuorumProofChain {
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:324-347; src/llmq/quorumproofs.h:20-30
    pub fn encode(&self) -> Result<Vec<u8>, ProofError> {
        require(self.links.len() < MAX_PROOF_CERTIFICATES, "certificate limit")?;
        let mut out = Vec::new();
        out.extend_from_slice(&PROOF_MAGIC);
        out.push(self.anchor.network);
        out.extend_from_slice(&self.anchor.height.to_le_bytes());
        out.extend_from_slice(&self.anchor.block_hash);
        out.extend_from_slice(&self.anchor.masternode_root);
        out.extend_from_slice(&self.anchor.quorum_root);
        write_blob(&mut out, &self.seed)?;
        write_path(&mut out, &self.seed_path)?;
        out.extend_from_slice(&(self.links.len() as u16).to_le_bytes());
        let mut remaining = MAX_PROOF_HEADERS;
        for link in &self.links {
            require(link.ancestors.len() <= remaining, "total ancestor limit")?;
            remaining -= link.ancestors.len();
            write_certificate(&mut out, &link.certificate);
            write_transaction(&mut out, &link.mining)?;
            out.extend_from_slice(&(link.ancestors.len() as u16).to_le_bytes());
            link.ancestors.iter().for_each(|h| out.extend_from_slice(&h.0));
            require(out.len() <= MAX_PROOF_BYTES, "proof size limit")?;
        }
        write_certificate(&mut out, &self.target);
        write_transaction(&mut out, &self.coinbase)?;
        require(out.len() <= MAX_PROOF_BYTES, "proof size limit")?;
        Ok(out)
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:349-380; src/llmq/quorumproofs.h:20-30
    pub fn decode(bytes: &[u8]) -> Result<Self, ProofError> {
        require(bytes.len() <= MAX_PROOF_BYTES, "proof size limit")?;
        let mut buf = bytes;
        require(read_array::<8>(&mut buf)? == PROOF_MAGIC, "proof version")?;
        let anchor = ProofState {
            network: read_array::<1>(&mut buf)?[0],
            height: u32::from_le_bytes(read_array(&mut buf)?),
            block_hash: read_array(&mut buf)?,
            masternode_root: read_array(&mut buf)?,
            quorum_root: read_array(&mut buf)?,
        };
        let (seed, seed_path) = (read_blob(&mut buf, 1024)?, read_path(&mut buf)?);
        let count = usize::from(u16::from_le_bytes(read_array(&mut buf)?));
        require(count < MAX_PROOF_CERTIFICATES, "certificate limit")?;
        let (mut remaining, mut links) = (MAX_PROOF_HEADERS, Vec::new());
        for _ in 0..count {
            let (certificate, mining) = (read_certificate(&mut buf)?, read_transaction(&mut buf)?);
            let headers = usize::from(u16::from_le_bytes(read_array(&mut buf)?));
            require(headers <= remaining && headers * 80 <= buf.len(), "ancestor length/budget")?;
            remaining -= headers;
            links.push(ProofLink {
                certificate,
                mining,
                ancestors: (0..headers)
                    .map(|_| read_array(&mut buf).map(ProofHeader))
                    .collect::<Result<_, _>>()?,
            });
        }
        let (target, coinbase) = (read_certificate(&mut buf)?, read_transaction(&mut buf)?);
        require(buf.is_empty(), "trailing proof data")?;
        Ok(Self {
            anchor,
            seed,
            seed_path,
            links,
            target,
            coinbase,
        })
    }
}
