// SPDX-License-Identifier: MIT

//! The collateral index's reader: Core's `FindCollateral`, a point read through the driver's
//! [`KeyedView`] or over the DB alone.

use std::sync::Arc;

use dash_governance::collateral::CollateralInfo;
use dashd_chainstate::subscriber::KeyedView;
use dashd_store::{KvEngine, KvRead};

use super::{COLLATERAL, NAME, codec};
use crate::spentindex::reader::stable;
use crate::{GovCollateralReader, IndexError, IndexStatus, IndexSummary, Txid};

type Get = dyn Fn(&[u8]) -> Result<Option<Vec<u8>>, IndexError> + Send + Sync;

/// The collateral index's reads, with progress from `status`.
pub struct StoredGovCollateral {
    get: Box<Get>,
    status: Arc<dyn IndexStatus>,
}

impl StoredGovCollateral {
    /// Reads through the driver's view, so a block's rows are readable once the index's
    /// `best_block()` reports it (Core's `WritesEagerly`).
    pub fn keyed<E: KvEngine + Send + Sync + 'static>(
        view: KeyedView<E>,
        status: Arc<dyn IndexStatus>,
    ) -> Self {
        let get = move |key: &[u8]| stable(NAME, || view.read(COLLATERAL, key));
        Self {
            get: Box::new(get),
            status,
        }
    }

    /// Reads the DB alone: the read-only DB before the host opens the index.
    pub fn read_only<R: KvRead + Send + Sync + 'static>(
        db: Arc<R>,
        status: Arc<dyn IndexStatus>,
    ) -> Self {
        let get = move |key: &[u8]| {
            db.get(COLLATERAL, key).map_err(|err| IndexError::Store(err.to_string()))
        };
        Self {
            get: Box::new(get),
            status,
        }
    }
}

impl IndexStatus for StoredGovCollateral {
    fn summary(&self) -> IndexSummary {
        self.status.summary()
    }

    fn block_until_synced(&self) -> bool {
        self.status.block_until_synced()
    }

    fn await_tip(&self) {
        self.status.await_tip();
    }
}

impl GovCollateralReader for StoredGovCollateral {
    // Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:167-172
    fn find_collateral(&self, txid: &Txid) -> Result<Option<CollateralInfo>, IndexError> {
        (self.get)(txid.as_bytes())?.map(|v| codec::decode(&v)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use dashd_store::{Commit, KvBatch, MemoryEngine};

    use super::*;
    use crate::govcollateral::GOVCOLLATERAL_DB;

    struct Status;

    impl IndexStatus for Status {
        fn summary(&self) -> IndexSummary {
            IndexSummary {
                name: NAME,
                synced: true,
                best_block_height: 0,
            }
        }

        fn block_until_synced(&self) -> bool {
            true
        }
    }

    #[test]
    fn the_db_reader_answers_one_txid_and_reports_a_bad_value() {
        let db = Arc::new(MemoryEngine::new(&GOVCOLLATERAL_DB));
        let info = CollateralInfo {
            block_hash: [3; 32],
            outputs_standard: true,
            burns: vec![([4; 32], 100_000_000)],
        };
        let mut b = db.batch();
        b.put(COLLATERAL, &[1; 32], &codec::encode(&info));
        b.put(COLLATERAL, &[9; 32], &[1]);
        db.write(b, Commit::Durable).unwrap();
        let r = StoredGovCollateral::read_only(db, Arc::new(Status));
        assert_eq!(r.find_collateral(&Txid::from([1; 32])), Ok(Some(info)));
        assert_eq!(r.find_collateral(&Txid::from([2; 32])), Ok(None));
        assert!(matches!(r.find_collateral(&Txid::from([9; 32])), Err(IndexError::Corrupt(_))));
        assert_eq!(r.summary().name, "govcollateralindex");
    }
}
