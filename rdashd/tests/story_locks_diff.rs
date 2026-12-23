//! What a deposit watcher and a light client see of InstantSend locks and ChainLocks, on rdashd and
//! on dashd v24 (US-INT-04, US-LCS-05), and on the way the commands an operator hooks on events
//! (US-NODE-11) and the chain tips, a ChainLock's losing branch included (US-NODE-17). Both nodes
//! take one recorded chain with its real locks
//! (`contrib/node/lk1b-captures`): a lock that is mined and ChainLocked, a block that conflicts with
//! a lock, a ChainLock that makes such a block win and undoes the lock and its child's, a second
//! lock on a locked input (v24.0.0, which made the recording, stored it; v24.0.7 refuses it), and
//! a ChainLock that moves the chain to another branch. The nodes run throughout, so the locked
//! transactions stay in their mempools; the recorder restarted instead. A wallet that watches the
//! deposits' addresses tells the same of them on both (US-WAL-04), and runs the same commands
//! (US-WAL-12).
#![cfg(unix)]

mod common;
#[path = "../../dashd-node/tests/zmtp/mod.rs"]
mod zmtp;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::mine::{hex, parse_hex};
use common::net::{
    Binary, Json, Node, as_array, as_i64, as_str, field, scaled, try_field, wait_for,
};
use common::peer::{Peer, hash_hex, unhex_hash};
use common::{RetainedHome, free_port};
use dash_consensus::hash::sha256d;
use zmtp::Sub;

/// The notifications a deposit watcher takes, and the ones a lock can cause.
const TOPICS: [&str; 10] = [
    "hashtx",
    "hashblock",
    "hashtxlock",
    "rawtxlock",
    "rawtxlocksig",
    "hashchainlock",
    "rawchainlock",
    "rawchainlocksig",
    "hashinstantsenddoublespend",
    "sequence",
];

struct Side {
    node: Node,
    zmq: Sub,
    /// The notifications taken, as topic and body.
    events: Vec<(String, String)>,
    /// The next sequence number of each topic. The genesis block was published before we came.
    sequences: BTreeMap<String, u32>,
    /// Connected throughout: what the node announces to it.
    listener: Peer,
    announced: Vec<String>,
    /// Where the node's notify commands write a line each.
    hooks: PathBuf,
    /// How many of those lines have been compared.
    hooks_taken: usize,
}

/// The inventory of every `inv` that has arrived at `peer`, as `type:hash`, once the node has
/// answered two pings: it has then sent what it had for this peer when the first arrived.
fn announcements(peer: &mut Peer, first: Option<&str>) -> Vec<String> {
    let mut seen = Vec::new();
    if let Some(command) = first {
        peer.send(command, Vec::new());
    }
    for nonce in [0x5752_u64, 0x5753] {
        peer.send("ping", nonce.to_le_bytes().to_vec());
        let deadline = Instant::now() + scaled(60);
        let mut answered = false;
        while !answered {
            assert!(Instant::now() < deadline, "no pong");
            peer.wire().pump().expect("the node disconnected the peer");
            while let Some(message) = peer.wire().inbox.pop_front() {
                match message.command.as_str() {
                    "ping" => peer.send("pong", message.payload.clone()),
                    "pong" => answered |= message.payload[..] == nonce.to_le_bytes(),
                    "inv" => seen.extend(inventory(&message.payload)),
                    _ => {}
                }
            }
        }
    }
    seen
}

/// Announces a lock and sends it when the node asks: dashd drops one that it did not ask for.
fn offer(peer: &mut Peer, command: &str, kind: u32, payload: &[u8]) {
    let mut entry = kind.to_le_bytes().to_vec();
    entry.extend(sha256d(payload));
    let wanted = inventory(&[&[1], &entry[..]].concat());
    peer.send("inv", [&[1], &entry[..]].concat());
    while inventory(&peer.expect("getdata").payload) != wanted {}
    peer.send(command, payload.to_vec());
    peer.sync_with_ping();
}

fn inventory(payload: &[u8]) -> Vec<String> {
    assert!(payload[0] < 0xfd, "an inv of over 252 entries");
    payload[1..]
        .as_chunks::<36>()
        .0
        .iter()
        .map(|entry| {
            let kind = u32::from_le_bytes(entry[..4].try_into().unwrap());
            format!("{kind}:{}", hash_hex(entry[4..].try_into().unwrap()))
        })
        .collect()
}

impl Side {
    fn start(
        home: &RetainedHome,
        index: usize,
        binary: &Binary,
        clock: u64,
        args: &[&str],
    ) -> Side {
        let port = free_port();
        let publish: Vec<String> =
            TOPICS.iter().map(|topic| format!("-zmqpub{topic}=tcp://127.0.0.1:{port}")).collect();
        let hooks = home.path().join(format!("hooks{index}"));
        let hook = |name: &str| format!("-{name}=echo {name} %s >> {}", hooks.display());
        let hook_args =
            ["blocknotify", "chainlocknotify", "startupnotify", "shutdownnotify"].map(hook);
        let wallet_hook =
            |name: &str| format!("-{name}=echo {name} %s %w %b %h >> {}", hooks.display());
        let wallet_args = ["walletnotify", "instantsendnotify"].map(wallet_hook);
        let args: Vec<&str> = args
            .iter()
            .copied()
            .chain(publish.iter().chain(&hook_args).chain(&wallet_args).map(String::as_str))
            .chain(["-disablewallet=0"])
            .collect();
        let mut node = Node::new(binary, home, index, &args);
        node.blocksonly = false;
        node.start_with(Some(clock), &[]);
        let zmq =
            Sub::connect(SocketAddr::from(([127, 0, 0, 1], port)), &TOPICS, Duration::from_secs(5));
        while as_str(field(&node.call("mnsync", r#"["status"]"#), "AssetName"))
            != "MASTERNODE_SYNC_FINISHED"
        {
            node.call("mnsync", r#"["next"]"#);
        }
        let listener = Peer::connect(&node);
        Side {
            node,
            zmq,
            events: Vec::new(),
            sequences: BTreeMap::new(),
            listener,
            announced: Vec::new(),
            hooks,
            hooks_taken: 0,
        }
    }

    /// Takes the notifications that have arrived, until none does for `quiet`.
    fn drain(&mut self, quiet: Duration) {
        self.node.call("syncwithvalidationinterfacequeue", "[]");
        self.zmq.set_timeout(quiet);
        while let Ok((topic, body, sequence)) = self.zmq.recv() {
            let next = self.sequences.entry(topic.clone()).or_insert(sequence);
            assert_eq!(sequence, *next, "{topic}: a notification was lost");
            *next += 1;
            self.events.push((topic, hex(&body)));
        }
    }

    /// Waits for the notifications of the ChainLock in the tip's coinbase, unless `last` is it.
    /// A lock that the next one overtakes before the node enforces it is never announced.
    // Core: chainlock/handler.cpp ProcessCoinbaseChainLock, EnforceBestChainLock
    fn take_coinbase_chainlock(&mut self, last: &mut String) {
        let block = self.node.call("getblock", &format!(r#"["{}",1]"#, self.node.best_hash()));
        let number = |json: &Json, key: &str| field(json, key).write().parse::<u64>().unwrap();
        let cb_tx = field(&block, "cbTx");
        let signature = try_field(cb_tx, "bestCLSignature").map_or("", as_str);
        if signature.bytes().all(|b| b == b'0') {
            return;
        }
        let height = number(&block, "height") - number(cb_tx, "bestCLHeightDiff") - 1;
        let hash = as_str(&self.node.call("getblockhash", &format!("[{height}]"))).to_owned();
        if *last == hash {
            return;
        }
        let deadline = Instant::now() + scaled(60);
        let announced =
            |(topic, body): &(String, String)| topic == "hashchainlock" && *body == hash;
        while !self.events.iter().rev().any(announced) {
            assert!(Instant::now() < deadline, "node {}: no ChainLock {hash}", self.node.index);
            self.drain(Duration::from_millis(20));
        }
        *last = hash;
    }

    /// The log's lines about locks, sorted and each once: threads of their own write them, and a
    /// ChainLock is enforced again at later tips. Peers, times and the batches that locks are
    /// checked in are left out.
    fn lock_lines(&self) -> BTreeSet<String> {
        let log = self.node.log_since(0);
        let what = ["ChainlockHandler::", "CInstantSendManager::", "NetInstantSend"];
        log.lines()
            .filter_map(|line| what.iter().find_map(|w| line.find(w)).map(|at| &line[at..]))
            .filter(|line| !line.contains("ProcessPendingI"))
            .map(|line| {
                let line = line.split(", peer=").next().unwrap();
                line.split("islock took ").next().unwrap().to_owned()
            })
            .collect()
    }

    /// What a watcher that looks a deposit up is told of it.
    fn deposit(&self, txid: &str) -> String {
        match self.node.try_call("getrawtransaction", &format!(r#"["{txid}",true]"#)) {
            Ok(tx) => {
                ["blockhash", "confirmations", "instantlock", "instantlock_internal", "chainlock"]
                    .map(|key| {
                        format!("{key}={}", try_field(&tx, key).map_or("-".into(), Json::write))
                    })
                    .join(" ")
            }
            Err(e) => format!("{} {}", e.code, e.message),
        }
    }

    fn lock_of(&self, txid: &str) -> String {
        self.node.call("getislocks", &format!(r#"[["{txid}"]]"#)).write()
    }

    /// The chain tips, sorted: Core orders equal heights by address.
    fn tips(&self) -> Vec<String> {
        let mut tips: Vec<_> = self.node.chain_tips().iter().map(Json::write).collect();
        tips.sort();
        tips
    }

    /// The lines the notify commands wrote since the last ones compared, sorted: Core runs each
    /// command in a detached thread, so those of one step come in any order.
    // Core: init.cpp:2430-2443
    fn new_hooks(&self) -> Vec<String> {
        let log = std::fs::read_to_string(&self.hooks).unwrap_or_default();
        let mut lines: Vec<_> = log.lines().skip(self.hooks_taken).map(str::to_owned).collect();
        lines.sort();
        lines
    }

    /// Makes the wallet, which has no keys: it watches what `txs` pay to.
    fn watch(&self, txs: &[&str]) {
        self.node.call("createwallet", r#"["a wallet",true,true,"",false,true,false]"#);
        for tx in txs {
            let tx = self.node.call("decoderawtransaction", &format!(r#"["{tx}"]"#));
            for output in as_array(field(&tx, "vout")) {
                let address = as_str(field(field(output, "scriptPubKey"), "address"));
                let info = self.node.call("getdescriptorinfo", &format!(r#"["addr({address})"]"#));
                let descriptor = as_str(field(&info, "descriptor"));
                let request = format!(r#"[[{{"desc":"{descriptor}","timestamp":"now"}}]]"#);
                let reply = self.node.call("importdescriptors", &request).write();
                assert!(reply.contains(r#""success":true"#), "{reply}");
            }
        }
    }

    /// What the wallet tells of its money and of each deposit.
    ///
    /// dashd's wallet remembers the lock of a deposit (AD-WL2-4), so two things are left out: a
    /// balance with `addlocked` that wants more than one confirmation, and that a deposit whose lock
    /// was undone is still listed as received.
    // Core: wallet/wallet.cpp:4146-4155, wallet/receive.cpp:310, wallet/rpc/transactions.cpp:366
    fn wallet(&self, deposits: &[String]) -> Vec<String> {
        let undone = |entry: &Json| {
            try_field(entry, "category").is_some_and(|category| as_str(category) == "receive")
                && try_field(entry, "confirmations").is_some_and(|n| as_i64(n) < 0)
        };
        let entries = |list: &Json| -> Vec<String> {
            as_array(list).iter().filter(|entry| !undone(entry)).map(Json::write).collect()
        };
        // Core lists coins and transactions in a hash map's order.
        let sorted = |list: &Json| {
            let mut entries = entries(list);
            entries.sort();
            entries.join("\n")
        };
        let mut told: Vec<_> = [
            ("getbalances", "[]"),
            ("getunconfirmedbalance", "[]"),
            ("getbalance", r#"["*",1]"#),
            ("getbalance", r#"["*",1,true]"#),
        ]
        .map(|(method, params)| self.node.call(method, params).write())
        .into();
        told.push(entries(&self.node.call("listtransactions", r#"["*",1000]"#)).join("\n"));
        told.push(sorted(&self.node.call("listunspent", "[0]")));
        let since = self.node.call("listsinceblock", "[]");
        told.extend(["transactions", "removed"].map(|key| sorted(field(&since, key))));
        for txid in deposits {
            told.push(match self.node.try_call("gettransaction", &format!(r#"["{txid}"]"#)) {
                Ok(Json::Obj(mut entry)) => {
                    let undone = entry
                        .iter()
                        .any(|(key, value)| key == "confirmations" && as_i64(value) < 0);
                    entry.retain(|(key, _)| !undone || key != "details");
                    Json::Obj(entry).write()
                }
                Ok(other) => panic!("not an object: {}", other.write()),
                Err(e) => format!("{} {}", e.code, e.message),
            });
        }
        told
    }

    fn best_chainlock(&self) -> Option<String> {
        let best = self.node.try_call("getbestchainlock", "[]").ok()?;
        Some(as_str(field(&best, "blockhash")).to_owned())
    }
}

/// The recorder's chain arguments, its spork key and the framework's `dash.conf` lines.
fn chain_args(fixture: &serde_json::Value) -> Vec<String> {
    let recorder = fixture["provenance"]["recorder_args"].as_array().unwrap();
    let chain =
        recorder.iter().map(|a| a.as_str().unwrap()).filter(|a| a.starts_with("-llmqtest")).chain(
            [
                "-dip3params=2:2",
                "-testactivationheight=v20@100",
                "-testactivationheight=mn_rr@100",
                "-sporkkey=cP4EKFyJsHT39LDqgdcB43Y3YXjNyjb5Fuas1GQSeAtjnZWmZEQK",
                "-txindex=1",
                // Announcements to these peers don't wait for the relay timer.
                "-whitelist=noban,mempool@127.0.0.1",
            ],
        );
    chain.map(str::to_owned).collect()
}

#[test]
fn deposits_and_lock_announcements_are_dashds() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../dashd-node/tests/data/lk1b-is/main.json");
    let fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let args = chain_args(&fixture);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let steps = fixture["steps"].as_array().unwrap();
    let mut clock = steps[0]["mocktime"].as_u64().unwrap();
    let home = RetainedHome::new("story-locks-");
    let mut sides = [(0, Binary::dashd()), (1, Binary::rdashd())]
        .map(|(index, binary)| Side::start(&home, index, &binary, clock, &args));
    let paid: Vec<_> = steps.iter().filter_map(|step| step["op"]["core_tx"].as_str()).collect();
    sides.iter().for_each(|side| side.watch(&paid));
    let mut feeders = sides.each_ref().map(|side| Peer::connect(&side.node));

    let mut deposits: Vec<String> = Vec::new();
    let mut story = Vec::new();
    let mut wallet_story = Vec::new();
    let mut mempool_replies = 0;
    let mut locks_announced = 0;
    let mut hooks = Vec::new();
    let mut conflicting_tips = 0;
    let mut refusals = 0;
    let mut coinbase_chainlocks = [String::new(), String::new()];
    same_hooks("start", &mut sides, &mut hooks);
    for step in steps {
        let (scenario, label) =
            (step["scenario"].as_str().unwrap(), step["label"].as_str().unwrap());
        // From (d) on the recorder's restarts matter: they end the retries of an invalid block.
        if scenario == "d" {
            break;
        }
        let op = &step["op"];
        let text = |key: &str| op[key].as_str().unwrap().to_owned();
        let name = format!("({scenario}) {label}");
        let mut now = step["mocktime"].as_u64().unwrap();
        if op["op"] == "BLOCK" {
            let header = parse_hex(&text("bytes")[..160]);
            now = now.max(u64::from(u32::from_le_bytes(header[68..72].try_into().unwrap())));
        }
        if now > clock {
            clock = now;
            for side in &sides {
                side.node.call("setmocktime", &format!("[{clock}]"));
            }
        }
        if name == "(setup) tip ChainLock" {
            end_setup(&mut sides);
            same_hooks("setup", &mut sides, &mut hooks);
        }
        match op["op"].as_str().unwrap() {
            "SPORK" => {
                let params = format!(r#"["{}",{}]"#, text("name"), op["value"]);
                for side in &sides {
                    assert_eq!(
                        as_str(&side.node.call("sporkupdate", &params)),
                        "success",
                        "{name}"
                    );
                }
            }
            "BLOCK" => {
                let replies = sides.each_ref().map(|side| side.node.submit(&text("bytes")).write());
                assert_eq!(replies[1], replies[0], "{name}: rdashd's reply, then dashd's");
                assert_eq!(op["core_reply"].as_str().map_or("null".into(), json), replies[0]);
            }
            "ISLOCK" => {
                let txid = text("txid");
                if let Some(tx) = op["core_tx"].as_str() {
                    for side in &sides {
                        // The child of a transaction that a lock's conflict removed has no inputs.
                        side.node.call("sendrawtransaction", &format!(r#"["{tx}"]"#));
                    }
                }
                deposits.push(txid.clone());
                for (side, feeder) in sides.iter().zip(&mut feeders) {
                    let before = side.node.log_len();
                    offer(feeder, "isdlock", 31, &parse_hex(&text("bytes")));
                    let refusal =
                        format!("islock={}: conflicting outpoint in islock", text("inv_hash"));
                    let mut refused = false;
                    wait_for(&format!("{name} on node {}", side.node.index), 60, || {
                        refused = side.node.log_since(before).contains(&refusal);
                        refused || !side.lock_of(&txid).contains("None")
                    });
                    refusals += usize::from(refused);
                }
            }
            "CL_RECORD" => {
                let hash = text("hash");
                let height = i32::try_from(op["height"].as_i64().unwrap()).unwrap();
                let mut clsig = height.to_le_bytes().to_vec();
                clsig.extend(unhex_hash(&hash));
                clsig.extend(parse_hex(&text("sig")));
                for (side, feeder) in sides.iter().zip(&mut feeders) {
                    offer(feeder, "clsig", 29, &clsig);
                    wait_for(&format!("{name} on node {}", side.node.index), 60, || {
                        side.best_chainlock().as_deref() == Some(&hash)
                            && side.node.best_hash() == hash
                    });
                }
            }
            "RESTART" => continue,
            other => panic!("{other}"),
        }
        // One step at a time, so the steps' order is compared too.
        if scenario != "setup" || op["op"] != "BLOCK" {
            same_hooks(&name, &mut sides, &mut hooks);
        }
        if scenario == "setup" && op["op"] == "BLOCK" {
            for (side, last) in sides.iter_mut().zip(&mut coinbase_chainlocks) {
                side.take_coinbase_chainlock(last);
            }
            continue;
        }
        let seen = sides.each_ref().map(|side| {
            let states: Vec<_> = deposits.iter().map(|txid| side.deposit(txid)).collect();
            let locks: Vec<_> = deposits.iter().map(|txid| side.lock_of(txid)).collect();
            (states, locks, side.tips())
        });
        assert_eq!(seen[1], seen[0], "{name}: rdashd's deposits and tips, then dashd's");
        let told = sides.each_ref().map(|side| side.wallet(&deposits));
        // With InstantSend off no payment is locked. Core still counts one that it saw locked
        // (AD-WL2-4), so only the listings are compared.
        let without_locks = name == "(c') IS off for B's block";
        for (i, (ours, theirs)) in told[1].iter().zip(&told[0]).enumerate() {
            if without_locks && [0, 1, 3, 5].contains(&i) {
                assert_ne!(ours, theirs, "{name}: answer {i} of the wallet");
                continue;
            }
            let theirs = if without_locks {
                &theirs.replace(r#""trusted":true"#, r#""trusted":false"#)
            } else {
                theirs
            };
            assert_eq!(ours, theirs, "{name}: what rdashd's wallet tells, then dashd's");
        }
        if without_locks {
            let balances = sides[1].node.call("getbalances", "[]");
            let mine = field(&balances, "mine");
            assert_eq!(field(mine, "trusted").write(), "999.99980000");
            assert_eq!(field(mine, "untrusted_pending").write(), "999.99990000");
        }
        if name == "(b) lock" {
            // The first deposit is final and the second only locked. rdashd counts both.
            let balance = sides[1].node.call("getbalance", r#"["*",6,true]"#);
            assert_eq!(balance.write(), "999.99980000");
        }
        wallet_story.extend(told[0].iter().skip(8).cloned());
        conflicting_tips +=
            seen[0].2.iter().filter(|tip| tip.contains(r#""status":"conflicting""#)).count();
        story.extend(seen[0].0.last().cloned());

        // A client that connects now and asks for the mempool, and one connected throughout.
        let replies = sides
            .each_ref()
            .map(|side| announcements(&mut Peer::connect(&side.node), Some("mempool")));
        assert_eq!(replies[1], replies[0], "{name}: rdashd's reply to `mempool`, then dashd's");
        mempool_replies += usize::from(
            replies[0].iter().any(|i| i.starts_with("1:"))
                && replies[0].iter().any(|i| i.starts_with("31:"))
                && replies[0].iter().any(|i| i.starts_with("29:")),
        );
        for side in &mut sides {
            let new = announcements(&mut side.listener, None);
            side.announced.extend(new.into_iter().filter(|i| ["29:", "31:"].contains(&&i[..3])));
        }
        locks_announced = sides[0].announced.len();
        assert_eq!(sides[1].announced, sides[0].announced, "{name}: locks announced");
    }
    for side in &mut sides {
        side.drain(Duration::from_secs(2));
    }
    let [theirs, ours] = sides.each_ref().map(|side| &side.events);
    assert_same_events(ours, theirs);

    // The recording had what a watcher has to cope with.
    let locked = |s: &&String| s.contains("confirmations=-") && s.contains("instantlock=true");
    assert!(story.iter().any(|s| locked(&s)), "a deposit locked before it is mined: {story:?}");
    assert!(story.iter().any(|s| s.contains("chainlock=true")), "a final deposit: {story:?}");
    assert!(story.iter().any(|s| s.starts_with("-5 ")), "a deposit undone: {story:?}");
    for state in [
        r#""confirmations":0,"instantlock":true"#,
        r#""chainlock":true"#,
        r#""confirmations":-"#,
        r#""trusted":true"#,
    ] {
        assert!(
            wallet_story.iter().any(|entry| entry.contains(state)),
            "{state}: {wallet_story:?}"
        );
    }
    for topic in TOPICS.iter().filter(|topic| topic.contains("lock")) {
        assert!(theirs.iter().any(|(t, _)| t == topic), "no {topic}");
    }
    assert!(mempool_replies > 0 && locks_announced > 0, "{mempool_replies}, {locks_announced}");
    assert!(conflicting_tips > 0, "no branch lost to a ChainLock");
    assert_eq!(refusals, 2, "a second lock on a locked input, on each node");
    for side in &mut sides {
        side.node.stop();
    }
    same_hooks("stop", &mut sides, &mut hooks);
    let [theirs, ours] = sides.each_ref().map(Side::lock_lines);
    let only = |a: &BTreeSet<String>, b| a.difference(b).cloned().collect::<Vec<_>>().join("\n");
    assert_eq!(
        ours,
        theirs,
        "only rdashd's:\n{}\nonly dashd's:\n{}",
        only(&ours, &theirs),
        only(&theirs, &ours)
    );
    for what in ["processed new CLSIG", "enforcing block", "notify about lock", "Removing ISLOCK"] {
        assert!(theirs.iter().any(|line| line.contains(what)), "no line with {what:?}");
    }
    for hook in [
        "startupnotify",
        "blocknotify",
        "chainlocknotify",
        "shutdownnotify",
        "walletnotify",
        "instantsendnotify",
    ] {
        assert!(hooks.iter().any(|line| line.starts_with(hook)), "{hook} never ran");
    }
}

/// Ends the setup, whose blocks came without a pause: the notifications are the same on both
/// nodes. The ChainLocks of the coinbases are compared by themselves. Core enforces them in its
/// scheduler's thread, so their place among the notifications of their own block varies.
// Core: chainlock/handler.cpp:172-181
fn end_setup(sides: &mut [Side; 2]) {
    let [theirs, ours] = sides.each_mut().map(|side| {
        side.drain(Duration::from_secs(2));
        std::mem::take(&mut side.events)
            .into_iter()
            .partition::<Vec<_>, _>(|(topic, _)| topic.contains("chainlock"))
    });
    assert!(theirs.0.len() > 3, "{} ChainLock notifications in the setup", theirs.0.len());
    assert_eq!(ours.0, theirs.0, "the setup's ChainLocks: rdashd's, then dashd's");
    assert_same_events(&ours.1, &theirs.1);
}

fn assert_same_events(ours: &[(String, String)], theirs: &[(String, String)]) {
    for (i, event) in theirs.iter().enumerate() {
        assert_eq!(ours.get(i), Some(event), "notification {i} of {}", theirs.len());
    }
    assert_eq!(ours.len(), theirs.len());
}

/// Waits until the notify commands of one step have written the same lines on both nodes, and
/// adds them to `story`.
fn same_hooks(name: &str, sides: &mut [Side; 2], story: &mut Vec<String>) {
    let deadline = Instant::now() + scaled(30);
    loop {
        let [theirs, ours] = sides.each_ref().map(|side| side.new_hooks());
        if ours == theirs {
            // A command that only one node runs would still come.
            std::thread::sleep(Duration::from_millis(200));
            let settled = sides.each_ref().map(|side| side.new_hooks());
            if settled.iter().all(|lines| *lines == theirs) {
                sides.iter_mut().for_each(|side| side.hooks_taken += theirs.len());
                story.extend(theirs);
                return;
            }
        }
        assert!(Instant::now() < deadline, "{name}: rdashd's {ours:?}, dashd's {theirs:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn json(text: &str) -> String {
    common::net::json_str(text)
}
