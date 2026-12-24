//! The peer-to-peer debug-log lines Core's functional tests look for (`asserted_log_lines.txt`,
//! US-NODE-12): one scripted peer plays each step to a dashd v24 and to an rdashd, and both must
//! log the same lines.
#![cfg(unix)]

mod common;

use std::net::TcpStream;
use std::time::{Duration, Instant};

use common::RetainedHome;
use common::net::{Binary, Node, Record, TIME_GENESIS_BLOCK, run_on_both, scaled, wait_for};
use common::peer::version_payload;
use common::wire::Wire;
use dash_p2p_transport::Magic;
use dash_params::{ChainParamsBuilder, Network, Release};

/// A node of `binary` that relays transactions and listens, with `extra`.
fn node(binary: &Binary, home: &RetainedHome, index: usize, extra: &[&str]) -> Node {
    let mut node = Node::new(binary, home, index, extra);
    node.blocksonly = false;
    node.start_with(Some(TIME_GENESIS_BLOCK), &[]);
    node
}

/// The framework's `version` at protocol `version`, with `fRelay`.
fn version(node: &Node, version: i32, relay: bool) -> Vec<u8> {
    let mut out = version_payload(node.p2p_port);
    out[..4].copy_from_slice(&version.to_le_bytes());
    let at = out.len() - 34;
    out[at] = u8::from(relay);
    out
}

/// A V1 connection to `node`, nothing sent.
fn dial(node: &Node) -> Wire {
    let sock = TcpStream::connect(("127.0.0.1", node.p2p_port)).expect("the node listens");
    sock.set_read_timeout(Some(Duration::from_millis(20))).expect("timeout");
    sock.set_nodelay(true).expect("nodelay");
    let regtest = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    Wire::v1(sock, Magic::from_bytes(regtest.message_start))
}

/// Takes messages until `command`; the commands taken, it included.
fn take_until(wire: &mut Wire, command: &str) -> Vec<String> {
    let deadline = Instant::now() + scaled(60);
    let mut seen = Vec::new();
    loop {
        while let Some(m) = wire.inbox.pop_front() {
            seen.push(m.command.as_str().to_owned());
            if m.command.as_str() == command {
                return seen;
            }
        }
        wire.pump().expect("the connection");
        assert!(Instant::now() < deadline, "no {command} from the node: {seen:?}");
    }
}

/// `log`'s lines with one of `marks`, without their time.
fn marked(log: &str, marks: &[&str]) -> String {
    let lines = log.lines().filter(|l| marks.iter().any(|m| l.contains(m)));
    lines.map(|l| l.split_once(' ').expect("a timed line").1).collect::<Vec<_>>().join("\n")
}

/// p2p_sendtxrcncl.py's receiving half, and what each peer gets before `verack`: what the node
/// makes of `sendtxrcncl` with `-txreconciliation`, with `-blocksonly` beside it, and without it.
// Core: test/functional/p2p_sendtxrcncl.py:155-216
#[test]
fn sendtxrcncl_is_answered_and_logged_as_dashd_does() {
    const V24: i32 = 70242;
    let offer = |version: u32| {
        let payload = [&version.to_le_bytes()[..], &2u64.to_le_bytes()].concat();
        ("sendtxrcncl", payload)
    };
    let verack = || ("verack", Vec::new());
    let registered = "(sendtxrcncl received from already registered peer); disconnecting";
    let ignored = "ignored, as our node does not have txreconciliation enabled";
    // Each peer: the node it dials, its protocol version and `fRelay`, what it sends after the
    // node's `verack`, the line that ends its step, and whether the node drops it.
    let steps = [
        (0, V24, true, vec![offer(1), offer(1)], registered, true),
        (0, V24, true, vec![offer(2), verack()], "Register peer=1", false),
        (0, V24, true, vec![offer(0)], "txreconciliation protocol violation", true),
        (0, 70234, true, vec![offer(1)], "Ignore unexpected txreconciliation signal", false),
        (0, V24, true, vec![verack(), offer(1)], "sendtxrcncl received after verack", true),
        (0, V24, false, vec![offer(1)], "indicated no tx relay to us; disconnecting", true),
        (0, V24, true, vec![verack()], "Forget txreconciliation state of peer=6", false),
        (1, V24, true, vec![offer(1)], "we indicated no tx relay; disconnecting", true),
        (2, V24, true, vec![offer(1)], ignored, false),
    ];
    run_on_both("sendtxrcncl", |binary| {
        let home = RetainedHome::new("p2p-lines-");
        let mut nodes = [
            node(binary, &home, 0, &["-txreconciliation"]),
            node(binary, &home, 1, &["-txreconciliation", "-blocksonly"]),
            node(binary, &home, 2, &[]),
        ];
        let mut record = Record::default();
        let mut ids = [0; 3];
        for (on, protocol, relay, sends, line, drops) in &steps {
            let node = &nodes[*on];
            let id = ids[*on];
            ids[*on] += 1;
            let from = node.log_len();
            let mut wire = dial(node);
            let send = |wire: &mut Wire, command, payload| {
                wire.send(command, payload, scaled(60)).expect("the connection");
            };
            send(&mut wire, "version", version(node, *protocol, *relay));
            record
                .push(&format!("{line}: before verack"), take_until(&mut wire, "verack").join(" "));
            for (command, payload) in sends {
                send(&mut wire, command, payload.clone());
            }
            wait_for(line, 60, || node.log_since(from).contains(line));
            let gone = format!("Cleared nodestate for peer={id}");
            if *drops {
                wait_for(&gone, 60, || node.log_since(from).contains(&gone));
            }
            drop(wire);
            wait_for(&gone, 60, || node.log_since(from).contains(&gone));
            let log = node.log_since(from);
            assert!(log.contains("received: sendtxrcncl") || !sends.contains(&offer(1)), "{log}");
            record.push(
                line,
                marked(&log, &["txrcncl", "txreconc", "Pre-register", "Register peer"]),
            );
        }
        for node in &mut nodes {
            node.stop();
        }
        record
    });
}
