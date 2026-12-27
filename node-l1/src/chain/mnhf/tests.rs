use super::*;
use crate::chain::core::Schedule;
#[cfg(feature = "sut")]
use crate::chain::core::V24_HEIGHT;
use crate::chain::credit::tests::world;

/// Every cut holds the signal for V24's old bit, mined at 650 (the recorder's
/// `v24_signal_height`), and no other.
#[test]
fn every_cut_holds_v24s_signal_at_650() {
    for schedule in [Schedule::S3, Schedule::S5, Schedule::S5a] {
        let Some(w) = world(schedule) else {
            return;
        };
        let signalled = signals(&w, w.tip);
        assert_eq!(signalled, BTreeMap::from([(V24_BIT, 650)]), "{}", schedule.name());
    }
}

/// The MNHF block of `EVO_BANK`: each operator's builder in order, named as the operator,
/// found in `ConnectBlock`, and expecting its reject at that reject's census site.
#[test]
fn the_bank_holds_each_mnhf_builder_in_order() {
    use crate::chain::mutate::{EVO_BANK, Expect, Mode, Par, Site, Stage};

    let start = EVO_BANK.iter().position(|r| r.op.name == ops::OPS[0].name()).expect("the block");
    for (i, op) in ops::OPS.into_iter().enumerate() {
        assert_eq!(op as usize, i, "{}", op.name());
        let b = &EVO_BANK[start + i].op;
        assert_eq!((b.name, b.stage, b.rejects), (op.name(), Stage::Connect, &[op.reject()][..]));
        let Expect::Reject {
            reason,
            occurrence,
        } = (b.variants[0].expect)(Mode::Submit, Par::One, Site::Reg)
        else {
            panic!("{}: not a reject", op.name());
        };
        assert_eq!(reason, op.reject());
        assert!(occurrence.ends_with(&format!(":{reason}")), "{occurrence}");
    }
}

/// On S3's tip each MNHF builder adds its body to the generated block; with no side block in
/// the world, the off-chain one cannot build, and the block stays as it was.
#[test]
fn each_mnhf_builder_changes_the_generated_block() {
    use crate::chain::credit::tests::{bank_apply, generated};
    use crate::chain::mutate::EVO_BANK;

    let Some(mut w) = world(Schedule::S3) else {
        return;
    };
    let start = EVO_BANK.iter().position(|r| r.op.name == ops::OPS[0].name()).expect("the block");
    for (i, op) in ops::OPS.into_iter().enumerate() {
        let (mut plan, tag) = generated(&mut w);
        let before = plan.clone();
        let built = bank_apply(&mut w, &mut plan, tag, &EVO_BANK[start + i]);
        assert_eq!(built, op != ops::Op::QuorumHashOffChain, "{}", op.name());
        if !built {
            assert_eq!(plan.txs, before.txs, "{}", op.name());
        } else {
            assert_eq!(plan.txs[1..before.txs.len()], before.txs[1..], "{}", op.name());
            assert!(plan.txs.len() > before.txs.len(), "{}", op.name());
        }
    }
}

/// On S3's tip the kept signal builds as one signal of its bit more than the generated block,
/// and `EVO_KEPT` declares it with its census row; a signal of V24's bit, already on the
/// chain, cannot build.
#[test]
fn the_kept_signal_builds_on_s3_and_an_already_signalled_bit_does_not() {
    use crate::chain::credit::tests::{bank_apply, generated};
    use crate::chain::mutate::{EVO_BANK, EVO_KEPT, EvoCx, Expect, Mode, Par, Site};

    let Some(mut w) = world(Schedule::S3) else {
        return;
    };
    let row = EVO_BANK.iter().find(|r| r.op.name == ops::SIGNAL_NAME).expect("the bank row");
    assert!(row.op.rejects.is_empty());
    let expect = (row.op.variants[0].expect)(Mode::Submit, Par::One, Site::Reg);
    assert!(matches!(expect, Expect::Accept));
    let kept = EVO_KEPT.iter().find(|k| k.name == ops::SIGNAL_NAME).expect("declared kept");
    assert_eq!(kept.row, Some(ops::SIGNAL_ROW));
    let (mut plan, tag) = generated(&mut w);
    let before = plan.clone();
    assert!(bank_apply(&mut w, &mut plan, tag, row));
    assert_eq!(plan.txs.len(), before.txs.len() + 1);
    let tx = plan.txs.last().expect("the signal");
    assert_eq!(tx.tx_type, signal_type());
    let mut again = before.clone();
    let tip = w.tip;
    let cx = EvoCx::new(&mut w, tip, tag);
    let refused =
        ops::apply_signal(V24_BIT, &mut again, &cx).expect_err("V24's bit is on the chain");
    assert!(refused.contains("already signalled"), "{refused}");
    assert_eq!(again.txs, before.txs);
}

/// DEC-3245 (1): the MNHF quorum type is read from regtest's params, where it is LLMQ_TEST. The
/// value alone cannot tell the read from the literal, so the function's body is read too.
#[test]
fn the_mnhf_quorum_is_regtests_llmq_type_mnhf() {
    assert_eq!(mnhf_quorum(), dash_params::LlmqType::LlmqTest);
    let src = include_str!("../mnhf.rs");
    let body = src.split_once("pub fn mnhf_quorum() -> LlmqType {").expect("its definition").1;
    let body = body.split_once('}').expect("its end").0;
    assert!(body.contains(".llmq_type_mnhf") && !body.contains("LlmqTest"), "{body}");
}

/// A valid signal names the LLMQ_TEST quorum the signing-quorum helper picks for its request
/// id and carries a signature.
#[test]
fn a_valid_signal_names_the_helpers_llmq_test_quorum() {
    for schedule in [Schedule::S3, Schedule::S5, Schedule::S5a] {
        let Some(w) = world(schedule) else {
            return;
        };
        let row = signal_quorum(&w, w.tip, EVO_SHARES_BIT).expect("an LLMQ_TEST quorum");
        assert_eq!(w.quorums.rows[row].llmq_type, mnhf_quorum());
        let tx = valid_signal(&w, w.tip, EVO_SHARES_BIT).expect("a signal");
        let p = MnHardFork::decode(&mut &tx.extra_payload[..]).expect("its payload");
        assert_eq!((p.version(), p.version_bit()), (MNHF_VERSION, EVO_SHARES_BIT));
        assert_eq!(*p.quorum_hash().as_bytes(), w.quorums.rows[row].quorum_hash);
        assert_ne!(p.sig(), BlsSigBytes::from([0; 96]), "signed");
        assert!(tx.inputs.is_empty() && tx.outputs.is_empty());
    }
}

/// S3: an EVO_SHARES (bit 14) signal is accepted on both sides with every plane equal (post
/// `ehf` included) and the model holds it at its height.
#[cfg(feature = "sut")]
#[test]
fn an_evo_shares_signal_is_stored_on_both_sides() {
    use crate::chain::credit::tests::pair::Pair;
    use crate::chain::diff::Judgement;

    let Some(mut pair) = Pair::open(Schedule::S3) else {
        return;
    };
    let tip = pair.w.tip;
    let signal = valid_signal(&pair.w, tip, EVO_SHARES_BIT).expect("a signal");
    let (id, j) = pair.mine(vec![signal]);
    assert!(matches!(j, Judgement::Same(_)), "{j:?}");
    assert_eq!(pair.class(), "ok");
    let signalled = signals(&pair.w, id);
    assert_eq!(signalled.get(&EVO_SHARES_BIT), Some(&pair.w.blocks[id].height));
    let height = i32::try_from(pair.w.blocks[id].height).expect("a height");
    let ehf = pair.post().ehf.clone().expect("post ehf");
    assert!(ehf.contains(&(EVO_SHARES_BIT, height)), "post ehf: {ehf:?}");
}

/// Every MNHF operator's block on the cut's tip, on both sides: Core rejects it with the
/// operator's reason and the node judges equal. A valid side block on the tip's parent comes
/// first, for the off-chain quorum hash.
#[cfg(feature = "sut")]
#[test]
fn every_mnhf_operator_reaches_its_reject_on_both_sides() {
    use crate::chain::credit::tests::pair::Pair;
    use crate::chain::diff::Judgement;

    let mut misses = Vec::new();
    for schedule in [Schedule::S3, Schedule::S5a] {
        let Some(mut pair) = Pair::open(schedule) else {
            return;
        };
        let name = schedule.name();
        let tip = pair.w.tip;
        let parent = pair.w.blocks[tip].parent.expect("a parent");
        let (_, j) = pair.mine_on(parent, Vec::new());
        assert!(matches!(j, Judgement::Same(_)), "{name} side block: {j:?}");
        pair.w.tip = tip;
        for op in ops::OPS {
            let body = match ops::body(&pair.w, tip, op) {
                Ok(b) => b,
                Err(e) => {
                    misses.push(format!("{name} {}: not built: {e}", op.name()));
                    continue;
                }
            };
            let (_, j) = pair.mine_bad(body);
            let got = pair.class();
            let same = matches!(j, Judgement::Same(_));
            eprintln!(
                "{name} {}: {got} ({})",
                op.name(),
                if same {
                    "same"
                } else {
                    "DIFF"
                }
            );
            if got != op.reject() || !same {
                misses.push(format!(
                    "{name} {}: want {}, got {got}, {j:?}",
                    op.name(),
                    op.reject()
                ));
            }
        }
    }
    assert!(misses.is_empty(), "{misses:#?}");
}

/// Each MNHF operator's seed on S3 reaches its reject with both sides equal.
#[cfg(feature = "sut")]
#[test]
fn the_mnhf_seeds_reach_their_rejects_on_both_sides() {
    use crate::chain::credit::tests::seeds_reach;

    let ops: Vec<_> = ops::OPS.iter().map(|op| (op.name(), op.reject())).collect();
    let misses = seeds_reach(Schedule::S3, &ops);
    assert!(misses.is_empty(), "{misses:#?}");
}

/// S3's seeds of the kept signal and of its reorg, and S5's of V24's activation and of a reorg
/// across it, reach their rows.
#[cfg(feature = "sut")]
#[test]
fn the_mnhf_row_seeds_reach_their_rows() {
    use crate::chain::credit::tests::rows_reach;

    let mut misses = rows_reach(Schedule::S3, &[ops::SIGNAL_ROW, "evo.mnhf.reorg_unsignal"]);
    misses.extend(rows_reach(
        Schedule::S5,
        &["evo.mnhf.v24_activate", "evo.mnhf.reorg_across_activation"],
    ));
    assert!(misses.is_empty(), "{misses:#?}");
}

/// The MNHF rows are credited at the step that makes them: each seed without its last op still
/// reaches its row.
#[cfg(feature = "sut")]
#[test]
fn the_mnhf_rows_are_credited_at_the_step_that_makes_them() {
    use crate::chain::credit::tests::rows_reach_without_the_last_op as reach;

    let mut misses = reach(Schedule::S3, &["evo.mnhf.reorg_unsignal"]);
    misses.extend(reach(
        Schedule::S5,
        &["evo.mnhf.v24_activate", "evo.mnhf.reorg_across_activation"],
    ));
    assert!(misses.is_empty(), "{misses:#?}");
}

#[test]
fn a_core_only_run_does_not_credit_reorg_unsignal() {
    crate::chain::credit::tests::core_only_leaves_out(Schedule::S3, "evo.mnhf.reorg_unsignal");
}

/// S5: empty blocks from the cut's tip to the last one before V24 (1249), each accepted with
/// every plane equal (post `deployments` included); V24 is active for the next block from there.
#[cfg(feature = "sut")]
#[test]
fn s5_v24_activates_at_the_era_tables_height_on_both_sides() {
    use crate::chain::build::VERSION_BITS_TOP;
    use crate::chain::credit::tests::{image, pair::Pair};
    use crate::chain::diff::Judgement;

    let Some(img) = image("S5") else {
        return;
    };
    assert_eq!(img.require_era(Schedule::S5).expect("S5's era").v24_activation(), V24_HEIGHT);
    let Some(mut pair) = Pair::open(Schedule::S5) else {
        return;
    };
    assert!(pair.w.blocks[pair.w.tip].height < V24_HEIGHT - 2);
    while pair.w.blocks[pair.w.tip].height < V24_HEIGHT - 1 {
        let (id, j) = pair.mine_version(VERSION_BITS_TOP);
        assert!(matches!(j, Judgement::Same(_)), "{j:?}");
        assert_eq!(pair.class(), "ok");
        let height = pair.w.blocks[id].height;
        let deps = pair.post().deployments.as_ref().expect("post deployments");
        assert_eq!(
            deps.pointer("/deployments/v24/active").and_then(|a| a.as_bool()),
            Some(height + 1 >= V24_HEIGHT),
            "{height}"
        );
    }
}
