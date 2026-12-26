use super::scans::{ScanSequence, traverse};
use super::*;

/// `ids`, as positions in no particular chain.
fn ids<const N: usize>() -> [BlockId; N] {
    std::array::from_fn(|i| BlockId(u32::try_from(i).unwrap()))
}

fn sequence(records: &[BlockId], complete: bool) -> ScanSequence {
    ScanSequence {
        records: records.to_vec(),
        complete,
    }
}

/// Core's `TraverseScanSequences`: without quorum indexes, the newest `count` of the one sequence,
/// which must hold that many or be complete; with them, the newest of every index, then the next
/// one of every index. An index that ran out before the count was reached must be complete, and
/// one after the last quorum taken is never asked.
// Core: v24.1 llmq/blockprocessor.cpp:1247
#[test]
fn a_scan_is_proven_only_by_enough_records_or_complete_ones() {
    let [a, b, c, d] = ids();
    let flat = |records: &[BlockId], complete, count| {
        traverse(false, &[sequence(records, complete)], count)
    };
    assert_eq!(flat(&[a, b, c], false, 2), Some(vec![a, b]));
    assert_eq!(flat(&[a, b], false, 2), Some(vec![a, b]));
    assert_eq!(flat(&[a, b], false, 3), None);
    assert_eq!(flat(&[a, b], true, 3), Some(vec![a, b]));
    assert_eq!(traverse(false, &[], 3), Some(Vec::new()));

    let indexed =
        |first: ScanSequence, second: ScanSequence, count| traverse(true, &[first, second], count);
    let (first, second) = (sequence(&[a, b], false), sequence(&[c, d], false));
    assert_eq!(indexed(first.clone(), second.clone(), 3), Some(vec![a, c, b]));
    assert_eq!(indexed(first.clone(), second, 5), None);
    let short = |complete| sequence(&[c], complete);
    assert_eq!(indexed(first.clone(), short(false), 3), Some(vec![a, c, b]));
    assert_eq!(indexed(first.clone(), short(false), 4), None);
    let done = sequence(&[a, b], true);
    assert_eq!(indexed(done, short(true), 9), Some(vec![a, c, b]));
    assert_eq!(indexed(sequence(&[], true), sequence(&[], true), 1), Some(Vec::new()));
    assert_eq!(indexed(first, short(true), 0), Some(Vec::new()));
}

/// The coinbase's branch proves it under the block's merkle root for every count of transactions
/// up to nine, odd levels hashing their last node with itself; one transaction has no branch.
#[test]
fn the_coinbase_branch_gives_the_merkle_root() {
    let p = dash_params::ChainParamsBuilder::new(
        dash_params::Network::Regtest,
        dash_params::Release::V24_0,
    )
    .build()
    .unwrap();
    let genesis = crate::chain::load::genesis_block(&p);
    assert_eq!(coinbase_branch(&genesis), Vec::<[u8; 32]>::new());
    let id = *genesis.txs()[0].txid().as_bytes();
    assert_eq!(root_from_branch(id, &[]), *genesis.header().merkle_root().as_bytes());
    for (txs, depth) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (6, 3), (7, 3), (8, 3), (9, 4)] {
        let leaves: Vec<[u8; 32]> = (0..txs).map(|n| [n; 32]).collect();
        let branch = branch_of_first(leaves.clone());
        assert_eq!(branch.len(), depth, "{txs}");
        let mut level = leaves.clone();
        while level.len() > 1 {
            if level.len() % 2 == 1 {
                level.push(*level.last().unwrap());
            }
            level = level.chunks(2).map(|pair| node_hash(&pair[0], &pair[1])).collect();
        }
        assert_eq!(root_from_branch(leaves[0], &branch), level[0], "{txs}");
    }
}

/// `CreateUTXOSnapshot`'s texts.
// Core: v24.1 rpc/blockchain.cpp:3362-3373
#[test]
fn a_refusal_has_core_s_text() {
    let texts = [
        (EvoSectionFailure::Disagreement, "not exportable at this block"),
        (EvoSectionFailure::MissingInput, "missing input"),
        (EvoSectionFailure::LocalCorruption, "local data unreadable or inconsistent"),
        (EvoSectionFailure::InternalError, "internal error"),
    ];
    for (failure, name) in texts {
        let why = "why".to_owned();
        assert_eq!(
            EvoSectionError::Build {
                failure,
                why
            }
            .to_string(),
            format!("Unable to build the evo snapshot section ({name}): why")
        );
    }
}
