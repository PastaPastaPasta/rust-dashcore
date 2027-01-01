//! What the L2 and memory tests share to build regtest blocks of their own (CH3a a7-2).

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use dash_conformance::digest::store::{Node, Records, Vectors, sha256_file};
use dash_consensus::Block;
use dash_consensus::primitives::{BlockHeader, Header, Tx, decode_tx};
use dash_statedigest::{Record, v24_0};

/// Regtest's PoW limit, which every synthetic header meets.
const REGTEST_BITS: u32 = 0x207f_ffff;

/// A temporary directory with mode `0700`.
pub fn tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// The stored node `label` (`test/node<i>`) of the regtest v24 set.
pub fn stored(label: &str) -> Node {
    let (test, name) = label.split_once('/').unwrap();
    let nodes = Vectors::regtest_v24().nodes(test).unwrap();
    nodes.into_iter().find(|n| n.name == name).unwrap_or_else(|| panic!("no node {label}"))
}

/// The stored node `label` in `dir`, its arguments, golden and digest as v24.1 has them
/// ([`v24_0::args_at`], [`v24_0::translate`]).
pub fn translated(label: &str, dir: &Path) -> Node {
    let node = stored(label);
    let copy = Node {
        dir: dir.join(label),
        ..node.clone()
    };
    std::fs::create_dir_all(&copy.dir).unwrap();
    let extract = std::fs::read(node.dir.join("extract.json")).unwrap();
    let mut extract: serde_json::Value = serde_json::from_slice(&extract).unwrap();
    node.verify_records_against(&extract).unwrap();
    let mut heights = BTreeSet::new();
    let args: Vec<String> = serde_json::from_value(extract["chain_args"].take()).unwrap();
    for entry in std::fs::read_dir(&node.dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        let Some(stem) = ["golden", "digest"].into_iter().find(|s| name.starts_with(s)) else {
            std::fs::copy(&path, copy.dir.join(name)).unwrap();
            continue;
        };
        let mut records: Vec<Record> =
            Records::open(&path).unwrap().map(|r| r.unwrap().1).collect();
        let height = v24_0::translate(&mut records);
        heights.insert(height);
        let to = copy.dir.join(format!("{stem}.jsonl"));
        std::fs::write(&to, records.iter().flat_map(Record::to_line).collect::<Vec<u8>>()).unwrap();
        extract[stem]["sha256"] = sha256_file(&to).unwrap().into();
    }
    assert_eq!(heights.len(), 1, "{label}: one height in both streams");
    let height = heights.pop_first().unwrap();
    extract["chain_args"] = v24_0::args_at(&args, height).into();
    std::fs::write(copy.dir.join("extract.json"), extract.to_string()).unwrap();
    copy
}

/// `CScript() << height`, as BIP34 wants it first in the coinbase's scriptSig.
fn height_push(n: u32) -> Vec<u8> {
    match n {
        1..=16 => vec![0x50 + n as u8],
        _ => {
            let mut num = n.to_le_bytes().to_vec();
            while num.last() == Some(&0) {
                num.pop();
            }
            if num.last().is_some_and(|b| b & 0x80 != 0) {
                num.push(0);
            }
            let mut out = vec![num.len() as u8];
            out.extend(num);
            out
        }
    }
}

/// The coinbase scriptSig at `height`: the height and a 4-byte push (Core wants 2..=100 bytes).
pub fn coinbase_sig(height: u32) -> Vec<u8> {
    let mut sig = height_push(height);
    sig.push(4);
    sig.extend(height.to_le_bytes());
    sig
}

/// The transaction serialized in `raw`, exactly.
pub fn decode(raw: &[u8]) -> Arc<Tx> {
    let mut cursor = raw;
    let tx = decode_tx(&mut cursor).unwrap().into_value();
    assert!(cursor.is_empty());
    Arc::new(tx)
}

/// A block on `prev` holding `txs`, 150 s after it, mined under regtest's limit.
pub fn mine(prev: &Block, txs: Vec<Arc<Tx>>) -> Arc<Block> {
    mine_at(prev, txs, prev.header().time() + 150)
}

/// A block on `prev` holding `txs` at `time`, mined under regtest's limit: the hash's top byte
/// below `0x7f` is under `0x207fffff`'s target.
pub fn mine_at(prev: &Block, txs: Vec<Arc<Tx>>, time: u32) -> Arc<Block> {
    let mut header = {
        let base = BlockHeader::default();
        BlockHeader::new(
            0x2000_0000,
            prev.hash(),
            base.merkle_root(),
            time,
            REGTEST_BITS,
            base.nonce(),
        )
    };
    header.set_merkle_root(Block::new(Header::new(header), txs.clone()).merkle().0);
    let header = (0..)
        .map(|nonce| {
            Header::new(BlockHeader::new(
                header.version(),
                header.prev_hash(),
                header.merkle_root(),
                header.time(),
                header.bits(),
                nonce,
            ))
        })
        .find(|h| h.hash().as_bytes()[31] < 0x7f)
        .unwrap();
    Arc::new(Block::new(header, txs))
}
