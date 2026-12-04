//! `gobject`'s reads of `node.govman` (RP2b G-1): GV1b's handle, V's tip list and the txindex.

use std::sync::Arc;

use dash_dml::MnList;
use dash_governance::GovParams;
use dash_governance::manager::Manager;
use dashd_rpc::core_write::CollateralTxLookup;
use dashd_rpc::governance::{GovernanceRead, NodeGovernanceRead};

use super::{ChainSlot, SyncSlot};
use crate::governance::NodeGovernance;

/// The command table's `node.govman`: the governance init attached to the slot.
pub(super) struct GovernanceRpc {
    pub(super) chain: Arc<ChainSlot>,
    pub(super) sync: Arc<SyncSlot>,
}

impl NodeGovernanceRead for GovernanceRpc {
    fn govman(&self) -> Option<Arc<dyn GovernanceRead>> {
        let governance = self.sync.governance.lock().unwrap_or_else(|p| p.into_inner()).clone()?;
        Some(Arc::new(Govman {
            governance,
            chain: Arc::clone(&self.chain),
        }))
    }
}

struct Govman {
    governance: Arc<NodeGovernance>,
    chain: Arc<ChainSlot>,
}

impl GovernanceRead for Govman {
    /// The published view's list: no V turn.
    fn tip_list(&self) -> Arc<MnList> {
        self.governance.tip_list()
    }

    fn block_until_synced(&self) {
        CollateralTxLookup::block_until_synced(&*self.chain);
    }

    /// The handle's lock only: `f` reads the manager and the parameters.
    fn read(&self, f: &mut dyn FnMut(&Manager, &GovParams)) {
        let params = self.governance.params();
        self.governance.handle().read(|m| f(m, params));
    }

    fn last_diff_time(&self) -> i64 {
        self.governance.handle().last_diff_time()
    }

    fn update_last_diff_time(&self) {
        self.governance.handle().update_last_diff_time();
    }
}
