//! Deployments fixed in a V turn for reads off V: V's versionbits cache doesn't leave V.

use std::sync::Arc;

use dash_chain::ChainReader;
use dash_consensus::BlockId;
use dash_consensus::ctx::{Deployment, DeploymentView};
use dash_dml::StoreError;
use dash_params::ChainSetup;

use crate::chain::EvoReadCx;
use crate::chain::index::entry;

/// The deployments along one block's chain: the buried heights, and the first height each
/// versionbits deployment is active at. An active deployment stays active along a chain.
#[derive(Clone)]
pub(crate) struct FixedDeployments {
    pub(crate) params: Arc<ChainSetup>,
    pub(crate) reader: ChainReader,
    versionbits: Vec<u32>,
}

impl FixedDeployments {
    /// Fixes them on `stop`'s chain, up to the block after it, from V's answers.
    pub(crate) fn new(
        cx: EvoReadCx<'_>,
        stop: BlockId,
        params: Arc<ChainSetup>,
    ) -> Result<Self, StoreError> {
        let top = entry(cx.reader, stop).height;
        let mut versionbits = vec![0; params.release.deployments().len()];
        for &pos in params.release.deployments() {
            let (mut lo, mut hi) = (0, top + 2);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let prev = mid.checked_sub(1).and_then(|h| cx.reader.ancestor(stop, h));
                let active = cx.deployments.try_active_after(prev, Deployment::Versionbits(pos));
                if active.map_err(|e| StoreError::read(format!("GetForBlock: {e}")))? {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            versionbits[pos.index()] = if lo == top + 2 {
                u32::MAX
            } else {
                lo
            };
        }
        Ok(Self {
            params,
            reader: cx.reader.clone(),
            versionbits,
        })
    }

    fn active_from(&self, height: u32, deployment: Deployment) -> bool {
        height
            >= match deployment {
                Deployment::Buried(d) => self.params.consensus.deployment_height(d).to_u32(),
                Deployment::Versionbits(pos) => self.versionbits[pos.index()],
            }
    }
}

impl DeploymentView for FixedDeployments {
    fn active_after(&self, prev: Option<BlockId>, deployment: Deployment) -> bool {
        self.active_from(prev.map_or(0, |p| entry(&self.reader, p).height + 1), deployment)
    }

    fn active_at(&self, block: BlockId, deployment: Deployment) -> bool {
        self.active_from(entry(&self.reader, block).height, deployment)
    }
}
