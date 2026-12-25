//! `CDeterministicMNManager::UndoBlock`'s line at the DIP3 enforcement height, over `NodeEvo`.

use std::sync::{Arc, Mutex};

use dash_consensus::Block;
use dash_params::{ChainOption, ChainParamsBuilder, ChainSetup, Network, Release};

use super::node_evo::{Evo, at, attempt_facade, node_evo};
use super::node_evo_lists::Scratch;
use super::support::{Mined, Rig, branch, install_accept_log, levels_on, with_tip_cx};
use crate::chain::{AttemptOrigin, ConnectCx, EvoTarget, Fatal, VContext, ViewTarget};
use crate::connect::{AttemptId, BlockAt, EvoHooks as _};

/// `CDeterministicMNManager::UndoBlock`'s line at the DIP3 enforcement height
/// (`evo/deterministicmns.cpp:811-814` at v24.0.0).
const DIP3_NOT_ENFORCED: &str =
    "CDeterministicMNManager::UndoBlock -- DIP3 is not enforced anymore. nHeight=2";

/// Regtest with `-dip3params=2:2`.
fn dip3_at_2() -> Arc<ChainSetup> {
    let p = ChainParamsBuilder::new(Network::Regtest, Release::V24_0)
        .arg(ChainOption::Dip3Params, "2:2")
        .build()
        .expect("dip3params");
    Arc::new(p)
}

/// VerifyDB's scratch undo of `block`.
fn walk_undo(
    evo: &mut Evo,
    vcx: &mut VContext,
    cx: &ConnectCx<'_>,
    p: &ChainSetup,
    scratch: &mut Scratch,
    block: &Block,
    at: &BlockAt,
) -> Result<(), Fatal> {
    let facade = attempt_facade(p);
    let (origin, view) = (AttemptOrigin::VerifyDb, ViewTarget::Scratch(&mut *scratch));
    let mut att = evo.begin_attempt(&facade, vcx, cx, AttemptId::next(), origin, &view)?;
    evo.mark_disconnect(&mut att);
    let mut target = EvoTarget::Scratch(&mut scratch.evo);
    evo.begin_tx(&mut att, &mut target)?;
    evo.bls_ctx(&mut att, &mut target, p, at);
    let _ = evo.undo_special_txs(&mut att, &mut target, block, at);
    let _ = evo.finish_attempt(att);
    evo.rollback_tx(&mut target);
    Ok(())
}

/// CH5-1b-1 (OD-CP-274, L1): H9's undo of the DIP3 enforcement height logs Core's line once, at
/// info (`LogPrintf`), on the tip's disconnect into the active layer and on VerifyDB's undo into
/// a scratch layer alike; the undo of the block below it logs nothing.
// Core: evo/deterministicmns.cpp:811-814, evo/specialtxman.cpp:1061-1094 at v24.0.0
#[test]
fn the_enforcement_heights_undo_logs_cores_line_on_the_tip_and_scratch_paths() {
    install_accept_log();
    let p = super::support::regtest();
    let genesis = Mined::genesis(&p);
    let blocks = branch(&p, &genesis, 2, 199);
    let rig = Rig::new();
    rig.headers(&blocks);
    let ids = rig.ids(&blocks);
    let gid = rig.id(&genesis);
    let out = Arc::new(Mutex::new(None));
    let seen = out.clone();
    rig.on_v(move |v| {
        let thread = std::thread::current().id();
        let count = || levels_on(thread, DIP3_NOT_ENFORCED);
        let r = with_tip_cx(v, |vcx, cx| -> Result<_, Fatal> {
            let p = dip3_at_2();
            let at1 = at(&blocks[0], ids[0], gid);
            let at2 = at(&blocks[1], ids[1], ids[0]);
            let mut facts = Vec::new();

            let (mut evo, _, _) = node_evo(&p);
            let before = count();
            let facade = attempt_facade(&p);
            let mut att = evo.begin_attempt(
                &facade,
                vcx,
                cx,
                AttemptId::next(),
                AttemptOrigin::Tip,
                &ViewTarget::Active,
            )?;
            evo.mark_disconnect(&mut att);
            let mut target = EvoTarget::Active;
            evo.begin_tx(&mut att, &mut target)?;
            evo.bls_ctx(&mut att, &mut target, &p, &at2);
            let _ = evo.undo_special_txs(&mut att, &mut target, &blocks[1].block, &at2);
            let _ = evo.finish_attempt(att);
            evo.rollback_tx(&mut target);
            let tip = count();
            facts.push(("the tip's undo of 2", tip.len() == before.len() + 1));
            facts.push(("at info", tip.last() == Some(&tracing::Level::INFO)));

            let (mut evo, layer, _) = node_evo(&p);
            let mut scratch = Scratch::over(layer.scratch());
            walk_undo(&mut evo, vcx, cx, &p, &mut scratch, &blocks[1].block, &at2)?;
            facts.push(("the walk's undo of 2", count().len() == tip.len() + 1));
            walk_undo(&mut evo, vcx, cx, &p, &mut scratch, &blocks[0].block, &at1)?;
            facts.push(("the walk's undo of 1", count().len() == tip.len() + 1));
            Ok(facts)
        })?;
        *seen.lock().expect("seen") = Some(r);
        Ok(())
    });
    let facts = out.lock().expect("out").take().expect("V ran it");
    let failed: Vec<_> = facts.iter().filter(|(_, ok)| !ok).collect();
    assert!(failed.is_empty(), "{failed:?}");
}
