//! BL-1408: `masternode count`, `masternode status`, `getgovernanceinfo` and a plain `protx list`
//! read the masternodes of the tip without a turn on V, and read what V has. So do
//! `getblockchaininfo`, and `masternodelist` once V has read its collaterals' scripts (BL-1507).

use dash_dml::{MnList, ProTxHash};
use dashd_rpc::blockchain::NodeChainState as _;
use dashd_rpc::evo::{EvoError, MnListRequest, MnListType, NodeEvo as _};
use dashd_rpc::governance::GovernanceChainRead as _;
use dashd_rpc::masternode::NodeMasternode as _;

use super::*;
use crate::rpc::ChainSlot;
use crate::rpc::cl_reads_tests::hold_v;
use crate::rpc::evo::protx::published_list;

/// The masternodes, in the list's order, with all of their state.
fn text(list: &MnList) -> Vec<String> {
    list.iter().map(|dmn| format!("{dmn:?}")).collect()
}

fn plain(height: Option<i32>) -> MnListRequest {
    MnListRequest::Height {
        height,
        mn_type: MnListType::Registered,
        detailed: false,
    }
}

/// What the calls read of the tip at `height`, whose block is `hash`, is `list`.
fn reads(slot: &ChainSlot, height: i32, hash: BlockHash, list: &MnList) {
    assert_eq!(text(&slot.tip_list().unwrap()), text(list), "{height}");
    let (tip_height, governance) = slot.tip().unwrap();
    assert_eq!((tip_height, text(&governance)), (height, text(list)));
    for asked in [None, Some(height)] {
        let at = slot.mn_list(plain(asked)).unwrap();
        assert_eq!((at.height, at.block, at.tip_height), (height, hash, height));
        assert_eq!(text(&at.list), text(list), "{height}");
    }
    for dmn in list.iter() {
        let found = slot.tip_mn(&dmn.pro_tx_hash).unwrap().expect("listed");
        assert_eq!(format!("{found:?}"), format!("{dmn:?}"));
    }
    assert!(slot.tip_mn(&ProTxHash::from([0xee; 32])).unwrap().is_none());
}

/// What `masternodelist` and `getblockchaininfo` read of the tip.
fn details(slot: &ChainSlot) -> String {
    let tip = slot.tip_details().unwrap();
    let (scripts, times) = (&tip.collateral_scripts, &tip.paid_times);
    assert!(tip.list.iter().all(|dmn| scripts.contains_key(&dmn.pro_tx_hash)));
    let listed: Vec<_> = tip.list.iter().map(|dmn| &scripts[&dmn.pro_tx_hash]).collect();
    let info = slot.chain_state().expect("attached").tip_info().unwrap();
    let of_list = (tip.tip_height, tip.superblock_cycle, text(&tip.list));
    format!("{of_list:?} {listed:?} {times:?} {info:?}")
}

#[test]
fn the_tips_masternodes_do_not_wait_for_v() {
    let run = Recording::open("feature_llmq_rotation");
    let dir = tempfile::tempdir().unwrap();
    let mut sut = run.node(dir.path(), &["-assumevalid=0"], ui());
    imported(&mut sut);
    let chain = sut.steps.chain().unwrap();
    let slot = Arc::new(ChainSlot::default());
    // Without the chain's parameters every read takes a turn on V.
    let by_v = ChainSlot::default();
    let coins = sut.steps.coins_cell().map(|c| crate::rpc::coins_read(Arc::clone(c)));
    for slot in [&*slot, &by_v] {
        slot.attach(chain.handle(), chain.signals(), None, None, coins.clone());
    }
    let table = crate::rpc::command_table(
        &sut.params.chain,
        &Arc::new(crate::logging::Logger::new()),
        &sut.shutdown,
        sut.clock(),
        (true, &crate::scheduler::Scheduler::new()),
        &slot,
        &Arc::default(),
        &Arc::default(),
        &Arc::default(),
        Default::default(),
        sut.net_dir().expect("the network datadir"),
    );
    table.start();
    table.set_warmup_finished();
    assert_eq!(slot.mn_list(plain(None)).unwrap_err(), EvoError::InvalidHeight, "genesis");

    // V's own lists at its tip and at the block before it.
    let of_v = || {
        let read = sut.chain().unwrap().query(|q| {
            let (tip, _) = q.chain.private_tip().unwrap();
            let before = q.chain.ancestor_private(tip.height - 1).unwrap();
            let lists = [tip.id, before].map(|id| q.evo_view().list_for_block(id).unwrap());
            (tip.height as i32, tip.hash, lists)
        });
        read.recv().unwrap()
    };
    let check = || {
        let (height, hash, [list, before]) = of_v();
        let at = slot.mn_list(plain(Some(height - 1)));
        match height {
            1 => assert_eq!(at.unwrap_err(), EvoError::InvalidHeight),
            _ => assert_eq!(text(&at.unwrap().list), text(&before), "{height}"),
        }
        let past = slot.mn_list(plain(Some(height + 1)));
        assert_eq!(past.unwrap_err(), EvoError::InvalidHeight, "{height}");

        let expected = details(&by_v);
        assert_eq!(details(&slot), expected, "{height}");
        let release = hold_v(sut.chain().unwrap());
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (list, slot, expected) = (&list, &slot, &expected);
            scope.spawn(move || {
                reads(slot, height, hash, list);
                assert_eq!(details(slot), *expected, "{height}");
                let _ = done.send(());
            });
            let waited = answered.recv_timeout(std::time::Duration::from_secs(60));
            drop(release);
            assert!(waited.is_ok(), "{height}: a read failed or waited for V");
        });
        list.len()
    };
    let mut sizes = BTreeSet::new();
    for h in 1..run.blocks.len() {
        connect(&sut, &run, h);
        sizes.insert(check());
    }
    assert!(sizes.len() > 2, "the list grew: {sizes:?}");
    let last = run.blocks.last().unwrap().hash();
    sut.chain().unwrap().invalidate_block(last).recv().expect("V").expect("in the index");
    check();

    // A list that is not of the tip is not `protx list`'s: V reads that one.
    let view = sut.chain().unwrap().view();
    let height = view.snap.tip.tip_height as i32;
    assert!(published_list(&view, None, 0).is_some());
    let before = view.snap.active.at(view.snap.tip.tip_height - 1);
    for dmn_tip in [None, before] {
        let mut behind = dashd_chainstate::chain::ChainView::clone(&view);
        behind.dmn_tip = dmn_tip;
        for asked in [None, Some(height)] {
            assert!(published_list(&behind, asked, 0).is_none(), "{dmn_tip:?}");
        }
    }
    slot.detach();
    assert_eq!(slot.tip_list().unwrap_err(), EvoError::Unavailable);
    assert!(slot.tip().is_none());
    table.interrupt();
}

/// Blocks that take a masternode off the list and register another, then a reorg back over both,
/// one block at a time and at once, and forward again: `masternodelist` and `getblockchaininfo`
/// read what V has, whether the slot read every tip before or only some.
#[test]
fn a_reorg_over_a_removed_and_a_registered_masternode_reads_what_v_has() {
    let run = Recording::open("feature_dip3_deterministicmns");
    let dir = tempfile::tempdir().unwrap();
    let mut sut = run.node(dir.path(), &["-assumevalid=0"], ui());
    imported(&mut sut);
    let chain = sut.steps.chain().unwrap();
    // Without the chain's parameters every read takes a turn on V.
    let slots: [ChainSlot; 3] = Default::default();
    let [always, seldom, by_v] = &slots;
    let coins = sut.steps.coins_cell().map(|c| crate::rpc::coins_read(Arc::clone(c)));
    for slot in &slots {
        slot.attach(chain.handle(), chain.signals(), None, None, coins.clone());
    }
    for slot in [always, seldom] {
        slot.set_params(&sut.params.chain);
    }
    let v = sut.chain().unwrap();
    let height = || v.view().snap.tip.tip_height as usize;
    let listed = |slot: &ChainSlot| -> BTreeSet<ProTxHash> {
        slot.tip_details().unwrap().list.iter().map(|dmn| dmn.pro_tx_hash).collect()
    };
    let check = |slots: &[&ChainSlot]| {
        for slot in slots {
            assert_eq!(details(slot), details(by_v), "{}", height());
        }
    };

    let mut lists = vec![BTreeSet::new()];
    for h in 1..run.blocks.len() {
        connect(&sut, &run, h);
        check(&[always]);
        lists.push(listed(by_v));
    }
    check(&[seldom]);
    let last = lists.len() - 1;
    let changed = |gone: bool| {
        let by = |h: &usize| {
            let (from, to) = if gone {
                (h - 1, *h)
            } else {
                (*h, h - 1)
            };
            lists[from].difference(&lists[to]).next().is_some()
        };
        (1..=last).rev().find(by).expect("a change")
    };
    let first = changed(true).min(changed(false));
    assert!(lists[first - 1].iter().any(|mn| !lists[last].contains(mn)), "one left");
    assert!(lists[last].iter().any(|mn| !lists[first - 1].contains(mn)), "one came");

    let invalidate = |h: usize| {
        v.invalidate_block(run.blocks[h].hash()).recv().expect("V").expect("in the index");
        assert_eq!(height(), h - 1);
        assert_eq!(listed(always), lists[h - 1], "{h}");
    };
    let reconsider = |h: usize| {
        v.reconsider_block(run.blocks[h].hash(), false).recv().expect("V").expect("in the index");
        assert_eq!(height(), last);
        assert_eq!(listed(always), lists[last]);
    };
    for h in (first..=last).rev() {
        invalidate(h);
        check(&[always]);
    }
    check(&[seldom]);
    reconsider(first);
    check(&[always, seldom]);
    invalidate(first);
    check(&[seldom, always]);
    reconsider(first);
    check(&[seldom, always]);
}
