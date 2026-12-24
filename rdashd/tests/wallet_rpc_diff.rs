//! DIFF-RPC against dashd v24 for what `story_wallet_diff` and `story_wallet_keys_diff` do not ask
//! about the wallet commands: what each one refuses, loading and unloading, and seeds.
//!
//! Cannot be skipped (`common::require_dashd`).
#![cfg(unix)]

mod common;

use base58ck::Base58CkString;
use common::both::{Both, Kind, NOBODY, PHRASE};
use serde_json::{Value, json};

/// The public keys of `wif(1)` and `wif(2)`.
const KEYS: [&str; 2] = [
    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
];
const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const NO_SUCH: &str = "yNotAnAddress";

/// The key `n` in the wallet import format.
fn wif(n: u8) -> String {
    let mut key = [0; 34];
    (key[0], key[32], key[33]) = (0xef, n, 1);
    Base58CkString::encode(&key).expect("a short key").to_string()
}

impl Both {
    fn all(&self, wallet: &str, calls: &[(&str, Value)]) {
        for (method, params) in calls {
            self.ok(wallet, method, params.clone());
        }
    }

    /// Both nodes refuse every call, for whatever reason, with the same words but for the node's own
    /// directory.
    fn refuse_all(&self, wallet: &str, calls: &[(&str, Value)]) {
        let mut different = Vec::new();
        for (method, params) in calls {
            let [theirs, ours] = self.nodes.each_ref().map(|node| {
                let reply = Both::ask(node, wallet, method, params);
                reply.map(|result| result.write()).map_err(|error| {
                    let datadir = node.datadir.to_str().expect("UTF-8");
                    (error.code, error.message.replace(datadir, "<datadir>"))
                })
            });
            println!("[{wallet}] {method} {params}: {theirs:?}");
            if ours != theirs || ours.is_ok() {
                different.push(format!(
                    "[{wallet}] {method} {params}\nrdashd: {ours:?}\ndashd:  {theirs:?}"
                ));
            }
        }
        assert!(different.is_empty(), "{}", different.join("\n"));
    }
}

/// Each wallet command's refusals, on a wallet that has keys and coins.
fn refusals(kind: Kind) {
    let both = Both::start(&["-keypool=5"]);
    both.restore("w", kind, PHRASE);
    let own = both.address("w", "own");
    both.mine(1, &own);
    both.mine(100, NOBODY);
    let coin = &both.coins("w", &own)[0];
    let input = json!({"txid": coin.txid, "vout": coin.vout});
    let raw = both.text("", "createrawtransaction", json!([[input], [{NOBODY: 1}]]));

    // No wallet, two too many arguments, and a wallet that is not there.
    both.refuse_all("none", &[("getwalletinfo", json!([])), ("getbalance", json!([]))]);
    for method in [
        "abortrescan",
        "getbalances",
        "getunconfirmedbalance",
        "getwalletinfo",
        "listaddressgroupings",
        "listlockunspent",
        "listwalletdir",
        "listwallets",
        "newkeypool",
        "walletlock",
    ] {
        both.refuse_all("w", &[(method, json!([1]))]);
    }
    both.refuse_all(
        "w",
        &[
            ("abandontransaction", json!([ZERO])),
            ("abandontransaction", json!([coin.txid])),
            ("backupwallet", json!(["/nowhere/at/all"])),
            ("backupwallet", json!([])),
            ("createwallet", json!([])),
            ("createwallet", json!(["w"])),
            ("createwallet", json!(["p", true, false, "pass"])),
            ("createwallet", json!(["p", false, false, null, false, 1])),
            ("dumpprivkey", json!([NO_SUCH])),
            ("dumpprivkey", json!([NOBODY])),
            ("dumpwallet", json!([])),
            ("fundrawtransaction", json!(["zz"])),
            ("fundrawtransaction", json!([raw, {"changePosition": 5}])),
            ("getaddressesbylabel", json!(["none"])),
            ("getaddressinfo", json!([NO_SUCH])),
            ("getbalance", json!(["own"])),
            ("getbalance", json!(["*", "x"])),
            ("getnewaddress", json!(["*"])),
            ("getnewaddress", json!([1])),
            ("getrawchangeaddress", json!([1])),
            ("getreceivedbyaddress", json!([NO_SUCH])),
            ("getreceivedbyaddress", json!([NOBODY])),
            ("getreceivedbylabel", json!(["none"])),
            ("gettransaction", json!([ZERO])),
            ("gettransaction", json!(["zz"])),
            ("importdescriptors", json!([{}])),
            ("keypoolrefill", json!([-1])),
            ("listaddressbalances", json!([-1])),
            ("listdescriptors", json!(["x"])),
            ("listlabels", json!(["other"])),
            ("listreceivedbyaddress", json!([1, false, false, false, NO_SUCH])),
            ("listreceivedbylabel", json!(["x"])),
            ("listsinceblock", json!([ZERO])),
            ("listsinceblock", json!(["00"])),
            ("listsinceblock", json!([both.miner.best_hash(), 0])),
            ("listtransactions", json!(["*", -1])),
            ("listtransactions", json!(["*", 1, -1])),
            ("listtransactions", json!([""])),
            ("listunspent", json!([1, 9, [NO_SUCH]])),
            ("listunspent", json!([1, 9, [own, own]])),
            ("loadwallet", json!(["none"])),
            ("loadwallet", json!(["w"])),
            ("lockunspent", json!([false, [{"txid": ZERO, "vout": 0}]])),
            ("lockunspent", json!([false, [{"txid": coin.txid, "vout": 9}]])),
            ("lockunspent", json!([false, [{"txid": coin.txid, "vout": -1}]])),
            ("lockunspent", json!([true, [input]])),
            ("removeprunedfunds", json!([ZERO])),
            ("importelectrumwallet", json!(["/nowhere/at/all.csv"])),
            ("importprunedfunds", json!(["zz", "zz"])),
            ("rescanblockchain", json!([5, 3])),
            ("rescanblockchain", json!([500])),
            ("rescanblockchain", json!([1, 500])),
            ("restorewallet", json!(["again", "/nowhere/at/all"])),
            ("send", json!([[{NOBODY: 1e6}]])),
            ("send", json!([[{NO_SUCH: 1}]])),
            ("send", json!([[{NOBODY: 1}], 1, "economical", 1])),
            ("sendall", json!([[]])),
            ("sendall", json!([[{NOBODY: 1}]])),
            (
                "sendall",
                json!([[NOBODY], null, "unset", 1, {"inputs": [{"txid": ZERO, "vout": 1}]}]),
            ),
            ("sendmany", json!(["", {NOBODY: 1e6}])),
            ("sendmany", json!(["from", {NOBODY: 1}])),
            ("sendmany", json!(["", {NO_SUCH: 1}])),
            ("sendmany", json!(["", {}])),
            ("sendtoaddress", json!([NO_SUCH, 1])),
            ("sendtoaddress", json!([NOBODY, 0])),
            ("sendtoaddress", json!([NOBODY, -1])),
            ("sendtoaddress", json!([NOBODY, 1e6])),
            ("sendtoaddress", json!([NOBODY, 1, "", "", false, false, false, 1, "none"])),
            ("setlabel", json!([NO_SUCH, "x"])),
            ("setlabel", json!([own, "*"])),
            ("settxfee", json!([0.000001])),
            ("settxfee", json!([10])),
            ("settxfee", json!(["x"])),
            ("signmessage", json!([NO_SUCH, "x"])),
            ("signmessage", json!([NOBODY, "x"])),
            ("signrawtransactionwithwallet", json!(["zz"])),
            ("signrawtransactionwithwallet", json!([raw, [], "NONE|"])),
            ("unloadwallet", json!(["none"])),
            ("unloadwallet", json!([1])),
            ("upgradetohd", json!([PHRASE])),
            ("upgradewallet", json!(["x"])),
            ("walletcreatefundedpsbt", json!([[], [{NOBODY: 1e6}]])),
            ("walletcreatefundedpsbt", json!([[], [{NO_SUCH: 1}]])),
            ("walletcreatefundedpsbt", json!([[input], [{NOBODY: 1}], 0, {"changePosition": 5}])),
            ("walletdisplayaddress", json!([own])),
            ("walletprocesspsbt", json!(["bad"])),
            ("wipewallettxes", json!(["x"])),
        ],
    );
    // What only the other kind of wallet has.
    let other: &[(&str, Value)] = match kind {
        Kind::Descriptors => &[
            ("addmultisigaddress", json!([1, [KEYS[0]]])),
            ("dumphdinfo", json!([])),
            ("dumpprivkey", json!([own])),
            ("dumpwallet", json!(["dump"])),
            ("importaddress", json!([NOBODY])),
            ("importmulti", json!([[]])),
            ("importprivkey", json!([wif(1)])),
            ("importpubkey", json!([KEYS[0]])),
            ("importwallet", json!(["dump"])),
            ("newkeypool", json!([])),
            ("sethdseed", json!([])),
        ],
        Kind::Legacy => &[
            ("addmultisigaddress", json!([3, [KEYS[0], KEYS[1]]])),
            ("addmultisigaddress", json!([1, [NO_SUCH]])),
            ("dumphdinfo", json!([1])),
            ("importaddress", json!([NO_SUCH])),
            ("importmulti", json!([[{"scriptPubKey": {"address": own}}]])),
            ("importprivkey", json!(["bad"])),
            ("importpubkey", json!(["00"])),
            ("importpubkey", json!(["zz"])),
            ("importwallet", json!(["/nowhere/at/all"])),
            ("listdescriptors", json!([])),
        ],
    };
    both.refuse_all("w", other);
    both.stop();
}

#[test]
fn refusals_are_dashds() {
    refusals(Kind::Descriptors);
}

#[test]
fn refusals_of_a_legacy_wallet_are_dashds() {
    refusals(Kind::Legacy);
}

/// Wallets are listed, loaded, unloaded and asked for by name alike.
#[test]
fn loading_is_dashds() {
    let both = Both::start(&[]);
    let lists = [("listwallets", json!([])), ("listwalletdir", json!([]))];
    both.all("", &lists);
    both.refuse_all("", &[("getwalletinfo", json!([]))]);
    for (wallet, kind) in [("a", Kind::Legacy), ("dir/b", Kind::Descriptors)] {
        both.create(wallet, kind);
        both.all("", &lists);
    }
    both.ok("", "createwallet", json!(["watch", true, false, "", true, true, false]));
    both.ok("watch", "getwalletinfo", json!([]));
    both.refuse_all("", &[("getwalletinfo", json!([])), ("unloadwallet", json!([]))]);
    both.refused("", "unloadwallet", json!(["none"]), "does not exist or is not loaded");
    both.ok("", "unloadwallet", json!(["dir/b", false]));
    both.ok("watch", "unloadwallet", json!([]));
    both.ok("", "getwalletinfo", json!([]));
    both.all("", &lists);
    both.refuse_all("dir/b", &[("getwalletinfo", json!([]))]);
    both.ok("", "loadwallet", json!(["dir/b", true]));
    both.ok("", "loadwallet", json!(["watch", null]));
    both.all("", &lists);
    both.stop();
}

/// A legacy wallet without a phrase takes a seed of the caller's choice, and one with a phrase does not.
#[test]
fn seeds_are_dashds() {
    let both = Both::start(&["-keypool=5"]);
    both.restore("w", Kind::Legacy, PHRASE);
    both.refuse_all("w", &[("sethdseed", json!([])), ("sethdseed", json!([true, wif(5)]))]);
    both.create("plain", Kind::Legacy);
    both.refused("plain", "sethdseed", json!([true, "bad"]), "Invalid");
    both.ok("plain", "sethdseed", json!([true, wif(5)]));
    both.all(
        "plain",
        &[
            ("getwalletinfo", json!([])),
            ("getnewaddress", json!([])),
            ("dumphdinfo", json!([])),
            ("newkeypool", json!([])),
            ("getnewaddress", json!([])),
        ],
    );
    both.refuse_all("plain", &[("sethdseed", json!([true, wif(5)]))]);
    both.stop();
}
