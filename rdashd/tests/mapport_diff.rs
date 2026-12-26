//! DIFF for port mapping (P8e): dashd and rdashd run against the same mock gateways, and every
//! request each sends must be equal, with equal log lines and the same local addresses in
//! `getnetworkinfo`.
//!
//! The mapping finds the gateways through the host's network, so the test runs itself again in
//! a network namespace of its own, where the default gateways are addresses of the same host.
//! Nothing leaves the host. Like `tor_diff`, this test cannot be skipped. It passes with v24.1
//! only: v24.0.7 maps by UPnP and by libnatpmp.
#![cfg(target_os = "linux")]

mod common;

use std::net::{IpAddr, UdpSocket};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use common::*;

const GATEWAYS: [&str; 2] = ["10.77.0.1", "2a01:4f8::1"];
const LISTEN_PORT: u16 = 20999;
/// The external port the mock gives instead of the one asked for.
const MAPPED_PORT: u16 = 40123;
const NAMESPACE: &str = "RDASHD_MAPPORT_NAMESPACE";
/// The gateways' addresses are added after the routes through them: the kernel takes no local
/// address as a new route's gateway.
const SETUP: &str = "set -e; ip link set lo up; ip link add d0 type dummy; \
    ip addr add 10.77.0.2/24 dev d0; ip addr add 2a01:4f8::2/64 dev d0 nodad; \
    ip link set d0 up; ip route add default via 10.77.0.1; \
    ip -6 route add default via 2a01:4f8::1 dev d0; \
    ip addr add 10.77.0.1/32 dev lo; ip addr add 2a01:4f8::1/128 dev lo nodad; exec \"$@\"";

/// Runs the calling test `name` again inside a new namespace; true when already in it.
fn in_namespace(name: &str) -> bool {
    if std::env::var_os(NAMESPACE).is_some() {
        return true;
    }
    let unprivileged = ["unshare", "--user", "--map-root-user", "--net"].as_slice();
    // Where users may not create namespaces, as on GitHub's hosts.
    let root = ["sudo", "-n", "--preserve-env", "unshare", "--net"].as_slice();
    let works = |prefix: &&[&str]| {
        let probe = ["ip", "link", "add", "d0", "type", "dummy"];
        let out = Command::new(prefix[0]).args(&prefix[1..]).args(probe).output();
        out.is_ok_and(|o| o.status.success())
    };
    let prefix = [unprivileged, root].into_iter().find(works);
    let prefix = prefix.expect("a network namespace, by `unshare` or `sudo -n unshare`");
    let out = Command::new(prefix[0])
        .args(&prefix[1..])
        .args(["sh", "-c", SETUP, "sh"])
        .arg(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(NAMESPACE, "1")
        .output()
        .unwrap();
    let (stdout, stderr) = (stdout(&out), stderr(&out));
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    false
}

/// What the mock gateways do.
#[derive(Clone, Copy)]
enum Mock {
    /// Nothing listens.
    Closed,
    /// PCP on both, with this result code and lifetime.
    Pcp(u8, u32),
    /// NAT-PMP alone on the IPv4 one, with these result codes for the address and the mapping,
    /// and PCP on the IPv6 one.
    Natpmp(u8, u8),
}

/// The answer to a PCP request: 1.2.3.4, or the IPv6 address to open.
fn pcp_answer(request: &[u8], result: u8, lifetime: u32) -> Vec<u8> {
    let mut out = request.to_vec();
    out[1] |= 0x80;
    out[3] = result;
    out[4..8].copy_from_slice(&lifetime.to_be_bytes());
    out[8..24].fill(0);
    out[42..44].copy_from_slice(&MAPPED_PORT.to_be_bytes());
    if out[44..56] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] {
        out[56..].copy_from_slice(&[1, 2, 3, 4]);
    }
    out
}

fn natpmp_answer(request: &[u8], address_result: u8, mapping_result: u8) -> Vec<u8> {
    if request[0] == 2 {
        return vec![0, 0x81, 0, 1, 0, 0, 0, 9];
    }
    let result = [address_result, mapping_result][usize::from(request[1] != 0)];
    let mut out = vec![0, 128 + request[1], 0, result, 0, 0, 0, 9];
    if request[1] == 0 {
        out.extend([1, 2, 3, 4]);
    } else {
        out.extend(&request[4..6]);
        out.extend(MAPPED_PORT.to_be_bytes());
        out.extend(&request[8..]);
    }
    out
}

impl Mock {
    fn answer(self, gateway: IpAddr, request: &[u8]) -> Vec<u8> {
        match self {
            Self::Natpmp(address, mapping) if gateway.is_ipv4() => {
                natpmp_answer(request, address, mapping)
            }
            Self::Pcp(result, lifetime) => pcp_answer(request, result, lifetime),
            Self::Closed | Self::Natpmp(..) => pcp_answer(request, 0, 2400),
        }
    }
}

/// The mock's threads, and each request in the order it came, without its nonce.
struct Gateways {
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Gateways {
    fn start(mock: Mock) -> Self {
        let requests = Arc::<Mutex<Vec<String>>>::default();
        let stop = Arc::<AtomicBool>::default();
        let on = if matches!(mock, Mock::Closed) {
            &[][..]
        } else {
            &GATEWAYS
        };
        let serve = |gateway: &&str| {
            let gateway: IpAddr = gateway.parse().unwrap();
            let socket = UdpSocket::bind((gateway, 5351)).unwrap();
            socket.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
            let (requests, stop) = (Arc::clone(&requests), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut buf = [0; 2048];
                while !stop.load(Ordering::SeqCst) {
                    let Ok((n, from)) = socket.recv_from(&mut buf) else {
                        continue;
                    };
                    let request = &mut buf[..n];
                    let answer = mock.answer(gateway, request);
                    if request[0] == 2 {
                        request[24..36].fill(0);
                    }
                    requests.lock().unwrap().push(format!("{request:02x?}"));
                    let _ = socket.send_to(&answer, from);
                }
            })
        };
        let threads = on.iter().map(serve).collect();
        Self {
            requests,
            stop,
            threads,
        }
    }

    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads {
            thread.join().unwrap();
        }
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// A log line of the mapping's without its time stamp, and with a PCP answer's nonce blanked.
fn mapping_line(line: &str) -> Option<String> {
    const KEPT: [&str; 7] = [
        "portmap: ",
        "pcp: ",
        "natpmp: ",
        "mapport thread ",
        "AddLocal(1.2.3.4",
        "AddLocal([2a01:4f8::2]:40123",
        "Option '-upnp",
    ];
    if !KEPT.iter().any(|k| line.contains(k)) {
        return None;
    }
    let mut line = line.split_once(' ')?.1.to_owned();
    let received = "Received response of 60 bytes: ";
    if let Some(at) = line.find(received) {
        let nonce = at + received.len() + 48;
        line.replace_range(nonce..nonce + 24, "<nonce>");
    }
    Some(line)
}

struct Run {
    requests: Vec<String>,
    log: Vec<String>,
    local: String,
}

/// Runs `binary` until its log shows how `case` ends, and stops it.
fn run(binary: &Path, home: &Path, datadir: &Path, case: &Case<'_>) -> Run {
    std::fs::create_dir_all(datadir).unwrap();
    let gateways = Gateways::start(case.mock);
    let bind = format!("-bind=10.77.0.2:{LISTEN_PORT}");
    let mut extra = vec!["-dnsseed=0", "-connect=0", "-listenonion=0", "-debug=net", &bind];
    extra.extend(case.args);
    if binary != Path::new(RDASHD) {
        extra.push("-disablewallet");
    }
    let node = RpcNode::start_on(binary, home, datadir, &extra);
    let log = debug_log(datadir);
    let (until, times) = case.until;
    wait_until(until, || read(&log).matches(until).count() >= times);
    let info = node.call("getnetworkinfo", "[]").result().to_owned();
    let at = info.find(r#""localaddresses":"#).unwrap();
    let local = info[at..=at + info[at..].find(']').unwrap()].to_owned();
    node.node.stop_ok(libc::SIGTERM);
    Run {
        requests: gateways.finish(),
        log: read(&log).lines().filter_map(mapping_line).collect(),
        local,
    }
}

struct Case<'a> {
    name: &'a str,
    mock: Mock,
    args: &'a [&'a str],
    /// The log text that ends the case, and how often it comes.
    until: (&'a str, usize),
    /// How many requests the gateways get.
    requests: usize,
    /// Whether 1.2.3.4 becomes one of our addresses.
    learned: bool,
}

#[test]
fn port_mapping_matches_dashd_v24() {
    if !in_namespace("port_mapping_matches_dashd_v24") {
        return;
    }
    let on = ["-natpmp", "-discover"].as_slice();
    let opened = ("portmap: Added mapping pcp:[2a01:4f8::2]", 1);
    let case = |name, mock, args, until, requests, learned| Case {
        name,
        mock,
        args,
        until,
        requests,
        learned,
    };
    let cases = [
        case("mapped", Mock::Pcp(0, 2400), on, opened, 2, true),
        case("undiscovered", Mock::Pcp(0, 2400), &["-natpmp", "-discover=0"], opened, 2, false),
        case("upnp", Mock::Pcp(0, 2400), &["-upnp", "-discover"], opened, 2, true),
        case("natpmp", Mock::Natpmp(0, 0), on, opened, 4, true),
        case("no-address", Mock::Natpmp(3, 0), on, opened, 3, false),
        case("no-mapping", Mock::Natpmp(0, 2), on, opened, 4, false),
        case("taken", Mock::Pcp(8, 0), on, ("because of a NO_RESOURCES error", 1), 2, false),
        case("refused", Mock::Pcp(2, 0), on, ("Mapping failed with result", 2), 2, false),
        case("short", Mock::Pcp(0, 29), on, ("impossibly short mapping lifetime", 1), 2, true),
        case("closed", Mock::Closed, on, ("Could not receive response", 2), 0, false),
        case("no-gateway", Mock::Closed, on, ("Could not determine IPv6", 1), 0, false),
    ];
    let dashd = require_dashd();
    let (home, _) = home_and_datadir();
    for case in cases {
        let name = case.name;
        if name == "no-gateway" {
            for family in ["-4", "-6"] {
                let args = [family, "route", "del", "default"];
                let out = Command::new("ip").args(args).output().unwrap();
                assert!(out.status.success(), "{}", stderr(&out));
            }
        }
        let [core, ours] =
            [(dashd.as_path(), "dashd"), (Path::new(RDASHD), "rdashd")].map(|(binary, who)| {
                run(binary, home.path(), &home.path().join(format!("{name}-{who}")), &case)
            });
        assert_eq!(ours.requests, core.requests, "{name}: requests");
        assert_eq!(ours.log, core.log, "{name}: log");
        assert_eq!(ours.local, core.local, "{name}: local addresses");
        assert_eq!(core.requests.len(), case.requests, "{name}: {:#?}", core.requests);
        assert_eq!(core.local.contains("1.2.3.4"), case.learned, "{name}: {}", core.local);
    }
}
