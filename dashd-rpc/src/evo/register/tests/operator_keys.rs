//! `getnewoperatorkey` and `getoperatorkey`.

use dash_dml::MnType;
use dash_pkc::bls::BlsLazyPk;

use super::update::masternode;
use super::*;
use crate::evo::bls;

/// A wallet whose operator keys have these bytes as their secrets.
const KEYS: [u8; 4] = [0x21, 0x22, 0x23, 0x24];

fn rig(change: impl FnOnce(&Rig)) -> Rig {
    let setup = Setup {
        v24: true,
        descriptors: true,
        legacy_mn: false,
    };
    let rig = setup.rig();
    let keys = KEYS.map(|n| {
        let public = bls::public_key(&[n; 32]).to_bytes(BlsSchemeKind::Basic);
        ([n; 32], public)
    });
    rig.wallet.edit(|data| data.operator_keys = keys.to_vec());
    change(&rig);
    rig
}

impl Rig {
    fn plain(&self, command: &str, params: &str) -> Result<String, (i32, String)> {
        let request = JsonRpcRequest {
            method: command.into(),
            params: UniValue::read(params.as_bytes()).unwrap(),
            ..JsonRpcRequest::default()
        };
        let reply = self.server.execute(&request);
        reply.map(|reply| reply.write()).map_err(|e| (e.code(), text(&e)))
    }
}

fn reply(index: usize) -> String {
    let secret = [KEYS[index]; 32];
    let public = bls::public_key(&secret).to_bytes(BlsSchemeKind::Basic);
    let (secret, public) = (hex(&secret), hex(&public));
    format!(r#"{{"index":{index},"secret":"{secret}","public":"{public}","scheme":"basic"}}"#)
}

/// A masternode with the operator key `n`, as a payload of `version` gives it.
fn takes(n: u8, version: ProTxVersion) -> impl FnOnce(&Rig) {
    move |rig| {
        let legacy = BlsSchemeKind::from_legacy(version == ProTxVersion::LegacyBls);
        rig.state().masternode = Some(masternode(version, MnType::Regular, |cold| {
            cold.pub_key_operator = BlsLazyPk::from_value(bls::public_key(&[n; 32]), legacy);
        }));
    }
}

// Core: v24.1 rpc/evo.cpp getnewoperatorkey, getoperatorkey
#[test]
fn a_key_is_issued_and_read_again() {
    let rig = rig(|_| {});
    let unknown = (-8, "operator key 0 has not been issued by this wallet".to_owned());
    assert_eq!(rig.plain("getoperatorkey", "[0]"), Err(unknown));
    assert_eq!(rig.plain("getnewoperatorkey", "[]"), Ok(reply(0)));
    assert_eq!(rig.plain("getnewoperatorkey", "[]"), Ok(reply(1)));
    assert_eq!(rig.plain("getoperatorkey", "[0]"), Ok(reply(0)));

    let range = (-8, "Operator key index out of range".to_owned());
    for index in ["-1", "2147483648", "4294967296"] {
        assert_eq!(rig.plain("getoperatorkey", &format!("[{index}]")), Err(range.clone()));
    }
    let unknown = (-8, "operator key 2147483647 has not been issued by this wallet".to_owned());
    assert_eq!(rig.plain("getoperatorkey", "[2147483647]"), Err(unknown));
}

/// A key that a masternode of the list has is passed over, in whichever scheme.
#[test]
fn a_key_in_the_list_is_passed_over() {
    for version in [ProTxVersion::LegacyBls, ProTxVersion::BasicBls] {
        let rig = rig(takes(KEYS[1], version));
        assert_eq!(rig.plain("getnewoperatorkey", "[]"), Ok(reply(2)));
        assert_eq!(rig.plain("getoperatorkey", "[1]"), Ok(reply(1)));
    }
}

#[test]
fn a_locked_wallet_and_one_that_scans_give_no_key() {
    let rig = rig(|_| {});
    let scan = rig.wallet.reserve_rescan(false).unwrap();
    let scanning = "Wallet is currently rescanning. Abort existing rescan or wait.";
    assert_eq!(rig.plain("getnewoperatorkey", "[]"), Err((-4, scanning.to_owned())));
    drop(scan);
    assert_eq!(rig.plain("getnewoperatorkey", "[]"), Ok(reply(0)));

    rig.encrypt();
    let locked = Err((-13, PREFIXED.to_owned()));
    assert_eq!(rig.plain("getnewoperatorkey", "[]"), locked);
    assert_eq!(rig.plain("getoperatorkey", "[-1]"), locked);
    rig.unlock(false);
    assert_eq!(rig.plain("getoperatorkey", "[0]"), Ok(reply(0)));
}

/// A pruned node may have missed that a key was used.
#[test]
fn a_pruned_node_warns() {
    let rig = rig(|rig| rig.chain.prune(0..=0));
    let UniValue::Obj(reply) =
        UniValue::read(rig.plain("getnewoperatorkey", "[]").unwrap().as_bytes()).unwrap()
    else {
        panic!("an object");
    };
    let (name, warnings) = reply.last().unwrap();
    assert_eq!(name, "warnings");
    assert!(warnings.write().starts_with(r#"["This node is pruned, so provider transactions"#));
    assert!(!rig.plain("getoperatorkey", "[0]").unwrap().contains("warnings"));
}
