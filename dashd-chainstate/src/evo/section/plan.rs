//! What a section's commitments need: `PlanEvoSnapshotDependencies` and the context checks before
//! it.

use std::collections::{BTreeMap, BTreeSet};

use dash_consensus::deployments::info::BURIED_ORDER;
use dash_consensus::{BlockId, ChainAncestry as _};
use dash_dml::snapshot::BootstrapWork;
use dash_evo::llmq::WORK_DIFF_DEPTH;
use dash_params::{BuriedDeployment, LlmqParams, LlmqType};

use super::{EvoSectionFailure, Failure, SectionCx, fail, internal};

/// [`WORK_DIFF_DEPTH`] as Core's `int`.
const DEPTH: i32 = WORK_DIFF_DEPTH.cast_signed();

/// `EvoSnapshotDependencyPlan`.
#[derive(Debug, Default)]
pub(super) struct Plan {
    /// The cycles whose quarters the type's members read, ascending.
    pub(super) rotation_cycles: Vec<BlockId>,
    /// Each work block with the height of the cycle whose modifier it carries, ascending.
    pub(super) work_blocks: Vec<(BlockId, i32)>,
    pub(super) bootstrap_work: Vec<BootstrapWork>,
}

impl SectionCx<'_> {
    /// The next cycle N reads work data at or below the base once N - 8 <= B: a type enabled, or
    /// switching rotation, between the two would need inputs nothing carries.
    // Core: v24.1 evo/snapshot_chain.cpp:187 CheckNextCycleContext
    pub(super) fn check_next_cycle_context(&self) -> Result<(), Failure> {
        let base = i64::from(self.base_height);
        for (llmq_type, params) in self.params.consensus.llmq_params() {
            let interval = i64::from(params.dkg_interval);
            let next = base - base % interval + interval;
            if next - i64::from(DEPTH) > base || next - 1 == base {
                continue;
            }
            if !self.context_unchanged_until(next - 1) {
                return fail(
                    EvoSectionFailure::Disagreement,
                    format!(
                        "evo snapshot base precedes an undecidable activation context at the next \
                         {llmq_type} cycle {next}"
                    ),
                );
            }
        }
        Ok(())
    }

    /// Whether every activation input of a quorum type is the same for the block after `target` as
    /// for the block after the base.
    // Core: v24.1 evo/snapshot_chain.cpp:153 ContextUnchangedUntil
    fn context_unchanged_until(&self, target: i64) -> bool {
        let base = i64::from(self.base_height);
        let switches =
            |height: i64, offset: i64| (base + offset >= height) != (target + offset >= height);
        let quorums = i64::from(self.params.consensus.dip0024_quorums_height.to_u32());
        // `getdeploymentinfo` leaves out the IPv4 one.
        let mut buried = BURIED_ORDER.into_iter().chain([BuriedDeployment::Ipv4Optional]);
        if buried.any(|d| switches(self.deployment_height(d), 1)) || switches(quorums, 0) {
            return false;
        }
        // A state is constant within a period: the blocks up to the target's next share one unless
        // one of them starts a new period.
        let mut open = self.inputs.open_periods.iter().filter(|&&period| period > 0);
        open.all(|period| (target + 1) / period == (base + 1) / period)
    }

    /// The rotation cycle at `height`, at or below the base, if its quarter is one the ordinary
    /// computation builds and later reads.
    // Core: v24.1 evo/snapshot_chain.cpp:84 IsApplicableRotationCycle
    pub(super) fn applicable_cycle(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        height: i32,
    ) -> Result<Option<BlockId>, Failure> {
        if height % i32::from(params.dkg_interval) != 0 {
            return Ok(None);
        }
        let Some(cycle) = self.ancestor(height) else {
            return Ok(None);
        };
        let applicable = self.rotation_enabled(params, cycle)?
            && self.type_enabled(llmq_type, self.chain.prev(cycle))?;
        Ok(applicable.then_some(cycle))
    }

    /// The height of the block whose masternode list a quorum's members come from.
    // Core: v24.1 evo/snapshot_chain.cpp:367 EvoSnapshotWorkHeight
    pub(super) fn work_height(&self, params: &LlmqParams, rotation: bool, quorum: i32) -> i32 {
        if rotation {
            quorum - quorum % i32::from(params.dkg_interval) - DEPTH
        } else if self.active_after(quorum, BuriedDeployment::V20) {
            quorum - DEPTH
        } else {
            quorum
        }
    }

    // Core: v24.1 evo/snapshot_chain.cpp:374 PlanEvoSnapshotDependencies
    pub(super) fn plan(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        commitments: &[BlockId],
    ) -> Result<Plan, Failure> {
        let interval = i32::from(params.dkg_interval);
        let current = self.base_height - self.base_height % interval;
        let next = current + interval;
        let rotation = self.rotation_enabled(params, self.base)?;

        // The cycles of a rotating type, or the quorums' heights.
        let mut cycles = BTreeSet::new();
        let mut referenced = BTreeSet::new();
        for &quorum in commitments {
            let height = self.height(quorum);
            if self.ancestor(height) != Some(quorum) {
                return Err(internal("evo snapshot commitment is not an ancestor of the base"));
            }
            cycles.insert(if rotation {
                height - height % interval
            } else {
                height
            });
            referenced.insert(self.work_height(params, rotation, height));
        }
        // A type that forms no quorum at the base is carried only for its commitments.
        let enabled = self.type_enabled(llmq_type, Some(self.base))?;
        if enabled {
            cycles.extend([current, next]);
        }

        let mut plan = Plan::default();
        // Work height to the cycle whose modifier it carries: the first one stays.
        let mut work_cycles = BTreeMap::new();
        let mut add_work = |work: i32, cycle: i32| {
            if (0..=self.base_height).contains(&work) {
                work_cycles.entry(work).or_insert(cycle);
            }
        };
        if rotation {
            let mut quarters = BTreeMap::new();
            for (cycle, k) in cycles.iter().flat_map(|&cycle| [(cycle, 1), (cycle, 2), (cycle, 3)])
            {
                let height = cycle - k * interval;
                if let Some(quarter) = self.applicable_cycle(llmq_type, params, height)? {
                    quarters.insert(height, quarter);
                }
            }
            for (&height, &quarter) in &quarters {
                plan.rotation_cycles.push(quarter);
                add_work(height - DEPTH, height);
                referenced.insert(height - DEPTH);
            }
        }
        for &cycle in &cycles {
            add_work(self.work_height(params, rotation, cycle), cycle);
        }
        let block = |height| {
            self.ancestor(height).ok_or_else(|| internal("no work block at or below the base"))
        };
        for (&work, &cycle) in &work_cycles {
            plan.work_blocks.push((block(work)?, cycle));
        }
        for cycle in [current, next].into_iter().filter(|_| enabled) {
            let work = self.work_height(params, rotation, cycle);
            if work_cycles.contains_key(&work) && !referenced.contains(&work) {
                plan.bootstrap_work.push(BootstrapWork {
                    cycle_base_height: cycle,
                    work_block_hash: self.hash(block(work)?),
                });
            }
        }
        Ok(plan)
    }
}
