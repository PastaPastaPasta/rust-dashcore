//! DIFF-RPC against dashd v24 for what `story_wallet_diff` and `story_wallet_keys_diff` do not ask
//! about the wallet commands: what each one refuses, loading and unloading, and seeds.
//!
//! Cannot be skipped (`common::require_dashd`).
#![cfg(unix)]

mod common;

use base58ck::Base58CkString;
use common::both::{Both, Coin, Kind, NOBODY, PHRASE};
use common::net::{as_array, as_str, field};
use dash_testkit::keys::derive_basic_bls_key;
use serde_json::{Value, json};

/// The public keys of `wif(1)` and `wif(2)`.
const KEYS: [&str; 2] = [
    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
];
const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const NO_SUCH: &str = "yNotAnAddress";
/// The key of Core's `rpc_deriveaddresses.py`, in no wallet here.
const ROOT: &str = "tprv8ZgxMBicQKsPd7Uf69XL1XwhmjHopUGep8GuEiJDZmbQz6o58LninorQAfcKZWARbtRtfnLcJ5MQ2AtHcQJCCRUcMRvmDUjyEmNUWwx8UbK";

/// The key `n` in the wallet import format.
fn wif(n: u8) -> String {
    let mut key = [0; 34];
    (key[0], key[32], key[33]) = (0xef, n, 1);
    Base58CkString::encode(&key).expect("a short key").to_string()
}

type Answer = Result<String, (i64, String)>;

impl Both {
    fn all(&self, wallet: &str, calls: &[(&str, Value)]) {
        for (method, params) in calls {
            self.ok(wallet, method, params.clone());
        }
    }

    /// dashd's answer and rdashd's: a result or an error.
    fn answers(&self, wallet: &str, method: &str, params: Value) -> [Answer; 2] {
        self.nodes.each_ref().map(|node| {
            let reply = Both::ask(node, wallet, method, &params);
            reply.map(|result| result.write()).map_err(|error| (error.code, error.message))
        })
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

/// Every call that shows a wallet's coins and payments by address or label.
fn compare_by_address(both: &Both, wallet: &str, address: &str) {
    both.all(
        wallet,
        &[
            ("listunspent", json!([0])),
            ("listunspent", json!([0, 9_999_999, [address]])),
            ("listtransactions", json!(["*", 100, 0, true])),
            ("listsinceblock", json!([])),
            ("listreceivedbyaddress", json!([0, false, true, true])),
            ("listreceivedbylabel", json!([0, false, true, true])),
            ("listaddressbalances", json!([])),
            ("listaddressgroupings", json!([])),
            ("listlabels", json!([])),
            ("getaddressinfo", json!([address])),
            ("getbalances", json!([])),
        ],
    );
    let [theirs, ours] = both.answers(wallet, "getreceivedbyaddress", json!([address]));
    assert_eq!(ours, theirs, "[{wallet}] {address}");
}

/// An output that pays to a public key has no address for a wallet: no label, no received amount,
/// no group. Spending one still marks its key's address as used.
fn pay_to_pubkey(kind: Kind) {
    let both = Both::start(&["-keypool=5"]);
    let descriptors = kind == Kind::Descriptors;
    let options = json!(["w", false, true, "", true, descriptors, true]);
    both.ok("", "createwallet", options);
    both.ok("w", "upgradetohd", json!([PHRASE]));
    let own = both.address("w", "own");
    let info = both.ok("w", "getaddressinfo", json!([own]));
    let key = as_str(field(&info, "pubkey")).to_owned();

    // A descriptor wallet's `pkh()` does not own the P2PK script; a `combo()` does.
    let wif = wif(1);
    let combo = checked(&both, &format!("combo({wif})"));
    let paid = match kind {
        Kind::Descriptors => {
            let requests = json!([[{"desc": combo, "timestamp": "now", "label": "both"}]]);
            both.ok("w", "importdescriptors", requests);
            KEYS[0].to_owned()
        }
        Kind::Legacy => key,
    };
    let of_key = both.ok("", "deriveaddresses", json!([checked(&both, &format!("pkh({paid})"))]));
    let address = as_str(&as_array(&of_key)[0]).to_owned();
    both.ok("", "deriveaddresses", json!([checked(&both, &format!("combo({paid})"))]));
    both.pass_on(&both.miner.generate_to_descriptor(2, &format!("pk({paid})")));
    both.mine(100, NOBODY);
    compare_by_address(&both, "w", &address);

    // One of the two coins is spent, with change: the other's key is a used one.
    let coins = both.ok("w", "listunspent", json!([]));
    let coins: Vec<_> = as_array(&coins).iter().map(Coin::read).collect();
    assert_eq!(coins.len(), 2);
    let change = both.address("w", "change");
    let tx = both.signed("w", &coins[..1], json!([{NOBODY: 1}, {change: 498.9}]));
    both.send_raw(&tx);
    both.mine_only(&[&tx]);
    compare_by_address(&both, "w", &address);

    // Watched keys: the label goes to an address only.
    both.ok("", "createwallet", json!(["watch", true, true, "", false, descriptors, true]));
    let script = format!("21{paid}ac");
    match kind {
        Kind::Descriptors => {
            let requests = [format!("pk({paid})"), format!("raw({script})")];
            for (request, label) in requests.iter().zip(["pk", "raw"]) {
                let desc = checked(&both, request);
                let request = json!([[{"desc": desc, "timestamp": 0, "label": label}]]);
                both.ok("watch", "importdescriptors", request);
                compare_by_address(&both, "watch", &address);
            }
            // A pool of `pk()` has no address to give.
            let info = both.ok("", "getdescriptorinfo", json!([format!("pk({ROOT}/0/*)")]));
            let desc = as_str(field(&info, "descriptor"));
            let request = json!([[{"desc": desc, "timestamp": "now", "active": true, "range": 5}]]);
            both.ok("watch", "importdescriptors", request);
            let reason = "Cannot extract destination";
            both.refused("watch", "getnewaddress", json!([]), reason);
        }
        Kind::Legacy => {
            both.ok("watch", "importaddress", json!([script, "script", true]));
            compare_by_address(&both, "watch", &address);
            for internal in [false, true] {
                let request = json!([[{
                    "scriptPubKey": script,
                    "timestamp": 0,
                    "internal": internal,
                    "watchonly": true,
                }]]);
                both.ok("watch", "importmulti", request);
            }
            both.ok("watch", "importpubkey", json!([paid, "key", true]));
            compare_by_address(&both, "watch", &address);
        }
    }
    both.stop();
}

/// `descriptor` with its checksum.
fn checked(both: &Both, descriptor: &str) -> String {
    let info = both.ok("", "getdescriptorinfo", json!([descriptor]));
    format!("{descriptor}#{}", as_str(field(&info, "checksum")))
}

#[test]
fn pay_to_pubkey_has_no_address() {
    pay_to_pubkey(Kind::Descriptors);
}

#[test]
fn pay_to_pubkey_has_no_address_in_a_legacy_wallet() {
    pay_to_pubkey(Kind::Legacy);
}

/// AD-WL2-12: a payment to a pool of `pk()` counts for the empty label in dashd until the wallet is
/// loaded again, through an address-book entry without an address. rdashd has no such entry. The
/// amounts of the wallet are the same.
#[test]
fn a_pool_of_pk_and_the_empty_label() {
    let both = Both::start(&[]);
    both.ok("", "createwallet", json!(["watch", true, true, "", false, true, true]));
    let info = both.ok("", "getdescriptorinfo", json!([format!("pk({ROOT}/0/*)")]));
    let desc = as_str(field(&info, "descriptor"));
    let request = json!([[{"desc": desc, "timestamp": "now", "active": true, "range": 5}]]);
    both.ok("watch", "importdescriptors", request);
    both.pass_on(&both.miner.generate_to_descriptor(1, &format!("pk({ROOT}/0/0)")));
    both.mine(100, NOBODY);

    let received = || {
        both.ok("watch", "getbalances", json!([]));
        both.answers("watch", "getreceivedbylabel", json!([""]))
    };
    let refused = |message: &str| Err((-4, message.to_owned()));
    let unknown = refused("Label not found in wallet");
    let [theirs, ours] = received();
    assert!(theirs.as_ref().is_ok_and(|amount| amount != "0.00000000"), "{theirs:?}");
    assert_eq!(ours, unknown);

    both.ok("", "unloadwallet", json!(["watch"]));
    both.ok("", "loadwallet", json!(["watch"]));
    assert_eq!(received(), [refused("Address not found in wallet"), unknown]);
    both.stop();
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

/// An argument of a `protx` command: its good value, and wrong or unusual ones.
type Argument = (Value, Vec<Value>);

/// The refusals of the `protx` commands of the wallet: every command without arguments, with one too
/// many and with each argument replaced in turn. A call with good arguments is refused too, because
/// there is no masternode and no coin of 1,000.
fn protx_calls(both: &Both, own: &str) -> Vec<(&'static str, Value)> {
    let coin = &both.coins("w", own)[0];
    let input = json!([{"txid": coin.txid, "vout": coin.vout}]);
    let funding = both.text("", "createrawtransaction", json!([input, [{NOBODY: 1}]]));
    let script =
        Base58CkString::encode(&[&[19][..], &[7; 20]].concat()).expect("short").to_string();
    let operator_key = derive_basic_bls_key(&[0x57; 32], 1).pk.to_string();
    let argument = |good: Value, wrong: Value| -> Argument {
        (good, serde_json::from_value(wrong).expect("a list"))
    };

    let masternode = argument(json!("11".repeat(32)), json!(["", "zz", "11", 5, null]));
    let hash = argument(json!(coin.txid), json!(["", "zz", "11", ZERO, 5, null]));
    let index = argument(json!(coin.vout), json!([-1, 9, 1.5, "0", 2_147_483_648_u64, null]));
    let service = argument(
        json!("127.0.0.1:19001"),
        json!([
            "",
            "nowhere",
            "127.0.0.1",
            "127.0.0.1:0",
            "1.2.3.4:19001",
            5,
            {},
            [],
            [5],
            ["", ""],
            ["127.0.0.1:19001", "127.0.0.1:19001"],
            null
        ]),
    );
    let key = argument(json!(own), json!(["", NO_SUCH, script, 5, null]));
    let operator =
        argument(json!(operator_key), json!(["", "zz", "00".repeat(48), KEYS[0], 5, null]));
    let share = argument(json!("0"), json!(["", "x", -1, 100.01, "0.001", "100.01", [], null]));
    let one = |reward: Value| json!([{"address": NOBODY, "reward": reward}]);
    let payout = argument(
        json!(NOBODY),
        json!(["", NO_SUCH, 5, null, [], [5], [{}], [{"address": NO_SUCH, "reward": 10_000}],
            one(json!(10_000)), one(json!(9_999)), one(json!(10_001)), one(json!(-1)), one(json!("x")),
            vec![json!({"address": NOBODY, "reward": 1_000}); 9]]),
    );
    let fee = argument(json!(NOBODY), json!(["", NO_SUCH, own, 5, null]));
    let submit = argument(json!(false), json!(["x", 5, [], null]));
    let secret = format!("{}01", "00".repeat(31));
    let secret = argument(json!(secret), json!(["", "zz", ZERO, "ff".repeat(32), 5, null]));
    let node_id = argument(json!("22".repeat(20)), json!(["", "zz", "22", ZERO, 5, null]));
    let ports = |good: &str| {
        argument(
            json!(good),
            json!([
                "",
                "x",
                0,
                65_536,
                22_003,
                "127.0.0.1:22001",
                ["127.0.0.1:22001"],
                ["1"],
                [1],
                [],
                {},
                null
            ]),
        )
    };
    let [p2p, https] = ["22001", "22002"].map(ports);
    let raw = argument(json!(funding), json!(["", "zz", "00", 5, null]));
    // Good shares, but 1 DASH short of the collateral.
    let second = both.address("w", "second");
    let table = |amount: Value, refund: &str, reward: &str, owner: &str| {
        json!([
            {"amount": amount, "refundAddress": refund, "rewardAddress": reward, "ownerAddress": owner},
            {"amount": 49_900_000_000_u64, "refundAddress": NOBODY, "ownerAddress": second},
        ])
    };
    let half = || json!(50_000_000_000_u64);
    let shares = argument(
        table(half(), NOBODY, NOBODY, own),
        json!([
            [],
            [5],
            [{}, {}],
            [5, 5],
            {},
            "x",
            null,
            table(json!(-1), NOBODY, NOBODY, own),
            table(json!("x"), NOBODY, NOBODY, own),
            table(half(), NO_SUCH, NOBODY, own),
            table(half(), NOBODY, NO_SUCH, own),
            table(half(), NOBODY, "", own),
            table(half(), NOBODY, NOBODY, NO_SUCH),
            table(half(), NOBODY, NOBODY, &script),
            table(half(), NOBODY, NOBODY, &second)
        ]),
    );
    let number = argument(json!(0), json!([-1, 1.5, "1", 4_294_967_296_u64, null]));
    let signed = |entry: Value| json!([entry]);
    let signature = argument(
        signed(json!({"shareIndex": 0, "signature": "A".repeat(87) + "="})),
        json!([
            [],
            [5],
            [{}],
            {},
            null,
            signed(json!({"shareIndex": -1, "signature": ""})),
            signed(json!({"shareIndex": 0, "signature": "AAAA"})),
            signed(json!({"shareIndex": 0, "signature": "?"}))
        ]),
    );
    let base64 = argument(json!("AAAA"), json!(["", "?", 5, null]));
    let reason = argument(json!(0), json!([-1, 4, "1", 1.5, null]));

    let platform = [&node_id, &p2p, &https];
    let terms = [&service, &key, &operator, &key, &share, &payout];
    let shared = [&raw, &shares, &service, &operator, &key, &share, &number, &number];
    let register = [&[&hash, &index], &terms[..], &[&fee, &submit]].concat();
    let register_fund = [&[&key], &terms[..], &[&fee, &submit]].concat();
    let register_prepare = [&[&hash, &index], &terms[..], &[&fee]].concat();
    let update_registrar = vec![&masternode, &operator, &key, &payout, &fee, &submit];
    let commands: [(&str, Vec<&Argument>); 23] = [
        ("register", register.clone()),
        ("register_legacy", register),
        ("register_evo", [&[&hash, &index], &terms[..], &platform, &[&fee, &submit]].concat()),
        ("register_fund", register_fund.clone()),
        ("register_fund_legacy", register_fund),
        ("register_fund_evo", [&[&key], &terms[..], &platform, &[&fee, &submit]].concat()),
        ("register_prepare", register_prepare.clone()),
        ("register_prepare_legacy", register_prepare),
        ("register_prepare_evo", [&[&hash, &index], &terms[..], &platform, &[&fee]].concat()),
        ("register_submit", vec![&raw, &base64]),
        ("update_service", vec![&masternode, &service, &secret, &fee, &fee, &submit]),
        (
            "update_service_evo",
            [&[&masternode, &service, &secret], &platform[..], &[&fee, &fee, &submit]].concat(),
        ),
        ("update_registrar", update_registrar.clone()),
        ("update_registrar_legacy", update_registrar),
        ("revoke", vec![&masternode, &secret, &reason, &fee, &submit]),
        ("shared_register_prepare", shared.to_vec()),
        ("shared_register_prepare_evo", [&shared[..], &platform].concat()),
        ("shared_sign", vec![&raw, &submit]),
        ("shared_combine", vec![&raw, &signature, &submit]),
        ("shared_dissolve", vec![&masternode, &number, &number, &submit, &submit]),
        ("shared_dissolve_prepare", vec![&masternode, &number, &number]),
        ("shared_update_share", vec![&masternode, &number, &key, &fee, &submit]),
        ("shared_update_registrar_prepare", vec![&masternode, &operator, &key, &fee]),
    ];
    let mut calls = Vec::new();
    for (command, arguments) in commands {
        let mut call = |params: Vec<Value>| {
            calls.push(("protx", Value::Array([vec![json!(command)], params].concat())));
        };
        let good: Vec<Value> = arguments.iter().map(|(good, _)| good.clone()).collect();
        call(Vec::new());
        call(good.clone());
        call([good.clone(), vec![json!(1)]].concat());
        for (i, (_, wrong)) in arguments.iter().enumerate() {
            for value in wrong {
                let mut params = good.clone();
                params[i] = value.clone();
                call(params);
            }
        }
    }
    calls
}

/// Before V24, and after it with the `_legacy` commands turned on. V24's masternodes have several
/// payouts and addresses.
#[test]
fn protx_refusals_are_dashds() {
    let mut both = Both::start(&[
        "-keypool=5",
        "-dip3params=2:2",
        "-testactivationheight=v20@100",
        "-testactivationheight=mn_rr@100",
        "-testactivationheight=v24@130",
    ]);
    both.restore("w", Kind::Descriptors, PHRASE);
    let own = both.address("w", "own");
    both.mine(1, &own);
    both.mine(100, NOBODY);
    both.refuse_all("w", &protx_calls(&both, &own));
    both.restart(&["-deprecatedrpc=legacy_mn"]);
    both.mine(60, NOBODY);
    both.refuse_all("w", &protx_calls(&both, &own));
    both.refuse_all("none", &[("protx", json!(["register_submit", "00", ""]))]);
    both.stop();
}
