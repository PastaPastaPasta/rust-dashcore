//! Core's evo database, `evodb/`, row by row (CH6b).
//!
//! The database is not obfuscated. Its keys begin with a name, a string with its length in front.
//! Every row is accounted for: one this reader does not know is refused, never skipped, and so are
//! the rows of a node still checking a loaded UTXO snapshot.

use std::path::Path;

use crate::leveldb::{LevelDbReader, Lookups, Scan};
use crate::{Error, Hash256, Result};

// Core: evo/evodb.h:27-34 at v24.0.7
const BEST_BLOCK: &[u8] = b"b_b4";
const SNAPSHOT_MARKERS: [&[u8]; 3] = [b"b_dcs", b"b_dcs_mn", b"b_dcs_bg_mn"];
// Core: evo/deterministicmns.cpp:30-33 at v24.0.7
const LIST_SNAPSHOT: &[u8] = b"dmn_S3";
const LIST_DIFF: &[u8] = b"dmn_D4";
const LIST_DIFF_LEGACY: &[u8] = b"dmn_D3";
const LISTS_REPAIRED: &[u8] = b"dmn_R1";
// Core: llmq/blockprocessor.cpp:47-51 at v24.0.7
const MINED: &[u8] = b"q_mc";
const MINED_AT: &[u8] = b"q_mcih";
const MINED_AT_INDEXED: &[u8] = b"q_mcihi";
const COMMITMENTS_BEST_BLOCK: &[u8] = b"q_bbu2";
// Core: llmq/snapshot.cpp:24 at v24.0.7
const QUORUM_SNAPSHOT: &[u8] = b"llmq_S";
// Core: evo/creditpool.cpp:31, evo/mnhftx.cpp:30-31 at v24.0.7
const CREDIT_POOL: &[u8] = b"cpm_S";
const SIGNALS_LEGACY: &[u8] = b"mnhf_s";
const SIGNALS: &[u8] = b"mnhf_s2";
// Core: evo/evodb.h:30 at v24.1.0-rc.3
const SNAPSHOT_PROMOTION: &[u8] = b"b_sp";
/// What a UTXO snapshot brings in place of older blocks: each name, and how many bytes follow it.
/// They reach the evo database at the first start after the snapshot's check, and a node reads them
/// only in a chainstate that began from a snapshot, which its one chainstate is no more.
// Core: evo/specialtxman.cpp:61, evo/creditpool.cpp:35, llmq/snapshot.cpp:25,
// llmq/blockprocessor.cpp:53, evo/snapshot_types.h:52-67, evo/evodb.cpp:104 at v24.1.0-rc.3
const CARRIED: [(&[u8], usize); 4] =
    [(b"cb_S", 32), (b"cpm_H", 32), (b"llmq_M3", 33), (b"q_scov", 1)];

/// A row of the evo database. The values are Core's serializations, not decoded here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvoRow<'a> {
    /// What `block` changed in the masternode list (`CDeterministicMNListDiff`).
    ListDiff {
        block: Hash256,
        value: &'a [u8],
    },
    /// The masternode list after `block` is stored: see [`CoreEvoDb::list_snapshots`].
    ListSnapshot {
        block: Hash256,
    },
    /// A mined commitment (`CFinalCommitment`), and the hash of the block that mined it.
    Mined {
        llmq_type: u8,
        quorum: Hash256,
        value: &'a [u8],
    },
    /// The block at `mined_height` mined a commitment of the quorum based at `base_height`, whose
    /// quorum index is `index` if its type rotates.
    MinedAt {
        llmq_type: u8,
        index: Option<i32>,
        mined_height: u32,
        base_height: i32,
    },
    /// A `CQuorumSnapshot` under the hash of its type and cycle base.
    QuorumSnapshot {
        key: Hash256,
        value: &'a [u8],
    },
    /// The credit pool after `block` (`CCreditPool`).
    CreditPool {
        block: Hash256,
        value: &'a [u8],
    },
    /// The hard-fork signals known after `block`, a map from the bit to its height. `legacy` rows
    /// count only before MN_RR.
    Signals {
        block: Hash256,
        legacy: bool,
        value: &'a [u8],
    },
}

/// A stopped Core node's evo database.
pub struct CoreEvoDb {
    db: LevelDbReader,
    best_block: Hash256,
}

impl CoreEvoDb {
    /// Opens `dir`, whose files must not change while it is read.
    pub fn open(dir: &Path) -> Result<Self> {
        let db = LevelDbReader::open(dir)?;
        if db.get(&named(SNAPSHOT_PROMOTION, &[]))?.is_some() {
            return Err(Error::Inconsistent(
                "Dash Core has checked a loaded UTXO snapshot and has yet to finish with it at a \
                 start (evodb): start Dash Core once more, and stop it"
                    .into(),
            ));
        }
        let best_block = db.get(&named(BEST_BLOCK, &[]))?.ok_or_else(|| {
            Error::Inconsistent(
                "evodb has no best block: start it once with Dash Core v24.1".into(),
            )
        })?;
        let best_block = best_block.as_slice().try_into().map_err(|_| {
            Error::malformed("evodb best block", format!("{} bytes", best_block.len()))
        })?;
        Ok(Self {
            db,
            best_block,
        })
    }

    /// The block the evo state is at.
    pub fn best_block(&self) -> &Hash256 {
        &self.best_block
    }

    /// The stored masternode lists, which Core writes every 576 blocks. All of them together are
    /// larger than the rest of the database.
    pub fn list_snapshots(&self) -> Result<ListSnapshots<'_>> {
        Ok(ListSnapshots(self.db.lookups()?))
    }

    /// Every row, in the database's key order.
    pub fn rows(&self) -> Result<EvoRows<'_>> {
        Ok(EvoRows {
            scan: self.db.scan()?,
            key: Vec::new(),
            value: Vec::new(),
        })
    }
}

/// The lists of [`CoreEvoDb::list_snapshots`].
pub struct ListSnapshots<'a>(Lookups<'a>);

impl ListSnapshots<'_> {
    /// The list after `block` (`CDeterministicMNList`), if it is stored.
    pub fn get(&self, block: &Hash256) -> Result<Option<Vec<u8>>> {
        self.0.get(&named(LIST_SNAPSHOT, block))
    }
}

/// The key of `name`'s row for `rest`.
fn named(name: &[u8], rest: &[u8]) -> Vec<u8> {
    [&[name.len() as u8], name, rest].concat()
}

/// The rows of [`CoreEvoDb::rows`].
pub struct EvoRows<'a> {
    scan: Scan<'a>,
    key: Vec<u8>,
    value: Vec<u8>,
}

impl EvoRows<'_> {
    pub fn next_row(&mut self) -> Result<Option<EvoRow<'_>>> {
        loop {
            let Some((key, value)) = self.scan.next_record()? else {
                return Ok(None);
            };
            if !skipped(key) {
                self.key.clear();
                self.key.extend_from_slice(key);
                self.value.clear();
                self.value.extend_from_slice(value);
                return row(&self.key, &self.value).map(Some);
            }
        }
    }
}

/// The name `key` begins with, and what follows it.
fn split_name(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&len, rest) = key.split_first()?;
    rest.split_at_checked(usize::from(len))
}

/// Whether `key` is of a row that adds no state: what [`CoreEvoDb::open`] read, a marker, or one
/// of [`CARRIED`].
fn skipped(key: &[u8]) -> bool {
    split_name(key).is_some_and(|(name, rest)| match name {
        BEST_BLOCK | LISTS_REPAIRED | COMMITMENTS_BEST_BLOCK => rest.is_empty(),
        _ => CARRIED.contains(&(name, rest.len())),
    })
}

fn row<'a>(key: &[u8], value: &'a [u8]) -> Result<EvoRow<'a>> {
    let unknown =
        || Error::malformed("evodb key", format!("unknown record {}", key.escape_ascii()));
    let (name, rest) = split_name(key).ok_or_else(unknown)?;
    let hash = |bytes: &[u8]| Hash256::try_from(bytes).map_err(|_| unknown());
    Ok(match name {
        LIST_DIFF => EvoRow::ListDiff {
            block: hash(rest)?,
            value,
        },
        LIST_SNAPSHOT => EvoRow::ListSnapshot {
            block: hash(rest)?,
        },
        MINED => {
            let (&llmq_type, quorum) = rest.split_first().ok_or_else(unknown)?;
            EvoRow::Mined {
                llmq_type,
                quorum: hash(quorum)?,
                value,
            }
        }
        MINED_AT | MINED_AT_INDEXED => {
            let (&llmq_type, mut rest) = rest.split_first().ok_or_else(unknown)?;
            let mut index = None;
            if name == MINED_AT_INDEXED {
                let (head, tail) = rest.split_first_chunk().ok_or_else(unknown)?;
                index = Some(i32::from_le_bytes(*head));
                rest = tail;
            }
            EvoRow::MinedAt {
                llmq_type,
                index,
                mined_height: !u32::from_be_bytes(rest.try_into().map_err(|_| unknown())?),
                base_height: i32::from_le_bytes(value.try_into().map_err(|_| {
                    Error::malformed("evodb quorum height", format!("{} bytes", value.len()))
                })?),
            }
        }
        QUORUM_SNAPSHOT => EvoRow::QuorumSnapshot {
            key: hash(rest)?,
            value,
        },
        CREDIT_POOL => EvoRow::CreditPool {
            block: hash(rest)?,
            value,
        },
        SIGNALS | SIGNALS_LEGACY => EvoRow::Signals {
            block: hash(rest)?,
            legacy: name == SIGNALS_LEGACY,
            value,
        },
        LIST_DIFF_LEGACY => {
            return Err(Error::Inconsistent(
                "evodb holds legacy dmn_D3 diffs: start it once with Dash Core v24.1".into(),
            ));
        }
        // The snapshot chainstate's own best block is under the best block's name too.
        _ if name == BEST_BLOCK || SNAPSHOT_MARKERS.contains(&name) => {
            return Err(Error::Inconsistent(
                "Dash Core is still checking a loaded UTXO snapshot (evodb)".into(),
            ));
        }
        _ => return Err(unknown()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: Hash256 = [3; 32];

    #[test]
    fn each_row_reads_as_core_writes_it() {
        let read = |name: &[u8], rest: &[u8], value: &'static [u8]| row(&named(name, rest), value);
        let typed = [&[100][..], &HASH].concat();
        let at = |index: &[u8], height: u32| {
            [&[100][..], index, &(u32::MAX - height).to_be_bytes()].concat()
        };
        let block = HASH;
        let value = &b"value"[..];
        let mined_at = |index| EvoRow::MinedAt {
            llmq_type: 100,
            index,
            mined_height: 258,
            base_height: 240,
        };
        for (name, rest, bytes, want) in [
            (
                LIST_DIFF,
                HASH.to_vec(),
                value,
                EvoRow::ListDiff {
                    block,
                    value,
                },
            ),
            (
                LIST_SNAPSHOT,
                HASH.to_vec(),
                value,
                EvoRow::ListSnapshot {
                    block,
                },
            ),
            (
                MINED,
                typed,
                value,
                EvoRow::Mined {
                    llmq_type: 100,
                    quorum: HASH,
                    value,
                },
            ),
            (MINED_AT, at(&[], 258), &[240, 0, 0, 0], mined_at(None)),
            (MINED_AT_INDEXED, at(&[1, 0, 0, 0], 258), &[240, 0, 0, 0], mined_at(Some(1))),
            (
                QUORUM_SNAPSHOT,
                HASH.to_vec(),
                value,
                EvoRow::QuorumSnapshot {
                    key: HASH,
                    value,
                },
            ),
            (
                CREDIT_POOL,
                HASH.to_vec(),
                value,
                EvoRow::CreditPool {
                    block,
                    value,
                },
            ),
            (
                SIGNALS,
                HASH.to_vec(),
                value,
                EvoRow::Signals {
                    block,
                    legacy: false,
                    value,
                },
            ),
            (
                SIGNALS_LEGACY,
                HASH.to_vec(),
                value,
                EvoRow::Signals {
                    block,
                    legacy: true,
                    value,
                },
            ),
        ] {
            assert_eq!(read(name, &rest, bytes).unwrap(), want);
            // A key cut short, and one byte longer, is no row.
            for bad in [&rest[..rest.len() - 1], &[&rest[..], &[0]].concat()] {
                assert!(read(name, bad, bytes).is_err(), "{want:?}: {bad:?}");
            }
        }
        for name in [BEST_BLOCK, LISTS_REPAIRED, COMMITMENTS_BEST_BLOCK] {
            assert!(skipped(&named(name, &[])));
            assert!(!skipped(&named(name, &[1])));
        }
        for (name, len) in [("cb_S", 32), ("cpm_H", 32), ("llmq_M3", 33), ("q_scov", 1)] {
            let key = |len| named(name.as_bytes(), &vec![100; len]);
            assert!(skipped(&key(len)), "{name}");
            for bad in [0, len - 1, len + 1] {
                assert!(!skipped(&key(bad)), "{name}: {bad}");
                let err = row(&key(bad), b"").unwrap_err().to_string();
                assert!(err.contains("unknown record"), "{name}: {bad}: {err}");
            }
        }
    }

    #[test]
    fn a_row_that_is_no_known_state_is_refused() {
        let refuses = |key: &[u8], value: &[u8], needle: &str| {
            let err = row(key, value).unwrap_err().to_string();
            assert!(err.contains(needle), "{}: {err}", key.escape_ascii());
        };
        refuses(&named(LIST_DIFF_LEGACY, &HASH), b"", "start it once with Dash Core v24.1");
        refuses(&named(BEST_BLOCK, &[1]), &HASH, "a loaded UTXO snapshot");
        for name in SNAPSHOT_MARKERS {
            refuses(&named(name, &[]), &HASH, "a loaded UTXO snapshot");
        }
        refuses(&named(SNAPSHOT_PROMOTION, &[]), &HASH, "unknown record");
        refuses(&named(b"dmn_S4", &HASH), b"", "unknown record");
        refuses(&[], b"", "unknown record");
        refuses(&[9, b'x'], b"", "unknown record");
        refuses(&named(MINED_AT, &[100, 0, 0, 0, 0]), &[0; 3], "3 bytes");
    }
}
