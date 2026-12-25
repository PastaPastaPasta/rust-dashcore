use dash_evo::types::RawMnType;
use dash_p2p::{CommandString, ConnectionType, Permissions};
use dash_p2p_core::{GetData, InvType, Inventory};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_pkc::bls::BlsSchemeKind;
use dash_pkc::bls::core::BlsPkValue;
use dash_primitives::QuorumHash;
use dash_types::codec::BaseCodec;
use dash_types::{Hashable, Numeric};
use dashd_p2p::fingerprint::{IdentityOptions, local_identity};
use dashd_p2p::processing::platformban::PlatformBanHandler;
use dashd_p2p::processing::seams::{MasternodeSeams, OperatorKeyRef};
use dashd_p2p::processing::serve_mnlistdiff::NoEvoServe;
use dashd_p2p::sim::masternode::{FakeMnList, FakeMnNet};
use dashd_p2p::sim::{PeerVersionMsg, SIM_START, Sim};
use dashd_p2p::{ProcessorOptions, Seams};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::p2p::node_registry;

/// One mined quorum, which signs at every height, and how often its key was read.
struct OneQuorum(LlmqType, QuorumHash, BlsPkValue, AtomicUsize);

impl QuorumLookup for OneQuorum {
    fn quorum_public_key(
        &self,
        t: LlmqType,
        hash: &QuorumHash,
    ) -> Result<Option<BlsPkValue>, StoreError> {
        self.3.fetch_add(1, Ordering::Relaxed);
        Ok((t == self.0 && *hash == self.1).then(|| self.2.clone()))
    }

    fn is_signing_quorum(
        &self,
        t: LlmqType,
        hash: &QuorumHash,
        height: u32,
        count: usize,
    ) -> Result<bool, StoreError> {
        assert_eq!((height, count), (0, 4));
        Ok(t == self.0 && *hash == self.1)
    }
}

fn bytes<const N: usize>(row: &Value, field: &str) -> [u8; N] {
    let hex = row[field].as_str().unwrap();
    assert_eq!(hex.len(), 2 * N);
    std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
}

fn payload(msg: &impl BaseCodec) -> Vec<u8> {
    let mut out = Vec::new();
    msg.encode(&mut out);
    out
}

#[test]
fn a_recorded_ban_is_checked_with_the_commitments_key_stored_and_served() {
    let capture: Value = serde_json::from_str(include_str!(
        "../../../../dashd-masternode/tests/fixtures/platformban/core-v24.json"
    ))
    .unwrap();
    let row = |height| {
        capture["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["case"] == "height" && r["legacy"] == false && r["height"] == height)
            .unwrap()
    };
    let row0 = row(0);
    let protx = bytes(row0, "protx");
    let hash: QuorumHash = bytes(row0, "quorum_hash").into();
    let params =
        Arc::new(ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap());
    let t = params.consensus.llmq_type_platform;
    let key = BlsPkValue::from_canonical(&bytes(row0, "public_key"), BlsSchemeKind::Basic).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let one = Arc::new(OneQuorum(t, hash, key, AtomicUsize::new(0)));
    let source = Arc::new(NodePlatformQuorums {
        lookup: one.clone(),
        runtime: rt.handle().clone(),
    });
    let metaman = Arc::new(MasternodeMetaMan::new());
    let bans: Arc<dyn PlatformBans> = Arc::new(NodePlatformBans(metaman.clone()));
    let registry =
        node_registry(Box::new(NoEvoServe), PlatformBanHandler::new(bans.clone(), source), None);
    let operator = OperatorKeyRef {
        stored: [0; 48],
        stored_legacy: false,
        pubkey_hash: [0; 32],
    };
    let list = FakeMnList::new().with(protx, operator).with_mn_type(protx, RawMnType::EVO);
    let mn = MasternodeSeams {
        net: Arc::new(FakeMnNet::new(true, Arc::new(list))),
        signer: None,
    };
    let identity = local_identity(&params, &IdentityOptions::new()).unwrap();
    let mut sim = Sim::with_masternode(
        params,
        identity,
        ProcessorOptions::default(),
        registry,
        Seams {
            platform_bans: bans,
            ..Default::default()
        },
        mn,
        |_| {},
    );
    let peer = sim.connect(1, ConnectionType::Inbound, Permissions::NONE);
    sim.handshake(&peer, PeerVersionMsg::v24(SIM_START));
    let observer = sim.connect(2, ConnectionType::Inbound, Permissions::NONE);
    sim.handshake(&observer, PeerVersionMsg::v24(SIM_START));
    while sim.pass() {}
    sim.sent(&observer);
    let ban = |height| {
        let sig = bytes::<96>(row(height), "signature");
        PlatformBan::new(protx.into(), height, hash, sig.into())
    };
    let accepted = ban(0);
    sim.admitted(&peer, "platformban", payload(&accepted)).unwrap();
    while sim.pass() {}
    let announced =
        sim.sent(&observer).iter().filter(|(cmd, _)| *cmd == CommandString::INV).count();
    assert_eq!(announced, 1);
    assert_eq!(metaman.platform_ban(&accepted.hash().to_lendian()), Some(accepted.clone()));
    let info = metaman.info(&protx.into());
    assert!(info.platform_ban);
    assert_eq!(info.platform_ban_updated, 0);
    let inv = Inventory::new(InvType::PlatformBan, accepted.hash());
    sim.admitted(&observer, "getdata", payload(&GetData::new(vec![inv]))).unwrap();
    assert_eq!(sim.sent(&observer), vec![(CommandString::PLATFORMBAN, payload(&accepted))]);
    assert_eq!(sim.shared.misbehavior(peer.handle.id()).unwrap().0, 0);

    // No block has a negative height, so this one is refused before the quorum is read.
    let below = ban(-1);
    sim.admitted(&peer, "platformban", payload(&below)).unwrap();
    while sim.pass() {}
    assert!(sim.sent(&observer).is_empty());
    assert_eq!(metaman.platform_ban(&below.hash().to_lendian()), None);
    assert_eq!(sim.shared.misbehavior(peer.handle.id()).unwrap().0, 1);

    let reads = one.3.load(Ordering::Relaxed);
    assert_eq!(reads, 1);
    sim.admitted(&peer, "platformban", payload(&accepted)).unwrap();
    while sim.pass() {}
    assert_eq!(one.3.load(Ordering::Relaxed), reads, "the composed store's dedupe skips the read");
    assert!(sim.sent(&observer).is_empty(), "the composed store's dedupe relays no resend");
    assert_eq!(metaman.platform_ban(&accepted.hash().to_lendian()), Some(accepted));
    assert_eq!(sim.shared.misbehavior(peer.handle.id()).unwrap().0, 1);
}
