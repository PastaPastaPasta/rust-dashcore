//! BL-648 T1: dashd v24.0.0's recorded V19-window chains (`tests/data/v19-window`, PROVENANCE.md)
//! over the node's connector, with V19 above height 1 and DIP0003 active.
//!
//! - R1: V19 at 212, ChainLocks off, ProTxs of both versions around it, and a side branch S off
//!   208 that crosses V19 at its own 211 (B, the last block processed under legacy).
//! - R3 (BL-839): V19 at 150, ChainLocks and DKG off. A legacy masternode's ProUpServTx v1 at 150
//!   and another's ProUpRevTx v1 at 151, each signed under the basic scheme in the legacy
//!   encoding. `serv-refused.txt` and `rev-refused.txt` are those blocks carrying the same payloads
//!   signed under legacy (as dashd's RPC writes v1 payloads), which dashd refuses with
//!   `bad-protx-sig`.

use std::collections::BTreeMap;
use std::sync::Arc;

use dash_consensus::BlsCtx;
use dash_dml::MnList;
use dash_dml::netinfo::{is_empty, primary};
use dash_params::{ChainOption, ChainParamsBuilder, ChainSetup, Network, Release};
use serde_json::{Value, json};

use super::evo_chain::{Kept, decode, linked, recorded_config_on};
use super::evo_chain_cl::submit_verdict;
use super::support::{Mined, Rig, RigConfig, install_accept_log, lines_on};

pub(super) const R1_CHAIN: &str = include_str!("../../../tests/data/v19-window/r1/chain.txt");
const R1_FORK: &str = include_str!("../../../tests/data/v19-window/r1/fork.txt");
pub(super) const R1_SUMMARY: &str = include_str!("../../../tests/data/v19-window/r1/summary.json");
pub(super) const R3_CHAIN: &str = include_str!("../../../tests/data/v19-window/r3/chain.txt");
const R3_SERV_REFUSED: &str = include_str!("../../../tests/data/v19-window/r3/serv-refused.txt");
const R3_REV_REFUSED: &str = include_str!("../../../tests/data/v19-window/r3/rev-refused.txt");
pub(super) const R3_SUMMARY: &str = include_str!("../../../tests/data/v19-window/r3/summary.json");

/// R1's fork point P: S's first block is P + 1.
const R1_P: u32 = 208;
/// R1's M tip when S was mined.
const R1_M_AT_FORK: u32 = 215;

pub(super) fn summary(text: &str) -> Value {
    serde_json::from_str(text).expect("summary.json")
}

/// Regtest at v24 with the recording's `chain_args`.
pub(super) fn params(s: &Value) -> Arc<ChainSetup> {
    let mut builder = ChainParamsBuilder::new(Network::Regtest, Release::V24_0);
    for arg in s["chain_args"].as_array().expect("chain_args") {
        let arg = arg.as_str().expect("an arg");
        let (name, value) = arg.split_once('=').unwrap_or((arg, ""));
        let option = ChainOption::from_name(name).unwrap_or_else(|| panic!("{name}"));
        builder = builder.arg(option, value);
    }
    Arc::new(builder.build().expect("regtest"))
}

pub(super) fn last_time(blocks: &[Arc<dash_consensus::Block>]) -> i64 {
    i64::from(blocks.last().expect("blocks").header().raw().time())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Connects `blocks` in order, each accepted.
fn connect(rig: &Rig, blocks: &[Mined]) {
    for m in blocks {
        rig.accept(m);
    }
}

fn tip_list(rig: &Rig) -> Arc<MnList> {
    rig.v.query(|q| q.evo_view().tip_list().expect("reads")).recv().expect("V serves")
}

/// The scheme of the block after the tip.
fn scheme(rig: &Rig) -> BlsCtx {
    rig.v.view().snap.bls
}

/// `(version, pubKeyOperator, PoSeBanHeight, revocationReason)` by proTxHash, as `protx info`
/// prints them.
type States = BTreeMap<String, (i64, String, i64, i64)>;

fn ours(list: &MnList) -> States {
    list.iter()
        .map(|dmn| {
            let cold = &dmn.cold;
            let key = hex(&cold.pub_key_operator.to_bytes_as(cold.key_scheme()));
            let state = (
                i64::from(cold.version),
                key,
                i64::from(dmn.hot.banned_height()),
                i64::from(cold.revocation_reason),
            );
            (dmn.pro_tx_hash.to_string(), state)
        })
        .collect()
}

fn recorded(s: &Value, height: u32) -> States {
    let at = s["state_versions"][height.to_string()].as_object().expect("states at the height");
    at.iter()
        .map(|(hash, st)| {
            let state = (
                st["version"].as_i64().expect("version"),
                st["pubKeyOperator"].as_str().expect("key").to_owned(),
                st["PoSeBanHeight"].as_i64().expect("ban"),
                st["revocationReason"].as_i64().expect("reason"),
            );
            (hash.clone(), state)
        })
        .collect()
}

/// R1 on a rig over the node's connector: M (1-259) and S (209-214).
struct R1 {
    rig: Rig,
    kept: Kept,
    m: Vec<Mined>,
    s: Vec<Mined>,
    summary: Value,
}

fn r1() -> R1 {
    let summary = summary(R1_SUMMARY);
    let raw = decode(R1_CHAIN);
    let (cfg, kept) =
        recorded_config_on(RigConfig::default(), params(&summary), last_time(&raw), None);
    let rig = Rig::with(cfg);
    let m = linked(&rig.genesis, raw);
    let s = linked(&m[R1_P as usize - 1], decode(R1_FORK));
    assert_eq!((m.len(), s.len()), (259, 6), "R1's shape");
    assert_eq!(summary["v19_height"], 212);
    R1 {
        rig,
        kept,
        m,
        s,
        summary,
    }
}

/// R1's M to its tip on the node's connector: every block connects, so H4's
/// `merkleRootMNList` and `merkleRootQuorums` are Core's, with legacy commitments (version 1) at
/// 179 and 203 and basic ones (3) at 227 and 251 (`llmq/commitment.cpp:130-137`), and ProTxs of
/// both versions around V19 (`stm:1172-1176`). Each masternode's state version, operator key,
/// ban height and revocation reason at 211, 212, 214 and 259 are dashd's (`protx info`).
// Core: evo/specialtxman.cpp:1043-1047, :1172-1176; llmq/commitment.cpp:130-137 at v24.0.0
#[test]
fn r1_connects_with_cores_roots() {
    let r = r1();
    let mut from = 0;
    for h in [211, 212, 214, 259] {
        connect(&r.rig, &r.m[from..h as usize]);
        from = h as usize;
        assert_eq!(ours(&tip_list(&r.rig)), recorded(&r.summary, h), "the list at {h}");
    }
    let versions = |h: u32| -> Vec<i64> {
        let mut v: Vec<_> = recorded(&r.summary, h).into_values().map(|s| s.0).collect();
        v.sort_unstable();
        v
    };
    assert_eq!(versions(211), [1, 1, 1, 1], "legacy states below V19");
    assert!(versions(259).contains(&2), "a basic state after V19");
    assert_eq!(scheme(&r.rig), BlsCtx::BASIC);
    r.kept.assert_no_abort(&r.rig);
}

/// R1's reorg across V19: M to 215, `invalidateblock 209`, S to 214, `reconsiderblock 209`, M to
/// 259. Each block is judged under the scheme after its own parent, so every one connects and
/// disconnects on either side of V19, and none of Core v24.0's process-wide scheme lines is logged.
/// The scheme after the tip is legacy at 208, basic on S's 214 and at M's tip.
// Core: v24.1.0-rc.3 deploymentstatus.h:35-39 BLSSchemeAfter
#[test]
fn r1_reorg_across_v19_follows_each_blocks_scheme() {
    install_accept_log();
    let r = r1();
    connect(&r.rig, &r.m[..R1_P as usize]);
    assert_eq!(scheme(&r.rig), BlsCtx::LEGACY, "at {R1_P}");
    connect(&r.rig, &r.m[R1_P as usize..R1_M_AT_FORK as usize]);
    let cut = r.m[R1_P as usize].hash();
    assert_eq!(r.rig.v.invalidate_block(cut).recv(), Ok(Ok(())));
    assert_eq!(r.rig.v.view().snap.tip.tip_hash, r.m[R1_P as usize - 1].hash());
    assert_eq!(scheme(&r.rig), BlsCtx::LEGACY, "back at {R1_P}");
    connect(&r.rig, &r.s);
    assert_eq!(scheme(&r.rig), BlsCtx::BASIC, "on S's 214");
    assert_eq!(r.rig.v.reconsider_block(cut, false).recv(), Ok(Ok(())));
    assert_eq!(r.rig.v.view().snap.tip.tip_hash, r.m[R1_M_AT_FORK as usize - 1].hash());
    connect(&r.rig, &r.m[R1_M_AT_FORK as usize..]);
    assert_eq!(scheme(&r.rig), BlsCtx::BASIC, "at M's tip");
    let lines = lines_on(r.rig.v_thread());
    assert!(!lines.is_empty() && lines.iter().all(|l| !l.contains("bls_legacy_scheme")));
    r.kept.assert_no_abort(&r.rig);
}

/// Each masternode's `addresses` as `protx info` prints a legacy state's: its primary service as
/// `core_p2p`, none once revoked.
fn addresses(list: &MnList) -> BTreeMap<String, Value> {
    list.iter()
        .map(|dmn| {
            let net_info = &dmn.cold.net_info;
            let at = if is_empty(net_info) {
                json!({})
            } else {
                json!({"core_p2p": [primary(net_info).to_string()]})
            };
            (dmn.pro_tx_hash.to_string(), at)
        })
        .collect()
}

fn recorded_addresses(s: &Value, height: u32) -> BTreeMap<String, Value> {
    let at = s["state_versions"][height.to_string()].as_object().expect("states at the height");
    at.iter().map(|(hash, st)| (hash.clone(), st["addresses"].clone())).collect()
}

/// The version of `m`'s one ProTx (types 1-4), its payload's first two bytes.
fn protx_version(m: &Mined) -> u16 {
    let payloads: Vec<_> = m.block.txs()[1..]
        .iter()
        .map(|tx| tx.to_mutable().extra_payload().clone())
        .filter(|p| !p.is_empty())
        .collect();
    let [payload] = <[Vec<u8>; 1]>::try_from(payloads).expect("one ProTx");
    u16::from_le_bytes([payload[0], payload[1]])
}

/// R3: a ProUpServTx v1 at 150 (V19's first block) and a ProUpRevTx v1 at 151, each of a
/// legacy-state masternode and signed under the basic scheme in v1's legacy byte encoding. Core
/// reads a v1 payload's signature in the legacy encoding (`providertx.h:307-310`, `:425-428`) and
/// verifies it under the block's scheme, not the payload's version (`CheckHashSig`,
/// `specialtxman.cpp:1148-1155`, `:1482`, `:1617`; `bls.cpp:323-326`; `validation.cpp:2501`); the
/// version cap is a maximum (`specialtxman.cpp:1172-1176`). Every block connects, and the list at
/// 149, 150, 151 and 160 is dashd's (`protx info`: version, operator key, ban, revocation reason,
/// addresses): A keeps its legacy state and key with its new service, C is revoked at 151 with
/// reason 2. The same payloads signed under legacy, as dashd's RPC signs a v1 payload
/// (`providertx_service.cpp:351`), are `bad-protx-sig` at 150 and 151: `serv-refused.txt` on 149
/// and `rev-refused.txt` on 150, dashd's answers.
// Core: evo/specialtxman.cpp:1148-1182, :1482, :1617; bls/bls.cpp:323-326; evo/providertx.h:307-310,
// :425-428 at v24.0.0
#[test]
fn r3_v1_protxs_above_v19_connect_with_cores_state() {
    let s = summary(R3_SUMMARY);
    let (n, tip) = (150_u32, 160_u32);
    assert_eq!(s["v19_height"], n);
    let raw = decode(R3_CHAIN);
    let (cfg, kept) = recorded_config_on(RigConfig::default(), params(&s), last_time(&raw), None);
    let rig = Rig::with(cfg);
    let m = linked(&rig.genesis, raw);
    assert_eq!(m.len(), tip as usize, "R3's shape");
    let one = |text: &str, parent: u32| -> Mined {
        let [b] = <[Mined; 1]>::try_from(linked(&m[parent as usize - 1], decode(text)))
            .ok()
            .expect("one block");
        b
    };
    let (serv, rev) = (one(R3_SERV_REFUSED, n - 1), one(R3_REV_REFUSED, n));
    for (event, h) in [("upserv_a", n), ("revoke_c", n + 1)] {
        assert_eq!(s["events"][event]["height"], h);
        assert_eq!(protx_version(&m[h as usize - 1]), 1, "{event} at {h}");
    }
    assert_eq!((protx_version(&serv), protx_version(&rev)), (1, 1));

    let check = |h: u32| {
        let list = tip_list(&rig);
        assert_eq!(ours(&list), recorded(&s, h), "the list at {h}");
        assert_eq!(addresses(&list), recorded_addresses(&s, h), "addresses at {h}");
    };
    connect(&rig, &m[..n as usize - 1]);
    check(n - 1);
    assert_eq!(submit_verdict(&rig, &serv), "bad-protx-sig", "serv-refused.txt");
    connect(&rig, &m[n as usize - 1..n as usize]);
    check(n);
    assert_eq!(submit_verdict(&rig, &rev), "bad-protx-sig", "rev-refused.txt");
    connect(&rig, &m[n as usize..n as usize + 1]);
    check(n + 1);
    connect(&rig, &m[n as usize + 1..]);
    check(tip);
    assert_eq!(rig.v.view().snap.tip.tip_hash, m[tip as usize - 1].hash());
    assert_eq!(scheme(&rig), BlsCtx::BASIC);
    kept.assert_no_abort(&rig);
}
