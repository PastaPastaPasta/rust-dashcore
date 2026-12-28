//! Proposal collateral, read at use inside the governance command, through the governance
//! collateral index and V's active chain.

use std::collections::{BTreeMap, BTreeSet};

use dash_governance::GovParams;
use dash_governance::collateral::{CollateralInfo, FoundCollateral, Lookup, NoCollateral};
use dash_governance::manager::{CollateralLookup, Manager};
use dash_governance::object::{self, Check, PROPOSAL};
use dash_governance::strings::hash_hex;
use dash_primitives::{BlockHash, GovObject};
use dash_types::Numeric as _;
use dashd_indexes::{GovCollateralReader, Txid};

use crate::exec::GovChain;

/// Core's `const governance::CollateralSource*`: the index while one runs.
// Core: v24.1.0-rc.3 governance/governance.h:268
pub trait CollateralSource: Send + Sync {
    fn index(&self) -> Option<&dyn GovCollateralReader>;

    /// `IsCollateralSourceBehind()`: an index runs and has not caught up with the active tip.
    // Core: v24.1.0-rc.3 governance/governance.cpp:161-164
    fn is_behind(&self) -> bool {
        self.index().is_some_and(|i| !i.summary().synced)
    }
}

impl<T: GovCollateralReader> CollateralSource for T {
    fn index(&self) -> Option<&dyn GovCollateralReader> {
        Some(self)
    }
}

/// `FindCollateral`, then its block's active-chain height and the tip from the same view. A row
/// whose block is off the active chain is a miss: Core's index erases it with the disconnect, ours
/// a stored one only with the next connect or flush, or when V's operation ends. An index error is
/// absent as a miss is, and logged at error level as our fault.
// Core: v24.1.0-rc.3 governance/object.cpp:781-842; index/base.cpp:435-457
fn find(
    source: &dyn CollateralSource,
    chain: &dyn GovChain,
    txid: &Txid,
) -> (Result<(CollateralInfo, i32), NoCollateral>, bool) {
    let Some(index) = source.index() else {
        return (Err(NoCollateral::NotRunning), false);
    };
    if !index.summary().synced {
        return (Err(NoCollateral::NotSynced), false);
    }
    match index.find_collateral(txid) {
        Ok(Some(info)) => {
            let depth = chain
                .active_height(&BlockHash::from_lendian(info.block_hash))
                .and_then(|height| chain.tip_height().checked_sub(height));
            let found = depth.map(|n| i32::try_from(n).map_or(i32::MAX, |n| n.saturating_add(1)));
            (found.map(|n| (info, n)).ok_or(NoCollateral::Missing), false)
        }
        Ok(None) => (Err(NoCollateral::Missing), false),
        Err(e) => {
            tracing::error!(
                "governance collateral {}: collateral index failed: {e}",
                hash_hex(&object::txid_bytes(txid))
            );
            (Err(NoCollateral::Missing), true)
        }
    }
}

/// The collateral answers for one manager call, located in the command that makes the call.
/// Its keys are the collateral txids that call may read: a trigger's key is recorded even when
/// the trigger check returns before reading it. Nothing is kept across commands. A key the index
/// failed on answers absent, as a miss does, and is counted as a fault.
#[derive(Default)]
pub struct AtUseCollateral {
    keys: BTreeSet<[u8; 32]>,
    answers: BTreeMap<[u8; 32], Result<(CollateralInfo, i32), NoCollateral>>,
    faulted: bool,
}

impl AtUseCollateral {
    /// For `process_object_at(obj, …)` on `manager`: nothing for an object it has seen, else the
    /// object's collateral. The manager may read it for any unseen object (a rejected trigger
    /// returns before reading it) but uses it only for a proposal whose data passes, so only that
    /// one is looked up, as `IsValidLocally` checks the data before `IsCollateralValid` and checks
    /// no collateral for a trigger.
    // Core: governance/governance.cpp:234-238; governance/object.cpp:719-772
    pub fn for_object(
        obj: &GovObject,
        manager: &Manager,
        params: &GovParams,
        source: &dyn CollateralSource,
        chain: &dyn GovChain,
    ) -> Self {
        let mut at_use = Self::default();
        let hash = object::hash(obj);
        if manager.have_object_for_hash(&hash) || manager.is_erased(&hash) {
            return at_use;
        }
        if object::object_type(obj) == PROPOSAL
            && object::is_valid_locally(obj, false, Check::NoCollateral, params).valid
        {
            at_use.locate(obj, source, chain);
        } else {
            at_use.keys.insert(object::txid_bytes(&obj.collateral_hash()));
        }
        at_use
    }

    /// For `submit_local_at(obj, …)`: the collateral, also of an object the manager has.
    // Core: rpc/governance.cpp:394 v24.0.7
    pub fn for_submitted(
        obj: &GovObject,
        source: &dyn CollateralSource,
        chain: &dyn GovChain,
    ) -> Self {
        let mut at_use = Self::default();
        at_use.locate(obj, source, chain);
        at_use
    }

    /// For the postponed pass on `manager` (`check_postponed_objects_at` or
    /// `updated_block_tip`): every postponed object's collateral, or nothing when not synced.
    // Core: governance/governance.cpp:885-910
    pub fn for_postponed(
        manager: &Manager,
        synced: bool,
        source: &dyn CollateralSource,
        chain: &dyn GovChain,
    ) -> Self {
        let mut at_use = Self::default();
        if synced {
            for obj in manager.postponed().values() {
                at_use.locate(obj, source, chain);
            }
        }
        at_use
    }

    /// The collateral txids the following manager call may read.
    pub fn keys(&self) -> &BTreeSet<[u8; 32]> {
        &self.keys
    }

    /// Whether the index failed on a key: our fault, not the object's.
    pub fn index_fault(&self) -> bool {
        self.faulted
    }

    /// Looks the collateral up and, for a proposal, logs `IsCollateralValid`'s line when it is not
    /// valid. The manager runs the same check on what this found.
    // Core: v24.1.0-rc.3 governance/object.cpp:781-866
    fn locate(&mut self, obj: &GovObject, source: &dyn CollateralSource, chain: &dyn GovChain) {
        let txid = obj.collateral_hash();
        let key = object::txid_bytes(&txid);
        if self.keys.insert(key) {
            let (answer, faulted) = find(source, chain, &txid);
            self.answers.insert(key, answer);
            self.faulted |= faulted;
        }
        if object::object_type(obj) == PROPOSAL {
            let validity = object::collateral_valid(obj, self.find_collateral(&key));
            if !validity.valid {
                tracing::info!("CGovernanceObject::IsCollateralValid -- {}", validity.error);
            }
        }
    }
}

impl CollateralLookup for AtUseCollateral {
    fn find_collateral(&self, txid: &[u8; 32]) -> Lookup<'_> {
        debug_assert!(self.keys.contains(txid), "collateral read outside the located keys");
        match self.answers.get(txid) {
            Some(Ok((info, confirmations))) => Ok(FoundCollateral {
                info,
                confirmations: *confirmations,
            }),
            Some(Err(none)) => Err(*none),
            None => Err(NoCollateral::Missing),
        }
    }
}
