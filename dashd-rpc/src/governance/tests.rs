use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use dash_dml::{MnList, MnType, testkit};
use dash_governance::GovParams;
use dash_governance::manager::{GovClock, Manager, StoreState};
use dash_governance::strings::{hash_hex, hex_str};
use dash_governance::tally::{ObjectState, VoteFile, VoteInstance, outpoint_key};
use dash_governance::{object, vote};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_primitives::{
    BlockHash, GovObject, GovObjectType, GovVote, OutPoint, TxHash, VoteOutcome, VoteSignal,
};
use dash_types::Numeric;

use super::{
    GovernanceRead, NodeGovernanceRead, TimeOffset, atoi_u32, register_governance_check_commands,
    register_governance_commands,
};
use crate::UniValue;
use crate::protocol::{RPC_INVALID_PARAMETER, RPC_MISC_ERROR, RpcError};
use crate::request::JsonRpcRequest;
use crate::server::RpcServer;
use crate::testutil::FakeControl;

/// Proposal_1 of the GV1b recordings (R1): valid on regtest.
const PROPOSAL: &str = "7b2274797065223a20312c20226e616d65223a202250726f706f73616c5f31222c202273746172745f65706f6368223a20313730303030323437342c2022656e645f65706f6368223a20313730303038383837342c20227061796d656e745f616d6f756e74223a20332e332c20227061796d656e745f61646472657373223a20227969463845775970336172503344706e7234704e6e5a795575483470345262363642222c202275726c223a202268747470733a2f2f646173682e6f7267227d";
const T: i64 = 1_700_002_474;

/// `node.govman` over a manager, recording each call in order.
struct FakeGov {
    manager: Mutex<Manager>,
    params: GovParams,
    list: Arc<MnList>,
    now: AtomicI64,
    last_diff: AtomicI64,
    calls: Mutex<Vec<&'static str>>,
}

impl FakeGov {
    fn call(&self, name: &'static str) {
        self.calls.lock().unwrap().push(name);
    }

    fn take_calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl GovernanceRead for FakeGov {
    fn tip_list(&self) -> Arc<MnList> {
        self.call("tip");
        Arc::clone(&self.list)
    }
    fn block_until_synced(&self) {
        self.call("wait");
    }
    fn read(&self, f: &mut dyn FnMut(&Manager, &GovParams)) {
        self.call("read");
        f(&self.manager.lock().unwrap(), &self.params);
    }
    fn last_diff_time(&self) -> i64 {
        self.call("last");
        self.last_diff.load(Ordering::SeqCst)
    }
    fn update_last_diff_time(&self) {
        self.call("update");
        self.last_diff.store(self.now.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

struct NoOffset;

impl TimeOffset for NoOffset {
    fn time_offset(&self) -> i64 {
        0
    }
}

struct Slot(Option<Arc<FakeGov>>);

impl NodeGovernanceRead for Slot {
    fn govman(&self) -> Option<Arc<dyn GovernanceRead>> {
        self.0.clone().map(|g| g as _)
    }
}

fn params() -> GovParams {
    let chain = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    GovParams::from_chain_params(&chain).unwrap()
}

fn collateral(n: u8) -> OutPoint {
    OutPoint::new(TxHash::from([n; 32]), 0)
}

fn gov_object(time: i64, data: Vec<u8>, ty: GovObjectType, signer: Option<u8>) -> GovObject {
    let outpoint = signer.map_or(OutPoint::new(TxHash::from([0; 32]), u32::MAX), collateral);
    GovObject::new(
        TxHash::from([0; 32]),
        1,
        time,
        TxHash::from([0x5c; 32]),
        data,
        ty,
        outpoint,
        Vec::new(),
    )
}

fn gov_vote(parent: [u8; 32], mn: u8, outcome: i32, signal: i32, time: i64) -> GovVote {
    GovVote::new(
        collateral(mn),
        TxHash::from_lendian(parent),
        VoteOutcome::new(outcome as u32),
        VoteSignal::new(signal as u32),
        time,
        Vec::new(),
    )
}

/// Three held objects (a proposal with four votes, one from a masternode not in the list; a
/// trigger; an unparsable object of unknown type and non-UTF-8 data) and one erased hash, over a
/// list of a regular masternode 1 and an evonode 2.
struct Fixture {
    gov: Arc<FakeGov>,
    server: Arc<RpcServer>,
    proposal: [u8; 32],
    trigger: [u8; 32],
    other: [u8; 32],
}

fn fixture() -> Fixture {
    let p = params();
    let mut list = MnList::new(BlockHash::from([0; 32]), 200, 0);
    list.insert_for_tests(testkit::dmn(1, MnType::Regular));
    list.insert_for_tests(testkit::dmn(2, MnType::Evo));
    let proposal = gov_object(T, hex(PROPOSAL), GovObjectType::Proposal, None);
    let trigger = gov_object(T + 10, br#"{"type":2}"#.to_vec(), GovObjectType::Trigger, Some(1));
    let other = gov_object(T - 100, vec![0xff, b'{'], GovObjectType::Unknown(0), None);
    let mut objects = BTreeMap::new();
    let p_hash = object::hash(&proposal);
    let votes = [
        (1, vote::OUTCOME_YES, vote::SIGNAL_FUNDING, T + 6),
        (2, vote::OUTCOME_NO, vote::SIGNAL_FUNDING, T + 6),
        (2, vote::OUTCOME_YES, vote::SIGNAL_VALID, T + 7),
        (9, vote::OUTCOME_YES, vote::SIGNAL_FUNDING, T + 8),
    ];
    let mut st = ObjectState::new(object::PROPOSAL, p_hash);
    for (mn, outcome, signal, time) in votes {
        let instance = VoteInstance {
            outcome,
            last_update: time,
            creation_time: time,
        };
        st.current.entry(outpoint_key(&collateral(mn))).or_default().insert(signal, instance);
    }
    st.file = VoteFile::from_list(votes.map(|(mn, o, s, t)| gov_vote(p_hash, mn, o, s, t)));
    objects.insert(p_hash, (proposal, st));
    let t_hash = object::hash(&trigger);
    objects.insert(t_hash, (trigger, ObjectState::new(object::TRIGGER, t_hash)));
    let o_hash = object::hash(&other);
    objects.insert(o_hash, (other, ObjectState::new(0, o_hash)));
    let mut m = Manager::new();
    m.import_state(StoreState {
        erased: BTreeMap::from([([7; 32], T)]),
        objects,
        ..StoreState::default()
    });
    m.init_on_load(&GovClock::new(T, T), &p);
    let gov = Arc::new(FakeGov {
        manager: Mutex::new(m),
        params: p,
        list: Arc::new(list),
        now: AtomicI64::new(T + 5),
        last_diff: AtomicI64::new(0),
        calls: Mutex::default(),
    });
    Fixture {
        server: server(Slot(Some(Arc::clone(&gov)))),
        gov,
        proposal: p_hash,
        trigger: t_hash,
        other: o_hash,
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn server(slot: Slot) -> Arc<RpcServer> {
    let server = Arc::new(RpcServer::new(Arc::new(FakeControl::default())));
    register_governance_commands(&server, Arc::new(slot));
    register_governance_check_commands(&server, Arc::new(NoOffset), Some(params()));
    server.start();
    server.set_warmup_finished();
    server
}

fn call(server: &RpcServer, params: &str) -> Result<UniValue, RpcError> {
    server.execute(&JsonRpcRequest {
        method: "gobject".into(),
        params: UniValue::read(params.as_bytes()).unwrap(),
        ..Default::default()
    })
}

fn text(server: &RpcServer, params: &str) -> String {
    call(server, params).unwrap_or_else(|e| panic!("{params}: {e:?}")).write()
}

fn error(server: &RpcServer, params: &str) -> (i32, String) {
    let err = call(server, params).unwrap_err();
    let message = match &err {
        RpcError::Json {
            message,
            ..
        }
        | RpcError::Type(message)
        | RpcError::Runtime(message) => message.clone(),
    };
    (err.code(), message)
}

fn keys(v: &str) -> Vec<String> {
    match UniValue::read(v.as_bytes()).unwrap() {
        UniValue::Obj(entries) => entries.into_iter().map(|(k, _)| k).collect(),
        other => panic!("{}", other.write()),
    }
}

/// The proposal's `ListObjects` entry, every key in Core's order.
fn proposal_entry(f: &Fixture) -> String {
    let data = String::from_utf8(hex(PROPOSAL)).unwrap().replace('"', "\\\"");
    format!(
        r#"{{"DataHex":"{PROPOSAL}","DataString":"{data}","Hash":"{}","CollateralHash":"{}","ObjectType":1,"CreationTime":{T},"fBlockchainValidity":true,"IsValidReason":"","fCachedValid":true,"fCachedFunding":false,"fCachedDelete":false,"fCachedEndorsed":false,"AbsoluteYesCount":-3,"YesCount":1,"NoCount":4,"AbstainCount":0}}"#,
        hash_hex(&f.proposal),
        "5c".repeat(32),
    )
}

/// The bare command, and any subcommand not served (a wallet one too), answer -8; no command at
/// all is the server's arity error.
// Core: rpc/governance.cpp v24.0.2:827-859; rpc/server.cpp v24.0.2:499-518
#[test]
fn bare_gobject_and_unknown_subcommands_are_invalid() {
    let f = fixture();
    for params in [r#"["foo"]"#, r#"["list-prepared"]"#, r#"["submit"]"#] {
        assert_eq!(
            error(&f.server, params),
            (RPC_INVALID_PARAMETER, "Must be a valid command".to_owned()),
            "{params}"
        );
    }
    let help = dash_rpc_spec::command("gobject").unwrap().help;
    assert_eq!(error(&f.server, "[]"), (RPC_MISC_ERROR, help.to_owned()));
    let help = dash_rpc_spec::command("gobject check").unwrap().help;
    assert_eq!(error(&f.server, r#"["check"]"#), (RPC_MISC_ERROR, help.to_owned()));
    assert!(f.gov.take_calls().is_empty());
}

/// `count`'s two modes and its bad mode; the erased map and the vote index count too.
// Core: rpc/governance.cpp v24.0.2:56-67; governance/governance.cpp v24.0.2:1058-1120
#[test]
fn count_answers_json_all_and_the_mode_error() {
    let f = fixture();
    let json = r#"{"objects_total":3,"proposals":1,"triggers":1,"other":1,"erased":1,"votes":4}"#;
    assert_eq!(text(&f.server, r#"["count"]"#), json);
    assert_eq!(text(&f.server, r#"["count","json"]"#), json);
    assert_eq!(
        text(&f.server, r#"["count","all"]"#),
        r#""Governance Objects: 3 (Proposals: 1, Triggers: 1, Other: 1; Erased: 1), Votes: 4""#
    );
    for mode in ["JSON", ""] {
        assert_eq!(
            error(&f.server, &format!(r#"["count","{mode}"]"#)),
            (RPC_INVALID_PARAMETER, "mode can be 'json' or 'all'".to_owned())
        );
    }
    assert_eq!(f.gov.take_calls(), ["read", "read", "read"]);
}

/// A bad signal or type is a string result, read before the manager.
// Core: rpc/governance.cpp v24.0.2:692-704
#[test]
fn list_and_diff_answer_bad_signals_and_types_as_strings() {
    let f = fixture();
    let signal = r#""Invalid signal, should be 'valid', 'funding', 'delete', 'endorsed' or 'all'""#;
    let ty = r#""Invalid type, should be 'proposals', 'triggers' or 'all'""#;
    for command in ["list", "diff"] {
        assert_eq!(text(&f.server, &format!(r#"["{command}","Valid"]"#)), signal);
        assert_eq!(text(&f.server, &format!(r#"["{command}","x","bogus"]"#)), signal);
        assert_eq!(text(&f.server, &format!(r#"["{command}","all","proposal"]"#)), ty);
        assert_eq!(text(&f.server, &format!(r#"["{command}","valid",""]"#)), ty);
    }
    assert!(f.gov.take_calls().is_empty());
    assert_eq!(f.gov.last_diff.load(Ordering::SeqCst), 0);
}

/// Each signal and type filter, the entry's keys in Core's order with the funding counts, hash
/// order, and the lossy `DataString` of non-UTF-8 data (DEC-2381 Q7).
// Core: rpc/governance.cpp v24.0.2:625-656; governance/object.cpp v24.0.2:603-624, :679-687
#[test]
fn list_filters_and_renders_in_cores_order() {
    let f = fixture();
    let mut all = [f.proposal, f.trigger, f.other];
    all.sort();
    let all: Vec<String> = all.iter().map(hash_hex).collect();
    let listed = |params: &str| keys(&text(&f.server, params));
    assert_eq!(listed(r#"["list"]"#), all);
    assert_eq!(listed(r#"["list","valid","all"]"#), all);
    assert_eq!(listed(r#"["list","all"]"#), all);
    assert!(listed(r#"["list","funding"]"#).is_empty());
    assert!(listed(r#"["list","endorsed"]"#).is_empty());
    assert_eq!(listed(r#"["list","delete"]"#), [hash_hex(&f.trigger)]);
    assert_eq!(listed(r#"["list","all","proposals"]"#), [hash_hex(&f.proposal)]);
    assert_eq!(listed(r#"["list","all","triggers"]"#), [hash_hex(&f.trigger)]);
    assert!(listed(r#"["list","delete","proposals"]"#).is_empty());
    assert_eq!(
        text(&f.server, r#"["list","all","proposals"]"#),
        format!(r#"{{"{}":{}}}"#, hash_hex(&f.proposal), proposal_entry(&f))
    );
    let all = text(&f.server, r#"["list","all","all"]"#);
    let signer =
        format!(r#""CreationTime":{},"SigningMasternode":"{}-0","#, T + 10, "01".repeat(32));
    assert!(all.contains(&signer), "{all}");
    let other = format!(
        r#""{}":{{"DataHex":"ff7b","DataString":"{}{{","Hash":"{}","CollateralHash":"{}","ObjectType":0,"CreationTime":{},"fBlockchainValidity":false,"IsValidReason":"Object data unparsable","fCachedValid":true,"#,
        hash_hex(&f.other),
        char::REPLACEMENT_CHARACTER,
        hash_hex(&f.other),
        "5c".repeat(32),
        T - 100,
    );
    assert!(all.contains(&other), "{all}");
    let calls = f.gov.take_calls();
    assert_eq!(calls.len(), 11 * 4);
    assert!(calls.chunks(4).all(|c| c == ["tip", "wait", "read", "update"]), "{calls:?}");
}

/// `diff` lists the objects created at or after the last `list` or `diff`, and both set the
/// last-diff time after the read.
// Core: rpc/governance.cpp v24.0.2:625-634, :709
#[test]
fn diff_after_list_returns_only_newer_objects() {
    let f = fixture();
    let listed = |params: &str| keys(&text(&f.server, params));
    assert_eq!(listed(r#"["diff","all"]"#).len(), 3);
    assert_eq!(f.gov.take_calls(), ["last", "tip", "wait", "read", "update"]);
    assert_eq!(f.gov.last_diff.load(Ordering::SeqCst), T + 5);
    f.gov.last_diff.store(0, Ordering::SeqCst);
    assert_eq!(listed(r#"["list","all"]"#).len(), 3);
    assert_eq!(f.gov.last_diff.load(Ordering::SeqCst), T + 5);
    assert_eq!(listed(r#"["diff","all"]"#), [hash_hex(&f.trigger)]);
    assert_eq!(listed(r#"["diff","valid","triggers"]"#), [hash_hex(&f.trigger)]);
    assert!(listed(r#"["diff","all","proposals"]"#).is_empty());
    f.gov.now.store(T + 10, Ordering::SeqCst);
    assert_eq!(listed(r#"["diff","all"]"#), [hash_hex(&f.trigger)]);
    f.gov.now.store(T + 11, Ordering::SeqCst);
    assert_eq!(listed(r#"["diff","all"]"#), [hash_hex(&f.trigger)]);
    assert!(listed(r#"["diff","all"]"#).is_empty());
    assert_eq!(listed(r#"["list","all"]"#).len(), 3);
}

/// `get`: the state with `fLocalValidity`, then each signal's counts; an unknown hash and a bad
/// one are -8, after the txindex wait.
// Core: rpc/governance.cpp v24.0.2:737-770
#[test]
fn get_renders_the_state_and_the_four_results() {
    let f = fixture();
    let entry = proposal_entry(&f)
        .replace("fBlockchainValidity", "fLocalValidity")
        .replace(r#","AbsoluteYesCount":-3,"YesCount":1,"NoCount":4,"AbstainCount":0}"#, "");
    let want = format!(
        r#"{entry},"FundingResult":{{"AbsoluteYesCount":-3,"YesCount":1,"NoCount":4,"AbstainCount":0}},"ValidResult":{{"AbsoluteYesCount":4,"YesCount":4,"NoCount":0,"AbstainCount":0}},"DeleteResult":{{"AbsoluteYesCount":0,"YesCount":0,"NoCount":0,"AbstainCount":0}},"EndorsedResult":{{"AbsoluteYesCount":0,"YesCount":0,"NoCount":0,"AbstainCount":0}}}}"#
    );
    assert_eq!(text(&f.server, &format!(r#"["get","{}"]"#, hash_hex(&f.proposal))), want);
    assert_eq!(f.gov.take_calls(), ["wait", "tip", "read"]);
    let unknown = "ab".repeat(32);
    assert_eq!(
        error(&f.server, &format!(r#"["get","{unknown}"]"#)),
        (RPC_INVALID_PARAMETER, "Unknown governance object".to_owned())
    );
    assert_eq!(
        error(&f.server, r#"["get","xyz"]"#),
        (RPC_INVALID_PARAMETER, "GovObj hash must be of length 64 (not 3, for 'xyz')".to_owned())
    );
    let bad = "g".repeat(64);
    assert_eq!(
        error(&f.server, &format!(r#"["get","{bad}"]"#)),
        (RPC_INVALID_PARAMETER, format!("GovObj hash must be hexadecimal string (not '{bad}')"))
    );
    assert_eq!(f.gov.take_calls(), ["wait", "tip", "read"]);
}

/// `getcurrentvotes`: every vote of a masternode in the list by outpoint then signal; a filter
/// only with both txid and vout, read by `LocaleIndependentAtoi<uint32_t>`; a null outpoint
/// filters nothing.
// Core: rpc/governance.cpp v24.0.2:773-825; governance/governance.cpp v24.0.2:568-604;
// governance/vote.cpp v24.0.2:135-143
#[test]
fn getcurrentvotes_filters_by_collateral_and_renders_votes() {
    let f = fixture();
    let p = hash_hex(&f.proposal);
    let entry = |mn: u8, outcome, signal, time, weight| {
        let hash = vote::hash(&gov_vote(f.proposal, mn, outcome, signal, time));
        format!(
            r#""{}":"{}-0:{time}:{}:{}:{weight}""#,
            hash_hex(&hash),
            hex_str(&[mn; 32]),
            vote::outcome_to_string(outcome),
            vote::signal_to_string(signal),
        )
    };
    let one = entry(1, vote::OUTCOME_YES, vote::SIGNAL_FUNDING, T + 6, 1);
    let two = format!(
        "{},{}",
        entry(2, vote::OUTCOME_NO, vote::SIGNAL_FUNDING, T + 6, 4),
        entry(2, vote::OUTCOME_YES, vote::SIGNAL_VALID, T + 7, 4)
    );
    let all = format!("{{{one},{two}}}");
    let votes = |extra: &str| text(&f.server, &format!(r#"["getcurrentvotes","{p}"{extra}]"#));
    assert_eq!(votes(""), all);
    let mn2 = "02".repeat(32);
    let zero = "00".repeat(32);
    assert_eq!(votes(&format!(r#","{mn2}""#)), all);
    assert_eq!(votes(&format!(r#","{mn2}",null"#)), all);
    assert_eq!(votes(&format!(r#","{mn2}","0""#)), format!("{{{two}}}"));
    assert_eq!(votes(&format!(r#","{mn2}","""#)), format!("{{{two}}}"));
    assert_eq!(votes(&format!(r#","{mn2}"," +0x""#)), format!("{{{two}}}"));
    assert_eq!(votes(&format!(r#","{mn2}","-1""#)), format!("{{{two}}}"));
    assert_eq!(votes(&format!(r#","{}","0""#, "01".repeat(32))), format!("{{{one}}}"));
    assert_eq!(votes(&format!(r#","{mn2}","12abc""#)), "{}");
    assert_eq!(votes(&format!(r#","{mn2}","99999999999""#)), "{}");
    assert_eq!(votes(&format!(r#","{}","0""#, "09".repeat(32))), "{}");
    assert_eq!(votes(&format!(r#","{zero}","4294967295""#)), all);
    assert_eq!(votes(&format!(r#","{zero}","99999999999""#)), all);
    assert_eq!(votes(&format!(r#","{zero}","0""#)), "{}");
    let unknown = format!(r#"["getcurrentvotes","{}"]"#, "ab".repeat(32));
    assert_eq!(
        error(&f.server, &unknown),
        (RPC_INVALID_PARAMETER, "Unknown governance-hash".to_owned())
    );
    assert_eq!(
        error(&f.server, r#"["getcurrentvotes","00"]"#),
        (
            RPC_INVALID_PARAMETER,
            "Governance hash must be of length 64 (not 2, for '00')".to_owned()
        )
    );
    let bad = format!(r#"["getcurrentvotes","{p}","","0"]"#);
    assert_eq!(
        error(&f.server, &bad),
        (
            RPC_INVALID_PARAMETER,
            "Masternode Collateral hash must be of length 64 (not 0, for '')".to_owned()
        )
    );
    assert_eq!(votes(r#","""#), all);
    assert!(text(&f.server, &format!(r#"["getcurrentvotes","{}"]"#, hash_hex(&f.trigger))) == "{}");
}

/// `LocaleIndependentAtoi<uint32_t>`: trimmed, one `+`, leading digits, saturating; a sign or no
/// digit is 0.
// Core: util/strencodings.h v24.0.2:119-145
#[test]
fn atoi_u32_is_cores() {
    let cases = [
        ("", 0),
        ("0", 0),
        ("7", 7),
        (" \t7\n", 7),
        ("+7", 7),
        ("+-7", 0),
        ("-7", 0),
        ("-0", 0),
        ("12abc", 12),
        ("abc", 0),
        ("0x10", 0),
        ("4294967295", u32::MAX),
        ("4294967296", u32::MAX),
        ("99999999999999999999999", u32::MAX),
        ("000000000000004294967295", u32::MAX),
        ("++1", 0),
        (" + 1", 0),
    ];
    for (s, want) in cases {
        assert_eq!(atoi_u32(s), want, "{s:?}");
    }
}

/// Before init constructs `govman`, every read is Core's failed `CHECK_NONFATAL`; argument
/// errors come first.
#[test]
fn absent_govman_is_an_internal_bug() {
    let server = server(Slot(None));
    let hash = "ab".repeat(32);
    let get = format!(r#"["get","{hash}"]"#);
    for params in [r#"["count"]"#, r#"["list"]"#, r#"["diff"]"#, get.as_str()] {
        let (code, message) = error(&server, params);
        assert_eq!(code, RPC_MISC_ERROR, "{params}");
        assert!(message.starts_with("Internal bug detected: node.govman\n"), "{params}: {message}");
    }
    assert_eq!(
        error(&server, r#"["count","x"]"#),
        (RPC_INVALID_PARAMETER, "mode can be 'json' or 'all'".to_owned())
    );
    assert_eq!(
        error(&server, r#"["get","00"]"#),
        (RPC_INVALID_PARAMETER, "GovObj hash must be of length 64 (not 2, for '00')".to_owned())
    );
    let (_, message) = error(&server, &format!(r#"["getcurrentvotes","{hash}","{hash}","1"]"#));
    assert!(message.starts_with("Internal bug detected: node.govman\n"), "{message}");
    assert_eq!(
        error(&server, r#"["getcurrentvotes","ab"]"#),
        (
            RPC_INVALID_PARAMETER,
            "Governance hash must be of length 64 (not 2, for 'ab')".to_owned()
        )
    );
    assert_eq!(
        text(&server, r#"["diff","all","x"]"#),
        r#""Invalid type, should be 'proposals', 'triggers' or 'all'""#
    );
}
