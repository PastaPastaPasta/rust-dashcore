//! P6b quorum-rotation-info serving boundaries in the processor simulation.

use std::sync::{Arc, Mutex};

use dash_p2p::ConnectionType;
use dash_p2p::conn::Permissions;
use dash_p2p_core::{GetQrInfo, ProtocolVersion};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_primitives::BlockHash;
use dash_types::Numeric;
use dash_types::codec::BaseCodec;
use dashd_p2p::fingerprint::{IdentityOptions, local_identity};
use dashd_p2p::processing::logic::ProcessorOptions;
use dashd_p2p::processing::seams::{EvoServe, QrInfoAnswer, QrInfoError};
use dashd_p2p::sim::{PeerVersionMsg, SIM_START, Sim, SimPeer};
use dashd_p2p::{Registry, Seams};

mod log_capture;

fn sim(seams: Seams) -> Sim {
    let params =
        Arc::new(ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap());
    let identity = local_identity(&params, &IdentityOptions::new()).unwrap();
    Sim::with(params, identity, ProcessorOptions::default(), Registry::new(), seams, |_| {})
}

fn peer(sim: &mut Sim, n: u8, version: i32) -> SimPeer {
    let peer = sim.connect(n, ConnectionType::Inbound, Permissions::NONE);
    sim.handshake(
        &peer,
        PeerVersionMsg {
            version,
            ..PeerVersionMsg::v24(SIM_START)
        },
    );
    sim.sent(&peer);
    peer
}

fn request(base_count: usize) -> Vec<u8> {
    let request = GetQrInfo::new(vec![BlockHash::ZERO; base_count], BlockHash::ZERO, false);
    let mut payload = Vec::new();
    request.encode(&mut payload);
    payload
}

fn score(sim: &Sim, peer: &SimPeer) -> i32 {
    sim.shared.misbehavior(peer.handle.id()).unwrap().0
}

#[test]
fn base_hashes_at_limit_are_decoded_and_oversize_scores() {
    let mut sim = sim(Seams::default());
    let at_limit = peer(&mut sim, 1, 70242);
    sim.admitted(&at_limit, "getqrinfo", request(4096)).unwrap();
    assert_eq!(score(&sim, &at_limit), 0);
    assert!(sim.sent(&at_limit).is_empty());

    let over_limit = peer(&mut sim, 2, 70242);
    sim.admitted(&over_limit, "getqrinfo", request(4097)).unwrap();
    assert_eq!(score(&sim, &over_limit), 100);
    assert!(sim.sent(&over_limit).is_empty());
}

#[test]
fn malformed_getqrinfo_scores_without_a_reply() {
    let mut sim = sim(Seams::default());
    let peer = peer(&mut sim, 1, 70242);
    sim.admitted(&peer, "getqrinfo", vec![0]).unwrap();
    assert_eq!(score(&sim, &peer), 100);
    assert!(sim.sent(&peer).is_empty());
}

/// With no builder installed the request ends with no reply, no score and no log line.
// Core: v24.0.2 src/net_processing.cpp:5689-5705
#[test]
fn no_builder_drops_the_request_silently() {
    let mut sim = sim(Seams::default());
    let peer = peer(&mut sim, 1, 70242);
    let log = log_capture::capture(&["net"]);
    sim.admitted(&peer, "getqrinfo", request(0)).unwrap();
    let lines = log.lines().clone();
    drop(log);
    assert!(lines.iter().all(|l| !l.contains("getquorumrotationinfo")), "{lines:?}");
    assert_eq!(score(&sim, &peer), 0);
    assert!(sim.sent(&peer).is_empty());
}

fn refused(error: QrInfoError) -> Option<QrInfoAnswer> {
    Some(QrInfoAnswer {
        diffs_built: 5,
        reply: Err(error),
    })
}

#[derive(Clone)]
struct LegacyProbe(Arc<Mutex<Vec<(i32, bool)>>>);

impl EvoServe for LegacyProbe {
    fn qrinfo(
        &self,
        _request: &GetQrInfo,
        version: ProtocolVersion,
        legacy: bool,
    ) -> Option<QrInfoAnswer> {
        self.0.lock().unwrap().push((version.get(), legacy));
        refused(QrInfoError::Unavailable("not available".into()))
    }
}

struct RefusalProbe(QrInfoError);

impl EvoServe for RefusalProbe {
    fn qrinfo(
        &self,
        _request: &GetQrInfo,
        _version: ProtocolVersion,
        _legacy: bool,
    ) -> Option<QrInfoAnswer> {
        refused(self.0.clone())
    }
}

fn reply_bytes() -> Vec<u8> {
    vec![0xde, 0xad, 0xbe, 0xef]
}

struct SuccessProbe;

impl EvoServe for SuccessProbe {
    fn qrinfo(
        &self,
        _request: &GetQrInfo,
        _version: ProtocolVersion,
        _legacy: bool,
    ) -> Option<QrInfoAnswer> {
        dashd_p2p::processing::peer::assert_no_header_cell();
        Some(QrInfoAnswer {
            diffs_built: 6,
            reply: Ok(reply_bytes()),
        })
    }
}

#[test]
fn successful_build_sends_the_reply_unchanged() {
    let expected = reply_bytes();
    let mut sim = sim(Seams {
        evo: Arc::new(SuccessProbe),
        ..Seams::default()
    });
    let peer = peer(&mut sim, 1, 70242);
    sim.admitted(&peer, "getqrinfo", request(0)).unwrap();
    let sent = sim.sent(&peer);
    assert_eq!(score(&sim, &peer), 0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0.as_str(), "qrinfo");
    assert_eq!(sent[0].1, expected);
}

#[test]
fn refusal_outcomes_match_core_scores() {
    let mut unavailable = sim(Seams {
        evo: Arc::new(RefusalProbe(QrInfoError::Unavailable("missing".into()))),
        ..Seams::default()
    });
    let unavailable_peer = peer(&mut unavailable, 1, 70242);
    unavailable.admitted(&unavailable_peer, "getqrinfo", request(0)).unwrap();
    assert_eq!(score(&unavailable, &unavailable_peer), 0);
    assert!(unavailable.sent(&unavailable_peer).is_empty());

    let mut refused = sim(Seams {
        evo: Arc::new(RefusalProbe(QrInfoError::Refused("invalid".into()))),
        ..Seams::default()
    });
    let refused_peer = peer(&mut refused, 1, 70242);
    refused.admitted(&refused_peer, "getqrinfo", request(0)).unwrap();
    assert_eq!(score(&refused, &refused_peer), 1);
    assert!(refused.sent(&refused_peer).is_empty());
}

#[test]
fn legacy_construction_follows_the_common_version() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seams = Seams {
        evo: Arc::new(LegacyProbe(Arc::clone(&seen))),
        ..Seams::default()
    };
    let mut sim = sim(seams);
    let unversioned = peer(&mut sim, 1, 70228);
    sim.admitted(&unversioned, "getqrinfo", request(0)).unwrap();
    let old = peer(&mut sim, 2, 70235);
    sim.admitted(&old, "getqrinfo", request(0)).unwrap();
    let current = peer(&mut sim, 3, 70236);
    sim.admitted(&current, "getqrinfo", request(0)).unwrap();
    assert_eq!(*seen.lock().unwrap(), [(70228, true), (70235, true), (70236, false)]);
    assert!(
        sim.sent(&unversioned).is_empty()
            && sim.sent(&old).is_empty()
            && sim.sent(&current).is_empty()
    );
}

fn limited(peer: &SimPeer, command: &str) -> String {
    format!("{command} rate limited, ignoring request, peer={}", peer.handle.id())
}

/// Sends `getqrinfo` until one is ignored: how many were not.
fn answered(sim: &mut Sim, peer: &SimPeer) -> usize {
    let mut answered = 0;
    loop {
        let log = log_capture::capture(&["net"]);
        sim.admitted(peer, "getqrinfo", request(0)).unwrap();
        let lines = log.lines().clone();
        drop(log);
        if lines.contains(&limited(peer, "getqrinfo")) {
            assert_eq!(lines, [limited(peer, "getqrinfo")], "and nothing else");
            return answered;
        }
        answered += 1;
        assert!(answered < 1000, "never limited");
    }
}

/// A `getqrinfo` costs the diffs its reply holds, also when it is refused: 100 pay for 17 replies
/// of six, the last one overdrawing by two, and for 20 refusals of five. A peer over its allowance
/// gets no reply and no points, and waits until the overdraft is paid back.
// Core: v24.1.0-rc.3 net_processing.cpp:5928-5964, :6566-6579
#[test]
fn getqrinfo_costs_what_it_built() {
    let mut served = sim(Seams {
        evo: Arc::new(SuccessProbe),
        ..Seams::default()
    });
    served.clock.set_mock_time(SIM_START);
    let paying = peer(&mut served, 1, 70242);
    assert_eq!(answered(&mut served, &paying), 17);
    assert_eq!(served.sent(&paying).len(), 17);
    assert_eq!(score(&served, &paying), 0);
    served.clock.set_mock_time(SIM_START + 29);
    assert_eq!(answered(&mut served, &paying), 0, "two owed and less than one left");
    served.clock.set_mock_time(SIM_START + 31);
    assert_eq!(answered(&mut served, &paying), 1);

    let mut refusing = sim(Seams {
        evo: Arc::new(RefusalProbe(QrInfoError::Refused("invalid".into()))),
        ..Seams::default()
    });
    refusing.clock.set_mock_time(SIM_START);
    let asking = peer(&mut refusing, 1, 70242);
    assert_eq!(answered(&mut refusing, &asking), 20);
    assert_eq!(score(&refusing, &asking), 20);
}

/// The malformed request scores before the allowance is looked at.
#[test]
fn a_malformed_getqrinfo_scores_over_the_allowance() {
    let mut sim = sim(Seams {
        evo: Arc::new(SuccessProbe),
        ..Seams::default()
    });
    sim.clock.set_mock_time(SIM_START);
    let peer = peer(&mut sim, 1, 70242);
    answered(&mut sim, &peer);
    sim.admitted(&peer, "getqrinfo", request(4097)).unwrap();
    assert_eq!(score(&sim, &peer), 100);
}

/// `noban` peers have no allowance to run out of.
#[test]
fn noban_peers_are_not_limited() {
    let mut sim = sim(Seams {
        evo: Arc::new(SuccessProbe),
        ..Seams::default()
    });
    sim.clock.set_mock_time(SIM_START);
    let peer = sim.connect(1, ConnectionType::Inbound, Permissions::NO_BAN);
    sim.handshake(&peer, PeerVersionMsg::v24(SIM_START));
    sim.sent(&peer);
    for _ in 0..40 {
        sim.admitted(&peer, "getqrinfo", request(0)).unwrap();
    }
    assert_eq!(sim.sent(&peer).len(), 40);
}
