//! The commands and options that v24.1 adds, each in calls that succeed on dashd and give the same
//! reply on rdashd. `getnewoperatorkey` with a key that a masternode has is in
//! `story_masternode_diff`.
//!
//! Cannot be skipped (`common::require_dashd`).
#![cfg(unix)]

mod common;

use common::both::{Both, Coin, Kind, NOBODY, OTHER_PHRASE, PHRASE, outpoints};
use common::net::{as_array, as_i64, as_str, field, try_field};
use serde_json::{Value, json};

const HOUR: u64 = 3600;

/// US-INT-15, US-MINE-03: a node reads the mempool file of either node, with each option, and lists
/// the fee deltas alike.
#[test]
fn a_mempool_file_is_imported_and_the_fee_deltas_are_listed() {
    let options = ["-persistmempool=0", "-maxtipage=2000000000", "-keypool=20"];
    let mut both = Both::start(&options);
    both.restore("w", Kind::Descriptors, PHRASE);
    let address = both.address("w", "");
    both.mine(3, &address);
    both.mine(100, NOBODY);
    let coins = both.coins("w", &address);
    assert_eq!(coins.len(), 3);

    let none = both.ok("", "getprioritisedtransactions", json!([]));
    assert_eq!(none.write(), "{}");
    let mut txids = Vec::new();
    for coin in &coins {
        let tx = both.signed("w", std::slice::from_ref(coin), json!([{NOBODY: 499.99}]));
        txids.push(both.send_raw(&tx));
        both.later(HOUR);
    }
    let absent = "ab".repeat(32);
    for (txid, delta) in [(&txids[0], 1234), (&txids[1], -77), (&absent, 5), (&txids[2], 9)] {
        both.ok("", "prioritisetransaction", json!([txid, delta]));
    }
    // A delta that comes back to nothing is no longer listed.
    both.ok("", "prioritisetransaction", json!([txids[2], -9]));
    let deltas = both.ok("", "getprioritisedtransactions", json!([]));
    assert_eq!(as_i64(field(field(&deltas, &txids[0]), "fee_delta")), 1234);
    assert!(field(field(&deltas, &txids[1]), "in_mempool").is_true());
    assert!(!field(field(&deltas, &absent), "in_mempool").is_true());
    assert!(try_field(&deltas, &txids[2]).is_none(), "{}", deltas.write());

    let files = both.nodes.each_ref().map(|node| {
        let saved = Both::ask(node, "", "savemempool", &json!([])).unwrap();
        let file = node.datadir.join("saved.dat");
        std::fs::copy(as_str(field(&saved, "filename")), &file).unwrap();
        file
    });
    both.ok("", "unloadwallet", json!(["w", false]));
    both.later(HOUR);
    let now = both.now();

    let pool = |both: &Both| both.ok("", "getrawmempool", json!([true]));
    for (i, options) in [
        None,
        Some(json!({"use_current_time": true, "apply_unbroadcast_set": false})),
        Some(json!({"use_current_time": false})),
        Some(json!({"apply_fee_delta_priority": true})),
        Some(json!({"apply_unbroadcast_set": true})),
        Some(json!({
            "use_current_time": false,
            "apply_fee_delta_priority": true,
            "apply_unbroadcast_set": true,
        })),
    ]
    .into_iter()
    .enumerate()
    {
        both.restart(&[]);
        assert_eq!(pool(&both).write(), "{}");
        let set = |name: &str| options.as_ref().and_then(|o| o[name].as_bool());
        let params = |file| match &options {
            None => json!([file]),
            Some(options) => json!([file, options]),
        };
        assert_eq!(both.ok("", "importmempool", params(&files[i % 2])).write(), "{}");

        let entries = pool(&both);
        for txid in &txids {
            let entry = field(&entries, txid);
            let current = as_i64(field(entry, "time")) == now as i64;
            assert_eq!(current, set("use_current_time").unwrap_or(true), "{options:?}");
            let unbroadcast = field(entry, "unbroadcast").is_true();
            assert_eq!(unbroadcast, set("apply_unbroadcast_set") == Some(true), "{options:?}");
        }
        let with_deltas = set("apply_fee_delta_priority") == Some(true);
        let deltas = both.ok("", "getprioritisedtransactions", json!([]));
        assert_eq!(deltas.write() != "{}", with_deltas, "{options:?}");
        // The other node's file, into a pool that has all of it: the deltas add up.
        both.ok("", "importmempool", params(&files[(i + 1) % 2]));
        assert_eq!(pool(&both).write() != entries.write(), with_deltas, "{options:?}");
        both.ok("", "getprioritisedtransactions", json!([]));
    }

    let junk = both.nodes[0].datadir.join("junk.dat");
    std::fs::write(&junk, "junk").unwrap();
    let unable = "Unable to import mempool file, see debug.log for details.";
    both.refused("", "importmempool", json!([junk]), unable);
    both.refused("", "importmempool", json!([both.nodes[0].datadir.join("missing.dat")]), unable);
    for params in [json!([]), json!([5]), json!([junk, 5]), json!([junk, {"use_current_time": 1}])]
    {
        both.call("", "importmempool", params).unwrap_err();
    }
    both.call("", "importmempool", json!([files[0], {"unknown": true}])).unwrap();
    both.call("", "getprioritisedtransactions", json!([1])).unwrap_err();
    both.restart(&["-maxtipage=1"]);
    let reason = "Can only import the mempool after the block download and sync is done.";
    both.refused("", "importmempool", json!([files[0]]), reason);
    both.stop();
}

/// US-MN-21: a wallet issues the same operator keys in the same order, gives them again, and refuses
/// alike.
#[test]
fn a_wallet_issues_its_operator_keys() {
    let mut both = Both::start(&["-keypool=20"]);
    both.restore("w", Kind::Descriptors, PHRASE);
    both.restore("same", Kind::Descriptors, PHRASE);
    both.restore("other", Kind::Descriptors, OTHER_PHRASE);
    let issue = |both: &Both, wallet: &str| both.ok(wallet, "getnewoperatorkey", json!([]));

    let keys = [(); 3].map(|()| issue(&both, "w"));
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(as_i64(field(key, "index")), i as i64);
        assert_eq!(as_str(field(key, "scheme")), "basic");
        assert!(both.ok("w", "getoperatorkey", json!([i])) == *key);
    }
    assert!(issue(&both, "same") == keys[0]);
    assert!(issue(&both, "other") != keys[0]);
    let not_issued = "has not been issued by this wallet";
    both.refused("w", "getoperatorkey", json!([3]), not_issued);
    both.refused("same", "getoperatorkey", json!([1]), not_issued);
    for index in [-1, 1 << 31, i64::MAX] {
        both.refused("w", "getoperatorkey", json!([index]), "Operator key index out of range");
    }
    for params in [json!([]), json!(["0"]), json!([0.5]), json!([0, 0]), json!([null])] {
        both.call("w", "getoperatorkey", params).unwrap_err();
    }
    both.call("w", "getnewoperatorkey", json!([0])).unwrap_err();

    both.restart(&[]);
    assert!(both.ok("w", "getoperatorkey", json!([2])) == keys[2]);
    assert_eq!(as_i64(field(&issue(&both, "w"), "index")), 3);

    both.ok("w", "encryptwallet", json!(["pass"]));
    let locked = "Please enter the wallet passphrase with walletpassphrase first.";
    both.refused("w", "getnewoperatorkey", json!([]), locked);
    both.refused("w", "getoperatorkey", json!([0]), locked);
    both.ok("w", "walletpassphrase", json!(["pass", 1000]));
    assert!(both.ok("w", "getoperatorkey", json!([0])) == keys[0]);
    assert_eq!(as_i64(field(&issue(&both, "w"), "index")), 4);

    both.restore("legacy", Kind::Legacy, PHRASE);
    both.refused(
        "legacy",
        "getnewoperatorkey",
        json!([]),
        "Operator keys need a descriptor wallet",
    );
    both.create("empty", Kind::Descriptors);
    both.call("empty", "getnewoperatorkey", json!([])).unwrap_err();
    for wallet in ["legacy", "empty"] {
        both.call(wallet, "getoperatorkey", json!([0])).unwrap_err();
    }
    both.stop();
}

/// US-WAL-09: a PSBT is filled in and signed with the keys of descriptors alone, no wallet.
#[test]
fn a_psbt_is_signed_with_descriptors() {
    let both = Both::start(&["-keypool=20"]);
    both.restore("keys", Kind::Legacy, PHRASE);
    both.restore("ranged", Kind::Descriptors, OTHER_PHRASE);
    let [a, b] = [(); 2].map(|()| both.address("keys", ""));
    let secret = |address: &str| both.text("keys", "dumpprivkey", json!([address]));
    let public = |address: &str| {
        let info = both.ok("keys", "getaddressinfo", json!([address]));
        as_str(field(&info, "pubkey")).to_owned()
    };
    let [(sa, pa), (sb, pb)] = [&a, &b].map(|address| (secret(address), public(address)));
    let checked = |descriptor: String| {
        let info = both.ok("", "getdescriptorinfo", json!([descriptor]));
        format!("{descriptor}#{}", as_str(field(&info, "checksum")))
    };
    let multi = |a: &str, b: &str| format!("sh(multi(2,{a},{b}))");
    let shared = both.ok("", "deriveaddresses", json!([checked(multi(&pa, &pb))]));
    let shared = as_str(&as_array(&shared)[0]).to_owned();
    let derived = both.address("ranged", "");
    let list = both.ok("ranged", "listdescriptors", json!([true]));
    let info = both.ok("ranged", "getaddressinfo", json!([derived]));
    let watched = as_str(field(&info, "parent_desc"));
    let receives = |entry: &&common::net::Json| {
        let public = both.ok("", "getdescriptorinfo", json!([as_str(field(entry, "desc"))]));
        as_str(field(&public, "descriptor")) == watched
    };
    let ranged = as_array(field(&list, "descriptors")).iter().find(receives);
    let ranged = as_str(field(ranged.expect("the address's descriptor"), "desc")).to_owned();

    both.mine(1, &a);
    both.mine(100, NOBODY);
    let funding = both.coins("keys", &a);
    let outputs = json!([{&a: 1}, {&shared: 2}, {&derived: 3}, {NOBODY: 493.99}]);
    let tx = both.signed("keys", &funding, outputs);
    let txid = both.send_raw(&tx);
    let coin = |vout| Coin {
        txid: txid.clone(),
        vout,
    };
    let psbt = |coins: &[Coin], amount: f64| {
        both.text("", "createpsbt", json!([outpoints(coins), [{NOBODY: amount}]]))
    };
    let single = psbt(&[coin(0)], 0.99);
    let shared = psbt(&[coin(1)], 1.99);
    let hd = psbt(&[coin(2)], 2.99);
    let all = psbt(&[coin(0), coin(1), coin(2)], 5.99);
    let process = |params: Value, complete: bool| {
        let shown = params.to_string();
        let reply = both.ok("", "descriptorprocesspsbt", params);
        assert_eq!(field(&reply, "complete").is_true(), complete, "{shown}");
        if complete {
            both.accepted(as_str(field(&reply, "hex")));
        }
        as_str(field(&reply, "psbt")).to_owned()
    };
    let pkh = |key: &str| format!("pkh({key})");

    // The coins are in the mempool first, then in a block.
    for _ in 0..2 {
        process(json!([single, [pkh(&sa)]]), true);
        process(json!([single, [checked(pkh(&sa))]]), true);
        process(json!([single, [{"desc": pkh(&sa)}]]), true);
        for (keys, desc) in [(pkh(&pa), "its public key"), (pkh(&sb), "another key")] {
            let updated = process(json!([single, [keys]]), false);
            assert_ne!(updated, single, "{desc}");
        }
        process(json!([single, []]), false);
        for kind in ["ALL", "NONE", "SINGLE"] {
            for kind in [kind.to_owned(), format!("{kind}|ANYONECANPAY")] {
                process(json!([single, [pkh(&sa)], kind]), true);
            }
        }
        let open = process(json!([single, [pkh(&sa)], "ALL", true, false]), true);
        let done = both.ok("", "finalizepsbt", json!([open]));
        assert!(field(&done, "complete").is_true());

        let half = process(json!([shared, [multi(&sa, &pb)]]), false);
        process(json!([half, [multi(&pa, &sb)]]), true);
        process(json!([shared, [multi(&sa, &sb)]]), true);

        let shown = [None, Some(true), Some(false)].map(|derivs| {
            let params = json!([hd, [ranged], "ALL", derivs, false]);
            let open = process(params, true);
            let open = both.ok("", "decodepsbt", json!([open]));
            try_field(&as_array(field(&open, "inputs"))[0], "bip32_derivs").is_some()
        });
        assert_eq!(shown, [true, true, false]);
        for range in [json!(3), json!([0, 3])] {
            process(json!([hd, [{"desc": ranged, "range": range}]]), true);
        }
        process(json!([hd, [{"desc": ranged, "range": [5, 8]}]]), false);

        let every = json!([pkh(&sa), multi(&sa, &sb), {"desc": ranged, "range": 2}]);
        process(json!([all, every]), true);
        process(json!([all, [pkh(&sa), ranged]]), false);
        both.mine(1, NOBODY);
    }

    for (psbt, descriptors) in [
        ("junk", json!([pkh(&sa)])),
        (&single, json!(["pkh(junk)"])),
        (&single, json!([{}])),
        (&single, json!([5])),
        (&single, json!([{"desc": pkh(&sa), "range": 5}])),
        (&hd, json!([{"desc": ranged, "range": [3, 1]}])),
        (&hd, json!([{"desc": ranged, "range": -1}])),
        (&single, json!(pkh(&sa))),
    ] {
        both.call("", "descriptorprocesspsbt", json!([psbt, descriptors])).unwrap_err();
    }
    let kinds = [json!("JUNK"), json!(1)];
    for kind in kinds {
        both.call("", "descriptorprocesspsbt", json!([single, [pkh(&sa)], kind])).unwrap_err();
    }
    both.call("", "descriptorprocesspsbt", json!([single])).unwrap_err();
    both.stop();
}

/// US-DEV-03, US-INT-15: the switch of the InstantSend worker, and a search of blocks that looks at
/// each block its filter names.
#[test]
fn the_worker_switch_and_a_search_without_false_positives() {
    let both = Both::start(&["-blockfilterindex=1", "-keypool=20"]);
    for state in [false, false, true] {
        let set = both.ok("", "setinstantsendworkeractive", json!([state]));
        assert_eq!(set.is_true(), state);
    }
    for params in [json!([]), json!([1]), json!(["false"]), json!([null]), json!([true, true])] {
        both.call("", "setinstantsendworkeractive", params).unwrap_err();
    }

    both.restore("w", Kind::Descriptors, PHRASE);
    let address = both.address("w", "");
    let paid = both.mine(1, &address);
    both.mine(120, NOBODY);
    let search = |options: Value| {
        let found = both.ok(
            "",
            "scanblocks",
            json!(["start", [format!("addr({address})")], 0, null, "basic", options]),
        );
        let blocks = as_array(field(&found, "relevant_blocks"));
        blocks.iter().map(|hash| as_str(hash).to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(search(json!({"filter_false_positives": true})), paid);
    for options in [json!({"filter_false_positives": false}), json!({}), json!(null)] {
        assert!(search(options).contains(&paid[0]));
    }
    let options = json!({"filter_false_positives": 1});
    let params = json!(["start", ["raw(51)"], 0, 1, "basic", options]);
    both.call("", "scanblocks", params).unwrap_err();
    both.stop();
}
