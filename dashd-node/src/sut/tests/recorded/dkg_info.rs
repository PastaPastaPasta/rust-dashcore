//! BL-1053: `quorum dkginfo` over the node's chain slot, on the recorded
//! `feature_llmq_rotation.py` chain (V20 at 300, the rotated `llmq_test_dip0024` and the
//! non-rotated `llmq_test` and `llmq_test_platform`), and on a chain mined from the node's own
//! templates with V20 at 10, whose first rotated cycle after genesis has no earlier snapshot row.

use dash_consensus::ChainAncestry as _;
use dash_dml::ProTxHash;
use dash_params::LlmqType;
use dash_types::Numeric as _;
use dashd_rpc::UniValue;
use dashd_rpc::evo::{DkgInfoFacts, DkgParticipation, DkgRole, NodeEvo as _};
use dashd_rpc::protocol::RpcError;

use super::*;
use crate::rpc::ChainSlot;
use crate::rpc::evo::DkgStatusSource;

const TEST: u8 = 100;
const ROTATED: u8 = 103;
const PLATFORM: u8 = 106;

/// A DKG context: an active masternode's proTxHash (null before its `Init`) or, without one, an
/// observer.
struct Context(Option<[u8; 32]>);

impl DkgStatusSource for Context {
    fn debug_json(&self, _: i32) -> UniValue {
        UniValue::new_object()
    }

    fn active_pro_tx(&self) -> Option<[u8; 32]> {
        self.0
    }

    fn connected_pro_txs(&self) -> Vec<([u8; 32], String)> {
        Vec::new()
    }

    fn all_members_connected(&self, _: LlmqType) -> bool {
        false
    }
}

/// The node's chain slot over V, with `context` as step 7c sets it.
fn slot(sut: &NodeSut, context: Option<Context>) -> Arc<ChainSlot> {
    let chain = sut.steps.chain().unwrap();
    let slot = Arc::new(ChainSlot::default());
    slot.attach(chain.handle(), chain.signals(), None, None, None);
    if let Some(context) = context {
        slot.set_dkg_status(Arc::new(context));
    }
    slot
}

/// `quorum dkginfo` with `params` through the node's command table over `slot`.
fn dkginfo(sut: &NodeSut, slot: &Arc<ChainSlot>, params: &str) -> Result<String, String> {
    let table = crate::rpc::command_table(
        &sut.params.chain,
        &Arc::new(crate::logging::Logger::new()),
        &sut.shutdown,
        sut.clock(),
        (true, &crate::scheduler::Scheduler::new()),
        slot,
        &Arc::default(),
        &Arc::default(),
        &Arc::default(),
        Default::default(),
        sut.net_dir().expect("the network datadir"),
    );
    table.start();
    table.set_warmup_finished();
    let request = dashd_rpc::request::JsonRpcRequest {
        method: "quorum dkginfo".into(),
        params: UniValue::read(params.as_bytes()).expect("JSON params"),
        ..Default::default()
    };
    let reply = table.execute(&request).map(|v| v.write()).map_err(|e| e.to_object().write());
    table.interrupt();
    reply
}

/// Each entry as (type, index, quorum height, blocks until start, participation).
fn entries(facts: &DkgInfoFacts) -> Vec<(u8, i32, i32, i32, DkgParticipation)> {
    facts
        .upcoming
        .iter()
        .map(|e| {
            (
                e.llmq_type,
                e.quorum_index,
                e.quorum_height,
                e.blocks_until_start,
                e.participation.clone(),
            )
        })
        .collect()
}

/// The proTxHashes of the list at `height` of the node's active chain.
fn listed(sut: &NodeSut, height: u32) -> Vec<ProTxHash> {
    let chain = sut.chain().unwrap();
    let read = chain.query(move |q| {
        let (tip, _) = q.chain.private_tip().unwrap();
        let at = q.chain.ancestor(tip.id, height).unwrap();
        q.evo_view().list_for_block(at).unwrap().iter().map(|m| m.pro_tx_hash).collect()
    });
    read.recv().unwrap()
}

/// `ComputeQuorumMembersFromWorkBlock(type, work, quorum_height)`, and the members of the
/// quorum based at `base` once it is mined, at the node's tip.
fn members(
    sut: &NodeSut,
    llmq_type: u8,
    work: u32,
    quorum_height: i32,
    base: Option<u32>,
) -> (Option<Vec<ProTxHash>>, Option<Vec<ProTxHash>>) {
    let chain = sut.chain().unwrap();
    let read = chain.on_v(move |on_v, q| {
        let (tip, _) = q.chain.private_tip().unwrap();
        let llmq_type = LlmqType::from_base(llmq_type);
        let work = q.chain.ancestor(tip.id, work).unwrap();
        let hashes = |m: &[Arc<dash_dml::Dmn>]| m.iter().map(|m| m.pro_tx_hash).collect();
        let bind = q.bind(on_v);
        let predicted = bind.members_from_work_block(llmq_type, work, quorum_height).unwrap();
        let actual = base.map(|base| {
            let base = q.chain.ancestor(tip.id, base).unwrap();
            hashes(&bind.members(llmq_type, base, false).unwrap())
        });
        (predicted.map(|m| hashes(&m)), actual)
    });
    read.recv().unwrap()
}

/// `next_dkg`, the gate, and `upcoming_dkgs` before V20 at the work block, with the work block not
/// yet mined, and with the membership known: what each masternode listed at the work block reads
/// as `isMember` is the quorum `ComputeQuorumMembersFromWorkBlock` predicts, which is the quorum
/// the chain then forms, rotated and not.
// Core: v24.0.2 src/rpc/quorums.cpp:1007-1175
#[cfg(feature = "dkg-runtime")]
#[test]
fn dkginfo_on_the_recorded_rotation_chain() {
    use DkgParticipation::{Known, PreV20};

    let run = Recording::open("feature_llmq_rotation");
    let dir = tempfile::tempdir().unwrap();
    let mut sut = run.node(dir.path(), &["-assumevalid=0"], ui());
    imported(&mut sut);
    let observer = slot(&sut, Some(Context(None)));
    let neither = slot(&sut, None);
    let probe = ProTxHash::from([0xee; 32]);
    let at = |h: usize| {
        assert_eq!(observer.dkg_info(None).unwrap().active_dkgs, 0, "{h}");
        observer.dkg_info(Some(probe)).unwrap()
    };
    let work_hash = |h: usize| run.blocks[h].hash();
    let mut checked = 0;
    for h in 1..run.blocks.len() {
        connect(&sut, &run, h);
        match h {
            264 => {
                let facts = at(h);
                assert_eq!(facts.active_dkgs, 3, "each type's index 0, unknown before V20");
                assert_eq!(facts.next_dkg, 1);
                assert_eq!(entries(&facts), [(ROTATED, 1, 265, 1, PreV20)]);
            }
            // A Commit phase ends 5 phases of 2 blocks after its own index's start block.
            273 => assert_eq!(at(h).active_dkgs, 4),
            274 => assert_eq!(at(h).active_dkgs, 1, "the rotated index 1, from 265"),
            275 => {
                let facts = at(h);
                assert_eq!(facts.active_dkgs, 0);
                assert_eq!(facts.next_dkg, 24 - 11);
                assert_eq!(entries(&facts), []);
            }
            280 => {
                let facts = at(h);
                assert_eq!(facts.next_dkg, 8);
                assert_eq!(
                    entries(&facts),
                    [
                        (TEST, 0, 288, 8, PreV20),
                        (ROTATED, 0, 288, 8, PreV20),
                        (ROTATED, 1, 289, 9, PreV20),
                        (PLATFORM, 0, 288, 8, PreV20),
                    ]
                );
            }
            290 => assert_eq!(at(h).next_dkg, 1),
            291 => assert_eq!(at(h).next_dkg, 21),
            428 => {
                let facts = at(h);
                assert_eq!((facts.active_dkgs, facts.next_dkg), (0, 4));
                let known = Known {
                    is_member: false,
                    work_height: 424,
                    work_hash: work_hash(424),
                };
                assert_eq!(
                    entries(&facts),
                    [
                        (TEST, 0, 432, 4, known.clone()),
                        (ROTATED, 0, 432, 4, known.clone()),
                        (ROTATED, 1, 433, 5, known.clone()),
                        (PLATFORM, 0, 432, 4, known),
                    ]
                );
                let mut member = std::collections::BTreeMap::new();
                for pro_tx in listed(&sut, 424) {
                    let facts = observer.dkg_info(Some(pro_tx)).unwrap();
                    for e in facts.upcoming {
                        let Known {
                            is_member,
                            work_height: 424,
                            ..
                        } = e.participation
                        else {
                            panic!("{e:?}");
                        };
                        if is_member {
                            member.entry((e.llmq_type, e.quorum_height)).or_insert_with(Vec::new);
                            member.get_mut(&(e.llmq_type, e.quorum_height)).unwrap().push(pro_tx);
                        }
                    }
                }
                let mut predicted = Vec::new();
                for (t, height) in [(TEST, 432), (ROTATED, 432), (ROTATED, 433), (PLATFORM, 432)] {
                    let (from_work, _) = members(&sut, t, 424, height, None);
                    let mut from_work = from_work.expect("predicted");
                    from_work.sort_unstable();
                    let mut read = member.remove(&(t, height)).unwrap_or_default();
                    read.sort_unstable();
                    // `llmq_test_platform` takes only evo nodes, which the run registers none of.
                    assert_eq!(read.is_empty(), t == PLATFORM, "{t} {height}: {read:?}");
                    assert_eq!(read, from_work, "{t} {height}");
                    predicted.push((t, height, from_work));
                }
                assert!(member.is_empty(), "{member:?}");
                // Mined once the bases connect.
                for h in 429..=433 {
                    connect(&sut, &run, h);
                }
                for (t, height, from_work) in predicted {
                    let (_, actual) = members(&sut, t, 424, height, Some(height as u32));
                    let mut actual = actual.unwrap();
                    actual.sort_unstable();
                    assert_eq!(actual, from_work, "{t} {height}: the quorum formed");
                }
                // What each masternode reads as `active_dkgs` until the last Commit phase ends.
                for h in 433..=443 {
                    if h > 433 {
                        connect(&sut, &run, h);
                    }
                    let mut quorums = Vec::new();
                    for (t, base) in [(TEST, 432), (ROTATED, 432), (ROTATED, 433), (PLATFORM, 432)]
                    {
                        if h < base + 10 {
                            quorums.push(members(&sut, t, 424, base as i32, Some(base as u32)).1);
                        }
                    }
                    assert_eq!(quorums.len(), [4, 1, 0][usize::max(h, 441) - 441], "{h}");
                    let mut seen = 0;
                    for pro_tx in listed(&sut, 424) {
                        let member =
                            quorums.iter().flatten().filter(|m| m.contains(&pro_tx)).count();
                        let active = observer.dkg_info(Some(pro_tx)).unwrap().active_dkgs;
                        assert_eq!(active, member, "{h} {pro_tx}");
                        seen += active;
                    }
                    assert_eq!(seen > 0, h < 443, "{h}");
                    assert_eq!(at(h).active_dkgs, 0, "{h}: not listed");
                }
                checked += 1;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(checked, 1, "the known entries were reached");
    let gate = RpcError::new(-32603, "Only available in masternode or watch-only mode.");
    let gate = gate.to_object().write();
    assert_eq!(dkginfo(&sut, &neither, "[]"), Err(gate.clone()));
    assert_eq!(dkginfo(&sut, &neither, r#"["xx"]"#), Err(gate));
    assert_eq!(neither.dkg_role(), Ok(DkgRole::Neither));
    observer.detach();
    neither.detach();
}

/// The JSON of an observer, of a masternode before and after its `Init`, and of an explicit
/// proTxHash: no `proTxHash` and no `upcoming_dkgs` without one.
// Core: v24.0.2 src/rpc/quorums.cpp:1085-1173
#[cfg(feature = "dkg-runtime")]
#[test]
fn dkginfo_answers_for_each_context() {
    let run = Recording::open("feature_llmq_rotation");
    let dir = tempfile::tempdir().unwrap();
    let mut sut = run.node(dir.path(), &["-assumevalid=0"], ui());
    imported(&mut sut);
    for h in 1..=428 {
        connect(&sut, &run, h);
    }
    let member = {
        let observer = slot(&sut, Some(Context(None)));
        let found = listed(&sut, 424).into_iter().find(|pro_tx| {
            let facts = observer.dkg_info(Some(*pro_tx)).unwrap();
            facts.upcoming.iter().any(|e| {
                e.llmq_type == TEST
                    && matches!(
                        e.participation,
                        DkgParticipation::Known {
                            is_member: true,
                            ..
                        }
                    )
            })
        });
        observer.detach();
        found.expect("a member of the next llmq_test quorum")
    };
    let hex = member.to_string();
    let bare = r#"{"active_dkgs":0,"next_dkg":4}"#;
    let work = run.blocks[424].hash();
    let known = |m: bool| {
        format!(r#""known":true,"isMember":{m},"workBlockHeight":424,"workBlockHash":"{work}""#)
    };
    let full = |pro_tx: &str, m: bool| {
        format!(
            concat!(
                r#"{{"active_dkgs":0,"next_dkg":4,"proTxHash":"{p}","upcoming_dkgs":["#,
                r#"{{"llmqType":100,"quorumIndex":0,"quorumHeight":432,"blocksUntilStart":4,{k}}},"#,
                r#"{{"llmqType":103,"quorumIndex":0,"quorumHeight":432,"blocksUntilStart":4,"#
            ),
            p = pro_tx,
            k = known(m),
        )
    };
    let observer = slot(&sut, Some(Context(None)));
    let before_init = slot(&sut, Some(Context(Some([0; 32]))));
    let own = slot(&sut, Some(Context(Some(*member.as_bytes()))));
    assert_eq!(observer.dkg_role(), Ok(DkgRole::Observer));
    assert_eq!(before_init.dkg_role(), Ok(DkgRole::Masternode(ProTxHash::from([0; 32]))));
    assert_eq!(own.dkg_role(), Ok(DkgRole::Masternode(member)));
    let other = "ee".repeat(32);
    let given = format!(r#"["{hex}"]"#);
    for (slot, args, answer) in [
        (&observer, "[]", None),
        (&observer, r#"[""]"#, None),
        (&before_init, "[]", None),
        (&before_init, r#"[""]"#, None),
        (&observer, &given, Some((hex.as_str(), true))),
        (&before_init, &given, Some((hex.as_str(), true))),
        (&own, "[]", Some((hex.as_str(), true))),
        (&own, r#"[""]"#, Some((hex.as_str(), true))),
        (&own, &format!(r#"["{other}"]"#), Some((other.as_str(), false))),
        (&own, &format!(r#"["{}"]"#, "0".repeat(64)), None),
    ] {
        let reply = dkginfo(&sut, slot, args).unwrap();
        match answer {
            None => assert_eq!(reply, bare, "{args}"),
            Some((pro_tx, m)) => {
                assert!(reply.starts_with(&full(pro_tx, m)), "{args}: {reply}");
                assert!(reply.ends_with("}]}"), "{reply}");
            }
        }
    }
    let error = RpcError::new(-8, "proTxHash must be of length 64 (not 2, for 'xx')");
    assert_eq!(dkginfo(&sut, &own, r#"["xx"]"#), Err(error.to_object().write()));
    for slot in [observer, before_init, own] {
        slot.detach();
    }
}

/// On a chain mined with V20 at 10, the rotated cycle at 72 predicts from the work block at 64,
/// past V20, but its third earlier cycle is genesis, which has no snapshot row: Core cannot
/// predict it, while the non-rotated types' quorums at 72 are known.
// Core: v24.0.2 src/rpc/quorums.cpp:1145-1155, src/llmq/utils.cpp:588-631
#[cfg(feature = "dkg-runtime")]
#[test]
fn dkginfo_without_an_earlier_snapshot_row_cannot_predict_a_rotated_quorum() {
    use DkgParticipation::{Known, NoPrediction};

    let dir = tempfile::tempdir().unwrap();
    let sut = sut(
        dir.path(),
        &["-dip3params=2:2", "-testactivationheight=v20@10", "-testactivationheight=mn_rr@10"],
    );
    super::super::ch8_1::mine(&sut, 66);
    let observer = slot(&sut, Some(Context(None)));
    let facts = observer.dkg_info(Some(ProTxHash::from([0xee; 32]))).unwrap();
    let work_hash = sut.chain().unwrap().query(|q| {
        let (tip, _) = q.chain.private_tip().unwrap();
        q.chain.header(q.chain.ancestor(tip.id, 64).unwrap()).hash
    });
    let known = Known {
        is_member: false,
        work_height: 64,
        work_hash: work_hash.recv().unwrap(),
    };
    assert_eq!(
        entries(&facts),
        [
            (TEST, 0, 72, 6, known.clone()),
            (ROTATED, 0, 72, 6, NoPrediction),
            (ROTATED, 1, 73, 7, NoPrediction),
            (PLATFORM, 0, 72, 6, known),
        ]
    );
    let (from_work, _) = members(&sut, ROTATED, 64, 72, None);
    assert_eq!(from_work, None);
    let active = || observer.dkg_info(Some(ProTxHash::from([0xee; 32]))).unwrap().active_dkgs;
    assert_eq!(active(), 0);
    super::super::ch8_1::mine(&sut, 6);
    assert_eq!(active(), 1, "the rotated session at 72, which cannot be predicted");
    super::super::ch8_1::mine(&sut, 1);
    assert_eq!(active(), 2);
    observer.detach();
}

/// At 66 the block before the cycle at 72 isn't there yet, so Core decides by the cycle's height
/// alone: a rotated quorum at 72 is known when DIP0024 starts there, and not when it starts later.
// Core: v24.1.0-rc.3 src/rpc/quorums.cpp:1051-1067
#[cfg(feature = "dkg-runtime")]
#[test]
fn dkginfo_knows_a_rotated_quorum_from_the_cycle_where_dip0024_starts() {
    for (dip0024, expected) in [(72, vec![(0, 72), (1, 73)]), (73, vec![])] {
        let dir = tempfile::tempdir().unwrap();
        let dip0024 = format!("-testactivationheight=dip0024@{dip0024}");
        let sut =
            sut(dir.path(), &["-dip3params=2:2", "-testactivationheight=v20@10", dip0024.as_str()]);
        super::super::ch8_1::mine(&sut, 66);
        let observer = slot(&sut, Some(Context(None)));
        let facts = observer.dkg_info(Some(ProTxHash::from([0xee; 32]))).unwrap();
        let rotated: Vec<_> = entries(&facts)
            .into_iter()
            .filter(|entry| entry.0 == ROTATED)
            .map(|entry| (entry.1, entry.2))
            .collect();
        assert_eq!(rotated, expected, "{dip0024}");
        observer.detach();
    }
}
