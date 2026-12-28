//! The commands and options that v24.1 adds, each in calls that succeed on dashd and give the same
//! reply on rdashd. `getnewoperatorkey` with a key that a masternode has is in
//! `story_masternode_diff`.
//!
//! Cannot be skipped (`common::require_dashd`).
#![cfg(unix)]

mod common;

use common::both::{Both, Coin, Kind, NOBODY, OTHER_PHRASE, PHRASE, outpoints};
use common::net::{Json, as_array, as_i64, as_str, field, try_field, wait_for};
use serde_json::{Value, json};

const HOUR: u64 = 3600;

/// US-INT-15, US-MINE-03: a node reads the mempool file of either node, with each option, and lists
/// the pool and the fee deltas alike.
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
    let (mut txids, mut times) = (Vec::new(), Vec::new());
    let mut send = |coin: &Coin, to: &str, amount: f64| {
        let tx = both.signed("w", std::slice::from_ref(coin), json!([{to: amount}]));
        txids.push(both.send_raw(&tx));
        times.push(both.now() as i64);
        both.later(HOUR);
        txids.last().unwrap().clone()
    };
    send(&coins[0], NOBODY, 499.99);
    let parent = send(&coins[1], &address, 499.98);
    send(&coins[2], NOBODY, 499.97);
    let child = Coin {
        txid: parent,
        vout: 0,
    };
    send(&child, NOBODY, 499.9);
    // Those without a parent first, the best fee first.
    let sorted = [2, 1, 0, 3].map(|i: usize| txids[i].as_str());
    let listed = both.ok("", "getrawmempool", json!([]));
    assert!(as_array(&listed).iter().map(as_str).eq(sorted));

    let absent = "ab".repeat(32);
    let given = [(&txids[0], 1234), (&txids[1], -77), (&absent, 5)];
    for (txid, delta) in given.iter().chain(&[(&txids[2], 9)]) {
        both.ok("", "prioritisetransaction", json!([txid, delta]));
    }
    // A delta that comes back to nothing is no longer listed.
    both.ok("", "prioritisetransaction", json!([txids[2], -9]));
    let has_deltas = |both: &Both, times: i64| {
        let listed = both.ok("", "getprioritisedtransactions", json!([]));
        let Json::Obj(entries) = &listed else {
            panic!("{}", listed.write())
        };
        assert_eq!(
            entries.len(),
            if times == 0 {
                0
            } else {
                given.len()
            }
        );
        for (txid, delta) in given.iter().filter(|_| times > 0) {
            let entry = field(&listed, txid);
            assert_eq!(as_i64(field(entry, "fee_delta")), delta * times);
            assert_eq!(field(entry, "in_mempool").is_true(), *txid != &absent);
        }
    };
    has_deltas(&both, 1);

    let files = both.nodes.each_ref().map(|node| {
        let saved = Both::ask(node, "", "savemempool", &json!([])).unwrap();
        let file = node.datadir.join("saved.dat");
        std::fs::copy(as_str(field(&saved, "filename")), &file).unwrap();
        file
    });
    both.ok("", "unloadwallet", json!(["w", false]));
    let start = |both: &mut Both, options: &[&str]| {
        both.restart(options);
        for node in &both.nodes {
            wait_for("the mempool", 60, || {
                field(&node.call("getmempoolinfo", "[]"), "loaded").is_true()
            });
        }
        assert_eq!(both.ok("", "getrawmempool", json!([true])).write(), "{}");
    };

    let [time, deltas, unbroadcast] =
        ["use_current_time", "apply_fee_delta_priority", "apply_unbroadcast_set"];
    for (i, options) in [
        json!({}),
        json!({time: true, deltas: false, unbroadcast: false}),
        json!({time: false}),
        json!({deltas: true}),
        json!({unbroadcast: true}),
        json!({time: false, deltas: true, unbroadcast: true}),
    ]
    .into_iter()
    .enumerate()
    {
        start(&mut both, &[]);
        let set = |name: &str, default| options[name].as_bool().unwrap_or(default);
        assert_eq!(both.ok("", "importmempool", json!([files[i % 2], options])).write(), "{}");

        let entries = both.ok("", "getrawmempool", json!([true]));
        for (txid, sent) in txids.iter().zip(&times) {
            let entry = field(&entries, txid);
            let expected = if set(time, true) {
                both.now() as i64
            } else {
                *sent
            };
            assert_eq!(as_i64(field(entry, "time")), expected, "{options}");
            assert_eq!(field(entry, "unbroadcast").is_true(), set(unbroadcast, false), "{options}");
        }
        has_deltas(&both, i64::from(set(deltas, false)));
        // The other node's file, by the names of the arguments, into a pool that has all of it:
        // the deltas add up.
        let mut named = options.clone();
        named["filepath"] = json!(files[(i + 1) % 2]);
        both.ok("", "importmempool", named);
        assert_eq!(as_array(&both.ok("", "getrawmempool", json!([]))).len(), txids.len());
        has_deltas(&both, 2 * i64::from(set(deltas, false)));
    }

    let unable = "Unable to import mempool file, see debug.log for details.";
    let bad = both.nodes[0].datadir.join("bad.dat");
    let unknown_version = 99_u64.to_le_bytes();
    for content in [&b"junk"[..], &unknown_version] {
        std::fs::write(&bad, content).unwrap();
        both.refused("", "importmempool", json!([bad]), unable);
    }
    both.refused("", "importmempool", json!([both.nodes[0].datadir.join("missing.dat")]), unable);
    for params in [json!([]), json!([5]), json!([files[0], 5])] {
        both.call("", "importmempool", params).unwrap_err();
    }
    for name in [time, deltas, unbroadcast] {
        both.call("", "importmempool", json!([files[0], {name: 1}])).unwrap_err();
    }
    both.ok("", "importmempool", json!([files[0], {"unknown": true}]));
    both.call("", "getprioritisedtransactions", json!([1])).unwrap_err();

    // An entry older than -mempoolexpiry is left out, unless it counts as new.
    both.later(15 * 24 * HOUR);
    start(&mut both, &[]);
    for (current, count) in [(false, 0), (true, txids.len())] {
        both.ok("", "importmempool", json!([files[0], {time: current}]));
        assert_eq!(as_array(&both.ok("", "getrawmempool", json!([]))).len(), count);
    }
    start(&mut both, &["-maxtipage=1"]);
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
        both.refused(wallet, "getoperatorkey", json!([0]), not_issued);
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
    // The third address: a range has to reach index 2.
    let [_, _, derived] = [(); 3].map(|()| both.address("ranged", ""));
    let list = both.ok("ranged", "listdescriptors", json!([true]));
    let receives = |entry: &&Json| {
        let third = both.ok("", "deriveaddresses", json!([as_str(field(entry, "desc")), [2, 2]]));
        as_str(&as_array(&third)[0]) == derived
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
        both.text("", "createpsbt", json!([outpoints(coins), [{&a: amount}]]))
    };
    for wallet in ["keys", "ranged"] {
        both.ok("", "unloadwallet", json!([wallet, false]));
    }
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

    for mined in [false, true] {
        if mined {
            both.mine(1, NOBODY);
        }
        process(json!([single, [pkh(&sa)]]), true);
        process(json!([single, [checked(pkh(&sa))]]), true);
        process(json!([single, [{"desc": pkh(&sa)}]]), true);
        for (keys, desc) in [(pkh(&pa), "its public key"), (pkh(&sb), "another key")] {
            let updated = process(json!([single, [keys]]), false);
            assert_ne!(updated, single, "{desc}");
        }
        process(json!([single, []]), false);
        let signed = process(json!([single, [{"desc": pkh(&sa), "range": 5}]]), true);
        assert_eq!(process(json!([signed, []]), true), signed);
        for kind in ["ALL", "NONE", "SINGLE"] {
            for kind in [kind.to_owned(), format!("{kind}|ANYONECANPAY")] {
                process(json!([single, [pkh(&sa)], kind]), true);
            }
        }
        // Signed but not finalized counts as not complete.
        let open = process(json!([single, [pkh(&sa)], "ALL", true, false]), false);
        let done = both.ok("", "finalizepsbt", json!([open]));
        assert!(field(&done, "complete").is_true());

        let half = process(json!([shared, [multi(&sa, &pb)]]), false);
        process(json!([half, [multi(&pa, &sb)]]), true);
        process(json!([shared, [multi(&sa, &sb)]]), true);

        let shown = [None, Some(true), Some(false)].map(|derivs| {
            let params = json!([hd, [ranged], "ALL", derivs, false]);
            let open = process(params, false);
            let open = both.ok("", "decodepsbt", json!([open]));
            try_field(&as_array(field(&open, "inputs"))[0], "bip32_derivs").is_some()
        });
        assert_eq!(shown, [true, true, false]);
        for (range, reached) in [
            (json!(2), true),
            (json!([2, 2]), true),
            (json!(1), false),
            (json!([0, 1]), false),
            (json!([3, 8]), false),
        ] {
            process(json!([hd, [{"desc": ranged, "range": range}]]), reached);
        }

        let every = json!([pkh(&sa), multi(&sa, &sb), {"desc": ranged, "range": 2}]);
        process(json!([all, every]), true);
        process(json!([all, [pkh(&sa), ranged]]), false);
    }

    let unknown = Coin {
        txid: "ab".repeat(32),
        vout: 0,
    };
    let updated = process(json!([psbt(&[unknown], 1.0), [pkh(&sa)]]), false);
    let updated = both.ok("", "decodepsbt", json!([updated]));
    assert_eq!(field(&updated, "inputs").write(), "[{}]");
    for (psbt, descriptors) in [
        ("junk", json!([pkh(&sa)])),
        (&single, json!(["pkh(junk)"])),
        (&single, json!([{}])),
        (&single, json!([5])),
        (&hd, json!([{"desc": ranged, "range": [3, 1]}])),
        (&hd, json!([{"desc": ranged, "range": -1}])),
        (&hd, json!([{"desc": ranged, "range": [0, 1_000_000]}])),
        (&single, json!(pkh(&sa))),
    ] {
        both.call("", "descriptorprocesspsbt", json!([psbt, descriptors])).unwrap_err();
    }
    for more in [
        vec![json!("JUNK")],
        vec![json!(1)],
        vec![json!("ALL"), json!(1)],
        vec![json!("ALL"), json!(true), json!(1)],
    ] {
        let params = [vec![json!(single), json!([pkh(&sa)])], more].concat();
        both.call("", "descriptorprocesspsbt", json!(params)).unwrap_err();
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

    let search = |script: &str, last: Value, options: Value| {
        let params = json!(["start", [script], 0, last, "basic", options]);
        let found = both.ok("", "scanblocks", params);
        let blocks = as_array(field(&found, "relevant_blocks"));
        blocks.iter().map(|hash| as_str(hash).to_owned()).collect::<Vec<_>>()
    };
    let exact = json!({"filter_false_positives": true});
    let as_the_filter = [json!({"filter_false_positives": false}), json!({}), json!(null)];
    // A script that the genesis block's filter takes for its own.
    // Core: test/functional/rpc_scanblocks.py
    let other = "raw(1400000000000000000000000000000000000ad23b)";
    let genesis = both.text("", "getblockhash", json!([0]));
    for options in as_the_filter.clone() {
        assert_eq!(search(other, json!(0), options), [genesis.as_str()]);
    }
    assert!(search(other, json!(0), exact.clone()).is_empty());

    // A block that pays an address and one that spends the coin.
    both.restore("w", Kind::Descriptors, PHRASE);
    let address = both.address("w", "");
    let mut blocks = both.mine(1, &address);
    both.mine(100, NOBODY);
    let tx = both.signed("w", &both.coins("w", &address), json!([{NOBODY: 499.99}]));
    both.send_raw(&tx);
    blocks.extend(both.mine(1, NOBODY));
    let script = format!("addr({address})");
    assert_eq!(search(&script, json!(null), exact), blocks);
    for options in as_the_filter {
        let found = search(&script, json!(null), options);
        assert!(blocks.iter().all(|block| found.contains(block)));
    }
    let options = json!({"filter_false_positives": 1});
    let params = json!(["start", ["raw(51)"], 0, 1, "basic", options]);
    both.call("", "scanblocks", params).unwrap_err();
    both.stop();
}
