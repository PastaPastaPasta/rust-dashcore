// SPDX-License-Identifier: MIT

//! The governance collateral index (Core's `GovCollateralIndex`): each transaction that burns at
//! least the proposal fee, with what `IsCollateralValid` reads of it. Every node keeps it, and it
//! allows pruning. Its store, row codec, data object and reader.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.{h,cpp} (Core PRs 7860, 8042, 8047, 8312)

pub mod codec;
pub mod data;
pub mod reader;

use dashd_chainstate::subscriber::RowSchema;
use dashd_store::{Cf, CfProfile, CfSpec, DbSchema};

pub use data::GovCollateralData;
pub use reader::StoredGovCollateral;

/// Core's `GetName()`.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:73
pub const NAME: &str = "govcollateralindex";

/// The index's own store.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:48-51
pub static GOVCOLLATERAL_DB: DbSchema = DbSchema {
    name: NAME,
    version: 1,
    cfs: &[CfSpec::new("meta", CfProfile::Ordered), CfSpec::new("g", CfProfile::Ordered)],
};

/// The locator.
pub const META: Cf = DbSchema::META;
/// One row per collateral, keyed by its transaction ID.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:17
pub const COLLATERAL: Cf = Cf::new(1);

// Core: v24.0.2 src/index/base.cpp:27
pub const BEST_BLOCK: &[u8] = b"B";

/// Keyed rows only: written in locator batches, journaled above the locator, deleted on rewind.
/// So a restart resumes from the locator with the rows of exactly the blocks up to it, and the
/// prune lock stays there: the index needs no record of a tip above it, as Core's does.
pub static GOVCOLLATERAL_ROWS: RowSchema = RowSchema {
    height_cfs: &[],
    archive_cfs: &[],
    state_keys: &[],
    keyed_cfs: &[COLLATERAL],
    inexact_cfs: &[],
    has_files: false,
    locator: (META, BEST_BLOCK),
};
