//! The X-check's `is_locks` plane (O2b-5 §6.4): dashd's IS database lock rows, read by key.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use dash_consensus::hash::sha256d;
use dash_coreimport::leveldb::LevelDbReader;
use dash_oracle_sys::{ChainHash, ChainOp, IsLockRow};
use dashd_node::sut::islock::{LOCK, MINED, lock_rows};

use super::opmap::{Mapped, map};
use crate::chain::world::{Hash, header_hash};

/// Each ISLOCK of `ops`' `is_i` key, and its `is_m` key at each height a block or header of
/// `ops` takes, its parent's height from `image` (hash and height) or earlier in `ops`.
// Core: src/instantsend/db.cpp:16-25 at v24.0.0
pub fn keys<'a>(
    image: &[(Hash, u32)],
    ops: impl IntoIterator<Item = &'a ChainOp>,
) -> BTreeSet<Vec<u8>> {
    let mut heights: HashMap<Hash, u32> = image.iter().copied().collect();
    let mut taken = BTreeSet::new();
    let mut locks = Vec::new();
    for op in ops {
        let b: &[u8] = match op {
            ChainOp::Block(b) => b,
            ChainOp::Header(h) => h,
            _ => {
                if let Mapped::IsLock(lock, _) = map(op, false) {
                    locks.push(sha256d(&lock));
                }
                continue;
            }
        };
        let parent = b.get(4..36).and_then(|p| heights.get(p)).copied();
        if let (Some(parent), Some(header)) = (parent, b.get(..80).and_then(|h| h.try_into().ok()))
        {
            heights.insert(header_hash(header), parent + 1);
            taken.insert(parent + 1);
        }
    }
    let mut keys = BTreeSet::new();
    for lock in locks {
        keys.insert([LOCK, &lock].concat());
        keys.extend(taken.iter().map(|h| [MINED, &(u32::MAX - h).to_be_bytes(), &lock].concat()));
    }
    keys
}

/// dashd's lock rows at `keys`, read as [`super::llmq::dashd_llmq_s`] reads its rows.
pub fn dashd_is_locks(datadir: &Path, keys: &BTreeSet<Vec<u8>>) -> Result<Vec<IsLockRow>, String> {
    let copy = datadir.join("isdb-read");
    let clear = || match copy.exists() {
        true => std::fs::remove_dir_all(&copy).map_err(|e| format!("{}: {e}", copy.display())),
        false => Ok(()),
    };
    let read = || -> Result<Vec<IsLockRow>, String> {
        clear()?;
        super::copy_tree(&datadir.join("regtest").join("llmq").join("isdb"), &copy)?;
        let r = LevelDbReader::open_tolerant(&copy).map_err(|e| e.to_string())?;
        let found = |k: &Vec<u8>| r.get(k).map(|v| v.map(|v| (k.clone(), v))).transpose();
        let rows: Result<Vec<_>, _> = keys.iter().filter_map(found).collect();
        let row = |(hash, txid, height)| IsLockRow(ChainHash(hash), ChainHash(txid), height);
        Ok(lock_rows(rows.map_err(|e| e.to_string())?)?.into_iter().map(row).collect())
    };
    let rows = read().or_else(|first| read().map_err(|again| format!("{first}; again: {again}")));
    let cleared = clear();
    rows.and_then(|r| cleared.map(|()| r))
}

#[cfg(test)]
mod tests {
    use dash_consensus::hash::sha256d;
    use dash_oracle_sys::{ChainOp, IsLockTx};

    use super::keys;
    use crate::chain::world::header_hash;

    /// A lock's `is_i` key, and its `is_m` key at the height of each block of the trace (its
    /// header's parent in the image or earlier in the trace), big-endian and inverted, at or
    /// below the image's top too.
    #[test]
    fn the_keys_are_each_lock_s_row_and_its_marks_at_each_trace_height() {
        let image = [([1; 32], 9), ([2; 32], 10)];
        let mut first = [0; 80];
        first[4..36].copy_from_slice(&[2; 32]);
        let mut second = [0; 80];
        second[4..36].copy_from_slice(&header_hash(&first));
        let below = [[0; 4].as_slice(), &[1; 32], &[0; 44]].concat();
        let lock = ChainOp::IsLock {
            lock: vec![5],
            tx: IsLockTx::None,
        };
        let ops = [ChainOp::Block(first.to_vec()), ChainOp::Header(second), ChainOp::Block(below)];
        let hash = sha256d(&[5]);
        let mark = |h: u32| [b"\x04is_m".as_slice(), &(u32::MAX - h).to_be_bytes(), &hash].concat();
        let want = [[b"\x04is_i".as_slice(), &hash].concat(), mark(10), mark(11), mark(12)];
        assert_eq!(keys(&image, ops.iter().chain([&lock])), want.into_iter().collect());
        assert!(keys(&image, &ops).is_empty(), "no lock, no key");
    }
}
