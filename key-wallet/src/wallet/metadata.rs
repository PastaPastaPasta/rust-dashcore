//! Wallet metadata types and functionality
//!
//! This module contains the metadata structures for wallets.

use std::collections::BTreeMap;

use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::prelude::CoreBlockHeight;
use dashcore::BlockHash;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Wallet metadata
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct WalletMetadata {
    /// Birth height (when wallet was created/restored) - 0 (genesis) if unknown
    pub birth_height: CoreBlockHeight,
    /// Last processed block height
    pub last_processed_height: CoreBlockHeight,
    /// Sync checkpoint height
    pub synced_height: CoreBlockHeight,
    /// Block locator stored with `synced_height`: the checkpoint block's hash
    /// first, then hashes below it, as Core's `LocatorEntries` builds them.
    /// Empty until a checkpoint with a locator is written. A record written
    /// before this field existed loads with none, in self-describing formats.
    #[cfg_attr(feature = "serde", serde(default))]
    pub synced_locator: Vec<BlockHash>,
    /// Highest height any finality step has made final in this wallet: a
    /// settled spend, an applied ChainLock, or an observed-spend prune. Below
    /// it the wallet has discarded what a truncation needs to undo its
    /// blocks, so a rewind below it restarts the wallet from birth. Only
    /// raised, never lowered, except by that restart.
    ///
    /// `None` is a record written before this field existed: it counts as
    /// `synced_height`, or the applied ChainLock's height when that is higher.
    #[cfg_attr(feature = "serde", serde(default))]
    pub finality_floor: Option<CoreBlockHeight>,
    /// Highest chainlock that has been applied to this wallet,
    /// establishing the finality boundary: every block at or below
    /// `chain_lock.block_height` is final for this wallet. `None` until
    /// the first chainlock arrives. Persisted so consumers (e.g.
    /// Platform) with external transaction persistence can reason about
    /// which transactions have already been finalized, and retain the
    /// signing proof.
    pub last_applied_chain_lock: Option<ChainLock>,
    /// Last sync timestamp
    pub last_synced: Option<u64>,
    /// Wallet version
    pub version: u32,
    /// Custom metadata fields
    pub custom: BTreeMap<String, String>,
}
