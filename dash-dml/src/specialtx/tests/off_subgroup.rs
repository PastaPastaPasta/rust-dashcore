//! One operator key of the legacy scheme, [`KEY`], on the curve but outside the prime-order
//! subgroup. The key of these tests decodes, so its payload passes; the signature check then
//! refuses it. Undecodable keys are [`super::t6`]'s.

use super::super::sig::VerifyScheme;
use super::super::trivial::tests::{pro_up_rev, pro_up_serv};
use super::*;
use crate::codec::{
    ContextFreeNetInfo, DmlRecord, core_disk, decode_record, encode_diff_record,
    encode_snapshot_record,
};
use crate::testkit::{WithOperatorSig, WithSig, dmn_bytes, legacy_operator_key, legacy_sig};
use crate::{MnList, MnListDiffRecord};
use dash_evo::llmq::{BlsCheck, BlsSigValue, BlsVerdict, CommitmentReject, OperatorKeyView};
use dash_pkc::bls::core::aggregate_signatures_secure;
use dash_pkc::bls::{BlsEagerSig, BlsPoint};
use dash_primitives::{ProUpRevTx, ProUpServTx};

/// The masternode the updates name, and the seed of the key its updates are signed with.
const UPDATED: u8 = 0x21;

/// The key of these tests: legacy, on the curve and outside the subgroup.
const KEY: [u8; 48] = {
    let mut key = [0; 48];
    key[47] = 4;
    key
};
/// [`KEY`]'s point in the basic encoding, where it does not decode.
const KEY_AS_BASIC: [u8; 48] = {
    let mut key = KEY;
    key[0] = 0x80;
    key
};

fn raw(bytes: &[u8; 48], scheme: BlsSchemeKind) -> BlsLazyPk {
    BlsLazyPk::from_bytes(bytes, BlsSchemeSource::Version(scheme))
}

/// Before V24, with V19 active or not.
fn before_v24(v19: bool) -> Fixture {
    let mut fx = Fixture::v24();
    fx.rules.v24 = false;
    fx.v19 = v19;
    fx
}

/// A registration under `scheme` with its collateral as output 0 and `key` on the wire.
fn registration(scheme: BlsScheme, key: &BlsLazyPk) -> Tx {
    let p = pro_reg(scheme);
    let mut p = dash_primitives::ProRegTx::new(
        p.version(),
        p.mn_type(),
        p.mode(),
        TxHash::default(),
        0,
        p.net_info().clone(),
        p.key_id_owner(),
        crate::testkit::wire_key(key),
        p.key_id_voting(),
        p.operator_reward(),
        p.script_payout().clone(),
        p.payouts().clone(),
        p.shares().clone(),
        p.join_sigs().clone(),
        p.early_period_blocks(),
        p.early_penalty(),
        p.inputs_hash(),
        p.platform_node_id(),
        p.platform_p2p_port(),
        p.platform_http_port(),
    );
    p.reset_signature();
    reg_tx(&mut p, vec![int_collateral(), txout(COIN, p2pkh([0x55; 20]))])
}

/// A registrar update of masternode 1 under `scheme` with `key` on the wire.
fn registrar_update(scheme: BlsScheme, key: &BlsLazyPk) -> Tx {
    let p = pro_up_reg(scheme);
    let mut p = ProUpRegTx::new(
        p.version(),
        TxHash::from(*pro_tx(1).as_bytes()),
        p.mode(),
        crate::testkit::wire_key(key),
        p.key_id_voting(),
        p.script_payout().clone(),
        p.payouts().clone(),
        p.inputs_hash(),
    );
    p.reset_signature();
    up_reg_tx(&mut p)
}

#[test]
fn a_payload_with_the_key_passes_in_the_legacy_scheme_only() {
    let (honest, key) = (legacy_operator_key(7), raw(&KEY, BlsSchemeKind::Legacy));
    let mut tested = key.get();
    tested.resolve();
    assert!(matches!(tested.point(), Some(BlsPoint::OffSubgroup(_))));
    let as_basic = raw(&KEY_AS_BASIC, BlsSchemeKind::Basic);
    for v19 in [false, true] {
        let mut fx = before_v24(v19);
        fx.coins = ModelCoins::default()
            .with(outpoint(UP_COLLATERAL, 0), txout(1000 * COIN, collateral_script()));
        let fx = fx.with_mn(up_reg_mn(|_, c| {
            c.version = 1;
            c.pub_key_operator = legacy_operator_key(1);
        }));
        for tx in [
            registration(BlsScheme::Legacy, &honest),
            registration(BlsScheme::Legacy, &key),
            registrar_update(BlsScheme::Legacy, &honest),
            registrar_update(BlsScheme::Legacy, &key),
        ] {
            // The second check reads the key the first one left in the side-car.
            for read in ["first", "second"] {
                assert_eq!(verdict(fx.check(&tx)), Ok(()), "V19 {v19}, {read} read");
            }
        }
        if v19 {
            for tx in [
                registration(BlsScheme::Basic, &as_basic),
                registrar_update(BlsScheme::Basic, &as_basic),
            ] {
                for _ in 0..2 {
                    assert_reject(verdict(fx.check(&tx)), S, BAD_PROTX_KEY_NULL);
                }
            }
        }
    }
}

/// [`UPDATED`] at version 1 with operator key `key`.
fn holder(key: &BlsLazyPk) -> Arc<Dmn> {
    mn(UPDATED, |_, c| {
        c.version = 1;
        c.pub_key_operator = key.clone();
    })
}

/// The key `bytes` as a state can hold it: as its payload left it, read or not, and as each saved
/// form of the state gives it back.
fn in_a_state(bytes: &[u8; 48]) -> Vec<(&'static str, BlsLazyPk)> {
    let fresh = || raw(bytes, BlsSchemeKind::Legacy);
    let read = fresh();
    drop(read.get());
    let checked = holder(&fresh());
    drop(checked.operator_key());
    assert!(matches!(
        checked.cold.pub_key_operator.get().point(),
        Some(BlsPoint::Usable(_) | BlsPoint::OffSubgroup(_))
    ));
    let before = MnList::new([1; 32].into(), 1000, 0);
    let mut after = before.clone();
    after.apply_diff([2; 32].into(), 1001, &Default::default()).expect("the next height");
    after.try_add(holder(&fresh()), true).expect("a unique masternode");

    let row = encode_snapshot_record(&after, &ContextFreeNetInfo).expect("a snapshot row");
    let DmlRecord::Snapshot(list) =
        decode_record(row.as_bytes(), &ContextFreeNetInfo).expect("a row")
    else {
        panic!("not a snapshot")
    };
    let row = encode_diff_record(&MnListDiffRecord::build(&before, &after), &ContextFreeNetInfo);
    let row = row.expect("a diff row");
    let DmlRecord::Diff(diff) = decode_record(row.as_bytes(), &ContextFreeNetInfo).expect("a row")
    else {
        panic!("not a diff")
    };
    let entry = core_disk::decode_dmn(&mut dmn_bytes(&holder(&fresh())).as_slice());
    let stored = |dmn: &Dmn| dmn.cold.pub_key_operator.clone();
    vec![
        ("unread", fresh()),
        ("a read key's copy", read.clone()),
        ("read", read),
        ("a checked entry's", stored(&checked)),
        ("set", BlsLazyPk::from_value(fresh().get(), BlsSchemeKind::Legacy)),
        ("a snapshot row", stored(list.get(&pro_tx(UPDATED)).expect("the masternode"))),
        ("a diff row", stored(&diff.diff.added[0])),
        ("an evodb entry", stored(&entry.expect("an entry"))),
    ]
}

/// A service update of [`UPDATED`] in the legacy version, signed by `sign`.
fn service_update(sign: impl Fn(&[u8; 32]) -> BlsEagerSig) -> Tx {
    let inputs = vec![txin([0x35; 32], 0)];
    let p = pro_up_serv(BlsScheme::Legacy);
    let rebuilt = ProUpServTx::new(
        p.version(),
        p.mn_type(),
        TxHash::from(*pro_tx(UPDATED).as_bytes()),
        p.net_info().clone(),
        Vec::new().into(),
        carried_inputs_hash(&inputs),
        p.platform_node_id(),
        p.platform_p2p_port(),
        p.platform_http_port(),
    );
    let p = WithSig::with_sig(&rebuilt, p.sig());
    let p = p.with_operator_sig(sign(&payload_sig_hash(&p).expect("a preimage")));
    special(TxType::ProviderUpdateService, inputs, vec![], &p)
}

/// A revocation of [`UPDATED`] in the legacy version, signed by `sign`.
fn revocation(sign: impl Fn(&[u8; 32]) -> BlsEagerSig) -> Tx {
    let inputs = vec![txin([0x35; 32], 0)];
    let p = pro_up_rev(BlsScheme::Legacy);
    let rebuilt = ProUpRevTx::new(
        p.version(),
        TxHash::from(*pro_tx(UPDATED).as_bytes()),
        p.reason(),
        carried_inputs_hash(&inputs),
    );
    let p = WithSig::with_sig(&rebuilt, p.sig());
    let p = p.with_operator_sig(sign(&payload_sig_hash(&p).expect("a preimage")));
    special(TxType::ProviderUpdateRevoke, inputs, vec![], &p)
}

/// Provider updates of the masternode whose key is [`KEY`] pass with their signatures unchecked and
/// fail the signature check, whichever form of the state gives the key.
#[test]
fn updates_fail_the_signature_check_with_this_key_wherever_its_state_comes_from() {
    let honest = legacy_operator_key(UPDATED).to_bytes();
    for v19 in [false, true] {
        let sign = |hash: &[u8; 32]| {
            if v19 {
                crate::testkit::operator_sig(UPDATED, hash)
            } else {
                legacy_sig(UPDATED, hash)
            }
        };
        for (update, tx) in [("service", service_update(sign)), ("revocation", revocation(sign))] {
            for (bytes, refused) in [(&honest, false), (&KEY, true)] {
                for (origin, key) in in_a_state(bytes) {
                    let what = format!("{update}, V19 {v19}, {origin}, refused {refused}");
                    assert_eq!(key.to_bytes(), *bytes, "{what}");
                    let mut fx = before_v24(v19).with_mn(holder(&key));
                    assert_eq!(verdict(fx.check(&tx)), Ok(()), "{what}, signatures unchecked");
                    fx.check_sigs = true;
                    for _ in 0..2 {
                        let got = verdict(fx.check(&tx));
                        if refused {
                            assert!(is(&got, C, BAD_PROTX_SIG), "{what}: {got:?}");
                        } else {
                            assert_eq!(got, Ok(()), "{what}");
                        }
                    }
                    let state = &fx.list.get(&pro_tx(UPDATED)).expect("the masternode").cold;
                    assert_eq!(state.pub_key_operator.to_bytes(), *bytes, "{what}, afterwards");
                }
            }
        }
    }
}

/// A commitment's members' check, over one key and over two as an aggregate, with the key a list
/// entry gives, read twice from the same entry: valid with the signer's key, invalid with [`KEY`].
#[test]
fn a_members_check_fails_with_this_key_from_a_list_entry() {
    let hash = [0x5a; 32];
    let honest = legacy_operator_key(UPDATED);
    let other = legacy_operator_key(UPDATED + 1).get();
    for v19 in [false, true] {
        let scheme = VerifyScheme::after_v19(v19).kind();
        let sign = |seed| {
            let sig = if v19 {
                crate::testkit::operator_sig(seed, &hash)
            } else {
                legacy_sig(seed, &hash)
            };
            sig.value().clone()
        };
        let (one, second) = (sign(UPDATED), sign(UPDATED + 1));
        let both = aggregate_signatures_secure(&[&one, &second], &[&honest.get(), &other], scheme);
        let verdict = |sig: &BlsSigValue, keys| {
            let reject = CommitmentReject::MembersSignature;
            BlsCheck::new(sig.clone(), keys, hash, scheme, [3; 32].into(), reject, false).verdict()
        };
        for (bytes, want) in [(honest.to_bytes(), BlsVerdict::Valid), (KEY, BlsVerdict::Invalid)] {
            for (origin, key) in in_a_state(&bytes) {
                let entry = holder(&key);
                for _ in 0..2 {
                    let key = entry.operator_key();
                    assert!(key.is_valid(), "{origin}");
                    assert_eq!(verdict(&one, vec![key.clone()]), want, "{origin}, V19 {v19}");
                    assert_eq!(
                        verdict(&both, vec![key, other.clone()]),
                        want,
                        "{origin}, V19 {v19}"
                    );
                }
                assert_eq!(entry.cold.pub_key_operator.to_bytes(), bytes, "{origin}");
            }
        }
    }
}
