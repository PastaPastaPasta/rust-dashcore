//! DIFF-RPC for the `gobject` reads (RP2b G-1) against dashd v24.0.3: both nodes replay GV1b's
//! frozen bootstrap with its recorder's chain arguments, start at the bootstrap's clock, move to
//! FINISHED with `mnsync next`, then take every distinct `govobj` and `govobjvote` the R1, R3
//! and R5 recordings send, each announced by `inv` from a fresh scripted peer and sent when the
//! node asks for it. Both nodes must ask for the same messages and reach the same counts after
//! each; the replies to `gobject list`, `diff`, `count`, `get`, `getcurrentvotes`, the bare
//! command and `help` are compared byte for byte.
//!
//! The start clock avoids dashd's unforced mnsync reset on a peer-count change when its last tip
//! update is `MASTERNODE_SYNC_RESET_SECONDS` (900 s) or more old, which sends it back to
//! BLOCKCHAIN and stops its governance requests. rdashd doesn't wire that reset yet (BL-939).
// Core: v24.0.2 src/net.cpp:2224-2232; src/masternode/sync.cpp:27-44
// Core: v24.0.2 src/rpc/governance.cpp:41-70, :625-859; src/governance/governance.cpp:568-626,
// :1058-1120; src/governance/object.cpp:603-687
#![cfg(unix)]

mod common;

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use common::net::{Binary, Json, Node, as_str, field, scaled, wait_for};
use common::pair::{empty_warnings, exchange, post_with};
use common::peer::{Peer, hash_hex};
use common::{RetainedHome, base64, cookie};
use dash_primitives::{GovObject, GovVote};
use dash_types::Hashable as _;
use dash_types::codec::BaseCodec as _;

/// The recorder's chain arguments, without its logging and thread counts.
const CHAIN_ARGS: [&str; 5] = [
    "-dip3params=2:2",
    "-testactivationheight=v20@100",
    "-testactivationheight=mn_rr@100",
    "-budgetparams=10:10:10",
    "-txindex=1",
];
/// `MSG_GOVERNANCE_OBJECT` and `MSG_GOVERNANCE_OBJECT_VOTE`.
const MSG_GOVERNANCE_OBJECT: u32 = 17;
const MSG_GOVERNANCE_OBJECT_VOTE: u32 = 18;

fn fixtures() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dashd-governance/tests/fixtures/dashd-v24.0.0"
    ))
}

/// The bootstrap's blocks (submitblock hex, height order) and its clock after them.
fn bootstrap() -> (Vec<String>, u64) {
    let file = std::fs::File::open(fixtures().join("bootstrap.json.gz")).unwrap();
    let mut text = String::new();
    flate2::read::GzDecoder::new(file).read_to_string(&mut text).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let blocks = json["blocks"].as_array().unwrap();
    let blocks = blocks.iter().map(|b| b.as_str().unwrap().to_owned()).collect();
    (blocks, json["time"].as_u64().unwrap())
}

/// Every distinct payload of `command` the recordings send to the node, in order.
fn sent(command: &str) -> Vec<Vec<u8>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in ["R1.txt", "R3.txt", "R5.txt"] {
        let text = std::fs::read_to_string(fixtures().join(name)).unwrap();
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            if f.len() == 4 && f[0] == ">" && f[2] == command && seen.insert(f[3].to_owned()) {
                out.push(common::mine::parse_hex(f[3]));
            }
        }
    }
    out
}

/// dashd v24.0.3 and rdashd, each listening, on its own datadir with the recorder's chain.
struct Nodes {
    nodes: Vec<Node>,
    failures: Vec<String>,
    count: usize,
}

impl Nodes {
    fn start(home: &RetainedHome, args: &[&str], clock: u64) -> Nodes {
        let nodes = [Binary::dashd(), Binary::rdashd()]
            .iter()
            .enumerate()
            .map(|(i, binary)| {
                let mut node = Node::new(binary, home, i, args);
                node.blocksonly = false;
                node.start_with(Some(clock), &[]);
                node
            })
            .collect();
        Nodes {
            nodes,
            failures: Vec::new(),
            count: 0,
        }
    }

    /// `method(params)` on every node; an error fails the test.
    fn on_both(&self, method: &str, params: &str) -> Vec<Json> {
        self.nodes.iter().map(|n| n.call(method, params)).collect()
    }

    /// One call to both nodes, the replies compared byte for byte with warnings emptied.
    fn both(&mut self, method: &str, params: &str) {
        self.count += 1;
        let body = format!(r#"{{"method":"{method}","params":{params},"id":1}}"#);
        let [theirs, mine] = [0, 1].map(|i| {
            let node = &self.nodes[i];
            let auth =
                format!("Authorization: Basic {}\r\n", base64(cookie(&node.datadir).as_bytes()));
            empty_warnings(&exchange(
                node.rpc_port,
                &post_with("/", "HTTP/1.1", &auth, body.as_bytes()),
            ))
        });
        assert!(theirs.starts_with(b"HTTP/"), "{method} {params}: dashd answered {theirs:?}");
        if theirs != mine {
            self.failures.push(format!(
                "{method} {params}:\n  dashd  {}\n  rdashd {}",
                theirs.escape_ascii(),
                mine.escape_ascii()
            ));
        }
    }

    fn gobject(&mut self, params: &str) {
        self.both("gobject", params);
    }

    /// Announces `payload` (hash `hash`) to each node from a fresh peer and sends it when asked;
    /// both nodes must ask alike and agree on `gobject count` after it.
    fn deliver(&mut self, command: &str, inv_type: u32, hash: [u8; 32], payload: &[u8]) {
        let asked: Vec<bool> = self
            .nodes
            .iter()
            .map(|node| {
                let mut peer = Peer::dial(node.p2p_port);
                let mut inv = vec![1];
                inv.extend(inv_type.to_le_bytes());
                inv.extend(hash);
                peer.send("inv", inv);
                peer.sync_with_ping();
                let asked = peer.requests.iter().any(|r| r.hash == hash);
                if asked {
                    peer.send(command, payload.to_vec());
                    settle(&mut peer);
                }
                asked
            })
            .collect();
        let what = format!("{command} {}", hash_hex(&hash));
        assert_eq!(asked[0], asked[1], "GV1b difference: {what} requested by dashd {}", asked[0]);
        let counts =
            || self.on_both("gobject", r#"["count"]"#).iter().map(Json::write).collect::<Vec<_>>();
        let mut last = counts();
        let agreed = std::time::Instant::now() + scaled(20);
        while last[0] != last[1] && std::time::Instant::now() < agreed {
            std::thread::sleep(std::time::Duration::from_millis(100));
            last = counts();
        }
        assert_eq!(last[0], last[1], "GV1b difference after {what}");
    }
}

/// A ping barrier that a disconnect ends too: a message the node punishes may close the peer.
fn settle(peer: &mut Peer) {
    let nonce = 0x5e771e_u64.to_le_bytes().to_vec();
    let wire = peer.wire();
    if wire.send("ping", nonce.clone(), scaled(60)).is_err() {
        return;
    }
    let deadline = std::time::Instant::now() + scaled(60);
    loop {
        while let Some(m) = wire.inbox.pop_front() {
            match m.command.as_str() {
                "pong" if m.payload == nonce => return,
                "ping" if wire.send("pong", m.payload, scaled(60)).is_err() => return,
                _ => {}
            }
        }
        if wire.pump().is_err() {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "no pong from the node");
    }
}

#[test]
fn gobject_reads_match_dashd() {
    let started = std::time::Instant::now();
    let (blocks, time) = bootstrap();
    let home = RetainedHome::new("gobject-diff");
    let mut n = Nodes::start(&home, &CHAIN_ARGS, time);
    for (i, block) in blocks.iter().enumerate() {
        let replies = n.on_both("submitblock", &format!(r#"["{block}"]"#));
        assert!(replies.iter().all(Json::is_null), "block {}: {replies:?}", i + 1);
    }
    wait_for("both tips at the bootstrap's", 60, || {
        n.on_both("getblockcount", "[]").iter().all(|c| c.write() == blocks.len().to_string())
    });
    n.both("setmocktime", &format!("[{time}]"));
    n.both("mnsync", r#"["next"]"#);
    n.both("mnsync", r#"["next"]"#);
    let synced = n.on_both("mnsync", r#"["status"]"#);
    assert!(synced.iter().all(|s| as_str(field(s, "AssetName")) == "MASTERNODE_SYNC_FINISHED"));
    // Before any object: the empty answers.
    n.gobject(r#"["count","all"]"#);
    n.gobject(r#"["list"]"#);

    // A payload that does not decode (R3's one-byte vote) has no hash to announce.
    for payload in sent("govobj") {
        if let Ok(object) = GovObject::decode(&mut payload.as_slice()) {
            n.deliver("govobj", MSG_GOVERNANCE_OBJECT, *object.hash().as_bytes(), &payload);
        }
    }
    for payload in sent("govobjvote") {
        if let Ok(vote) = GovVote::decode(&mut payload.as_slice()) {
            n.deliver("govobjvote", MSG_GOVERNANCE_OBJECT_VOTE, *vote.hash().as_bytes(), &payload);
        }
    }

    // `list`: every signal and type, the defaults, a bad signal and a bad type.
    n.gobject(r#"["list"]"#);
    for signal in ["valid", "funding", "delete", "endorsed", "all"] {
        for ty in ["proposals", "triggers", "all"] {
            n.gobject(&format!(r#"["list","{signal}","{ty}"]"#));
        }
    }
    n.gobject(r#"["list","Valid"]"#);
    n.gobject(r#"["list","all","proposal"]"#);
    n.gobject(r#"["diff","bogus","x"]"#);

    // `diff` after `list`, again at the same time, then with the clock moved back between, so
    // the last-diff time each call sets decides what the next one lists.
    n.gobject(r#"["diff","all"]"#);
    n.gobject(r#"["diff","all"]"#);
    n.both("setmocktime", &format!("[{}]", time - 600));
    n.gobject(r#"["diff","all"]"#);
    n.gobject(r#"["diff","all"]"#);
    n.gobject(r#"["diff","valid","proposals"]"#);
    n.both("setmocktime", &format!("[{time}]"));

    // `count`.
    n.gobject(r#"["count"]"#);
    n.gobject(r#"["count","json"]"#);
    n.gobject(r#"["count","all"]"#);
    n.gobject(r#"["count","bad"]"#);

    // `masternode winners` and `payments` over the triggers (RP2b M-2): a triggered superblock's
    // payees after its height's payee, and the trigger flags the check updates, which the
    // listings after it show.
    let [winners, _] =
        <[Json; 2]>::try_from(n.on_both("masternode", r#"["winners",100]"#)).unwrap();
    let [triggers, _] =
        <[Json; 2]>::try_from(n.on_both("gobject", r#"["list","funding","triggers"]"#)).unwrap();
    let Json::Obj(triggers) = &triggers else {
        panic!("{}", triggers.write())
    };
    let triggered = triggers.iter().any(|(_, trigger)| {
        let data = Json::read(as_str(field(trigger, "DataString")).as_bytes()).unwrap();
        let height = field(&data, "event_block_height").write();
        let payees = as_str(field(&data, "payment_addresses")).replace('|', ", ");
        let Json::Obj(entries) = &winners else {
            return false;
        };
        entries
            .iter()
            .any(|(h, text)| *h == height && as_str(text).ends_with(&format!(", {payees}")))
    });
    assert!(triggered, "no superblock payees in dashd's winners: {}", winners.write());
    for params in ["[]", "[0]", "[100]", r#"[100,"zz-no"]"#] {
        n.both("masternode winners", params);
    }
    n.both("masternode payments", "[]");
    n.both("masternode payments", &format!("[null,-{}]", blocks.len()));
    n.gobject(r#"["list","all","triggers"]"#);
    n.gobject(r#"["list","funding","triggers"]"#);
    n.both("help", r#"["masternode","winners"]"#);

    // `get` and `getcurrentvotes` of every object dashd holds, with and without filters.
    let all = n.nodes[0].call("gobject", r#"["list","all"]"#);
    let Json::Obj(objects) = &all else {
        panic!("{}", all.write())
    };
    assert!(!objects.is_empty(), "dashd took no object");
    let hashes: Vec<String> = objects.iter().map(|(k, _)| k.clone()).collect();
    for hash in &hashes {
        n.gobject(&format!(r#"["get","{hash}"]"#));
        n.gobject(&format!(r#"["getcurrentvotes","{hash}"]"#));
    }
    let voted = hashes
        .iter()
        .find(|h| {
            let votes = n.nodes[0].call("gobject", &format!(r#"["getcurrentvotes","{h}"]"#));
            matches!(votes, Json::Obj(v) if !v.is_empty())
        })
        .expect("an object with votes")
        .clone();
    let voter = {
        let votes = n.nodes[0].call("gobject", &format!(r#"["getcurrentvotes","{voted}"]"#));
        let Json::Obj(v) = votes else {
            unreachable!()
        };
        let text = as_str(&v[0].1).to_owned();
        let (outpoint, _) = text.split_once(':').unwrap();
        let (txid, n) = outpoint.split_once('-').unwrap();
        (txid.to_owned(), n.to_owned())
    };
    let (txid, vout) = &voter;
    let zero = "00".repeat(32);
    for filter in [
        format!(r#""{txid}","{vout}""#),
        format!(r#""{txid}"," {vout}abc""#),
        format!(r#""{txid}","99999999999""#),
        format!(r#""{txid}","""#),
        format!(r#""{}","0""#, "ab".repeat(32)),
        format!(r#""{txid}""#),
        format!(r#""{zero}","4294967295""#),
        format!(r#""{txid}","{vout}",1"#),
    ] {
        n.gobject(&format!(r#"["getcurrentvotes","{voted}",{filter}]"#));
    }
    n.gobject(r#"["getcurrentvotes","zz"]"#);
    n.gobject(&format!(r#"["getcurrentvotes","{}"]"#, "ab".repeat(32)));
    n.gobject(&format!(r#"["getcurrentvotes","{voted}","x","1"]"#));
    n.gobject(&format!(r#"["get","{}"]"#, "ab".repeat(32)));
    n.gobject(r#"["get","1234"]"#);
    n.gobject(&format!(r#"["get","{}"]"#, "g".repeat(64)));
    n.gobject(r#"["get"]"#);

    // The bare command, an unknown subcommand, and the help.
    n.gobject("[]");
    n.gobject(r#"["foo"]"#);
    n.both("help", r#"["gobject"]"#);
    for sub in ["count", "list", "diff", "get", "getcurrentvotes"] {
        n.both("help", &format!(r#"["gobject","{sub}"]"#));
    }

    let (count, failures) = (n.count, std::mem::take(&mut n.failures));
    for node in &mut n.nodes {
        node.stop();
    }
    eprintln!("{count} cases, {} objects, wall {:?}", hashes.len(), started.elapsed());
    assert!(failures.is_empty(), "{} of {count} differ:\n{}", failures.len(), failures.join("\n"));
}

/// With governance off Core still constructs `govman` but never loads it, so every read answers
/// from the empty manager, and `masternode winners` and `payments` find no trigger. The bootstrap's
/// blocks give both RPCs payees, so the trigger check runs; Core takes the superblocks on their
/// maximum value alone.
// Core: v24.0.2 src/init.cpp:1733, :2148-2149, :2260-2267; masternode/payments.cpp:348-358
#[test]
fn gobject_reads_with_governance_off_match_dashd() {
    let (blocks, time) = bootstrap();
    let home = RetainedHome::new("gobject-off");
    let mut args = CHAIN_ARGS[..4].to_vec();
    args.extend(["-disablegovernance", "-txindex=0"]);
    let mut n = Nodes::start(&home, &args, time);
    for (i, block) in blocks.iter().enumerate() {
        let replies = n.on_both("submitblock", &format!(r#"["{block}"]"#));
        assert!(replies.iter().all(Json::is_null), "block {}: {replies:?}", i + 1);
    }
    wait_for("both tips at the bootstrap's", 60, || {
        n.on_both("getblockcount", "[]").iter().all(|c| c.write() == blocks.len().to_string())
    });
    let hash = "ab".repeat(32);
    for params in [
        r#"["count"]"#.to_owned(),
        r#"["count","all"]"#.to_owned(),
        r#"["list","all"]"#.to_owned(),
        r#"["diff"]"#.to_owned(),
        format!(r#"["get","{hash}"]"#),
        format!(r#"["getcurrentvotes","{hash}","{hash}","0"]"#),
        "[]".to_owned(),
    ] {
        n.gobject(&params);
    }
    for params in ["[]", "[100]"] {
        n.both("masternode winners", params);
    }
    n.both("masternode payments", "[]");
    n.both("masternode payments", &format!("[null,-{}]", blocks.len()));
    let first = n.on_both("getblockhash", "[1]").swap_remove(0);
    n.both("masternode payments", &format!("[{},{}]", first.write(), blocks.len()));
    let (count, failures) = (n.count, std::mem::take(&mut n.failures));
    for node in &mut n.nodes {
        node.stop();
    }
    assert!(failures.is_empty(), "{} of {count} differ:\n{}", failures.len(), failures.join("\n"));
}
