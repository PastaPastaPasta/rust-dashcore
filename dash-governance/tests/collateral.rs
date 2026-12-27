//! L0: `IsCollateralValid`'s confirmation window and a lookup that finds nothing
//! (v24.1.0-rc.3 `governance/object.cpp:781-866`) on the fee transactions of the Core-produced
//! regtest network (`common`). The texts are Core's, written out.

mod common;

use common::fixture;
use dash_consensus::decode_tx;
use dash_governance::collateral::{CollateralInfo, FoundCollateral, NoCollateral};
use dash_governance::object::{
    self, Check, FEE_CONFIRMATIONS, MIN_RELAY_FEE_CONFIRMATIONS, PROPOSAL, collateral_valid,
    is_valid_locally,
};
use dash_governance::strings::hash_hex;

#[test]
fn the_confirmation_window_and_each_refusal() {
    assert_eq!((MIN_RELAY_FEE_CONFIRMATIONS, FEE_CONFIRMATIONS), (1, 6));
    let fx = fixture();
    let collaterals = fx.json["collaterals"].as_object().expect("collaterals");
    let mut checked = 0;
    for (obj, _) in fx.objects.iter().filter(|(o, _)| object::object_type(o) == PROPOSAL) {
        let txid = object::txid_bytes(&obj.collateral_hash());
        let Some(c) = collaterals.values().find_map(|c| {
            let bytes = common::unhex(c["hex"].as_str()?);
            let tx = decode_tx(&mut bytes.as_slice()).ok()?.into_value();
            (object::txid_bytes(&tx.txid()) == txid).then(|| CollateralInfo::of(&tx, [0; 32]))
        }) else {
            continue;
        };
        let check = |confirmations| {
            collateral_valid(
                obj,
                Ok(FoundCollateral {
                    info: &c,
                    confirmations,
                }),
            )
        };
        let id = hash_hex(&txid);
        let refused = |info: &CollateralInfo| {
            let found = FoundCollateral {
                info,
                confirmations: 6,
            };
            let v = collateral_valid(obj, Ok(found));
            assert!(!v.valid && !v.missing_confirmations);
            v.error
        };
        let odd = CollateralInfo {
            outputs_standard: false,
            ..c.clone()
        };
        assert_eq!(
            refused(&odd),
            format!("Invalid Script in collateral tx {id}, outputs must be P2PKH or unspendable")
        );
        let mut small = c.clone();
        small.burns.iter_mut().for_each(|(_, value)| *value = object::PROPOSAL_FEE - 1);
        let no_burn = CollateralInfo {
            burns: Vec::new(),
            ..c.clone()
        };
        for info in [&small, &no_burn] {
            let hash = hash_hex(&object::hash(obj));
            assert_eq!(
                refused(info),
                format!(
                    "Couldn't find opReturn {hash} burning at least 1.00 in collateral tx {id}"
                )
            );
        }
        for (why, text) in [
            (
                NoCollateral::NotRunning,
                "Can't look up collateral, the governance collateral index isn't running".into(),
            ),
            (
                NoCollateral::NotSynced,
                "Can't look up collateral until the governance collateral index has synced".into(),
            ),
            (NoCollateral::Missing, format!("Can't find collateral tx {id}")),
        ] {
            let v = collateral_valid(obj, Err(why));
            assert_eq!((v.valid, v.missing_confirmations, &v.error), (false, false, &text));
            let check = Check::Collateral {
                list: &fx.list,
                found: Err(why),
            };
            let v = is_valid_locally(obj, false, check, &common::params());
            assert_eq!(v.error, format!("Invalid proposal collateral: {text}"));
        }
        let short = |n: i32, verdict: &str| {
            format!(
                "Collateral requires at least 6 confirmations to be relayed throughout the network (it has only {n}), {verdict}"
            )
        };
        for (n, missing) in [(0, false), (1, true), (5, true)] {
            let v = check(n);
            assert!(!v.valid, "{n}");
            assert_eq!(v.missing_confirmations, missing, "{n}");
            let verdict = if missing {
                "pre-accepted -- waiting for required confirmations"
            } else {
                "rejected -- try again later"
            };
            assert_eq!(v.error, short(n, verdict));
        }
        let six = check(6);
        assert!(six.valid && !six.missing_confirmations, "{}", six.error);
        checked += 1;
    }
    assert!(checked > 0, "a proposal with its collateral");
}
