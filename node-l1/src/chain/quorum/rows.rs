//! The quorum family's census rows a Runner session reaches (O2b-5 §1.2, §1.3; named in
//! [`super::ops`]), read off Core's step and the world.

use std::collections::BTreeSet;

use dash_statedigest::{Kind, Record, Value as SdValue};

use super::{enabled_types, params, qc_tx_type, read_qc_payload};
use crate::chain::build::{BlockPlan, TxPlan};
use crate::chain::credit::disconnected;
use crate::chain::generate::{Planned, What};
use crate::chain::step::Step;
use crate::chain::world::World;

/// A rotated type's DKG interval on regtest: its cycle bases are its multiples.
fn cycle() -> Option<u32> {
    let rotated = enabled_types().into_iter().filter_map(params).find(|p| p.use_rotation);
    rotated.map(|p| u32::from(p.dkg_interval))
}

#[derive(Debug, Default)]
pub struct Rows {
    tip: Option<usize>,
    /// The cycle bases this session connected, by world id.
    bases: BTreeSet<usize>,
}

/// Whether one of `step`'s records (of `kind`, if given) holds an `fx` entry named `name`.
fn has_fx(step: &Step, kind: Option<Kind>, name: &str) -> bool {
    let named = |e: &SdValue| match e {
        SdValue::Arr(e) => matches!(e.first(), Some(SdValue::Str(n)) if n == name.as_bytes()),
        _ => false,
    };
    step.records.iter().any(|r| match r {
        Record::Outcome(o) if kind.is_none_or(|k| o.kind() == k) => {
            matches!(o.o().get("fx"), Some(SdValue::Arr(fx)) if fx.iter().any(named))
        }
        _ => false,
    })
}

impl Rows {
    /// The rows `p`'s step makes, Core's `step`: a kept block's need `both` (MGR DEC-3126); a
    /// refused base's, `evo.rot.cycle_base_fail_late`, the snapshot Core's failed attempt keeps.
    pub fn see(
        &mut self,
        w: &World,
        p: &Planned,
        step: &Step,
        both: bool,
        rows: &mut Vec<&'static str>,
    ) {
        let old = self.tip.replace(w.tip).unwrap_or(w.image_tip);
        if matches!(p.what, What::Block(_)) && has_fx(step, Some(Kind::Reject), "snap") {
            rows.push("evo.rot.cycle_base_fail_late");
        } else if matches!(p.what, What::Proposal { .. }) && has_fx(step, None, "snap") {
            rows.push("evo.rot.cycle_base_proposal");
        }
        if !both {
            return;
        }
        if disconnected(w, old, w.tip).any(|id| self.bases.contains(&id)) {
            rows.push("evo.rot.reorg_across_base");
        }
        let What::Block(id) = p.what else {
            return;
        };
        if null_qc(w, id) {
            rows.push("evo.qc.null_in_window");
        }
        let h = w.blocks[id].height;
        let Some(cycle) = cycle() else {
            return;
        };
        if !h.is_multiple_of(cycle) || !has_fx(step, Some(Kind::Connect), "snap") {
            return;
        }
        rows.push("evo.rot.cycle_base_connect");
        let back = |n: u32| w.ancestry(id).find(|&a| w.blocks[a].height + n * cycle == h);
        for (n, row) in [(1, "evo.rot.quarter_reuse_c1"), (2, "evo.rot.quarter_reuse_c2")] {
            if back(n).is_some_and(|b| self.bases.contains(&b)) {
                rows.push(row);
            }
        }
        self.bases.insert(id);
    }
}

/// Whether block `id` carries a null quorum commitment.
fn null_qc(w: &World, id: usize) -> bool {
    let plan = w.blocks[id].built.as_ref().and_then(|b| BlockPlan::from_block(&b.bytes).ok());
    let null = |t: &TxPlan| read_qc_payload(&t.extra_payload).is_some_and(|(_, qc)| qc.is_null());
    plan.is_some_and(|b| b.txs.iter().any(|t| t.tx_type == qc_tx_type() && null(t)))
}

#[cfg(all(test, feature = "sut"))]
mod tests;
