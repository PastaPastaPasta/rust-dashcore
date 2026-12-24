//! A dashd and an rdashd with wallets that are told the same, for the comparisons of the wallet's
//! commands. Both restore the same phrase at the same mock time and get the same blocks from a
//! third node, and a payment has one coin to choose from or names its coins, so every reply must be
//! the same.

use std::cell::Cell;
use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::net::{
    Binary, Json, NODE_ADDRESSES, Node, RpcError, TIME_GENESIS_BLOCK, as_array, as_i64, as_str,
    field, scaled,
};
use super::{PATIENCE, Reply, RetainedHome, cookie, http_raw_within, post_request};

pub const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                      abandon abandon about";
pub const OTHER_PHRASE: &str = "legal winner thank year wave sausage worth useful legal winner thank \
                            yellow";

/// An address in no wallet of the tests.
pub const NOBODY: &str = NODE_ADDRESSES[3];

/// More than eight hours: after it a payment's lock time is 0 and not a height near the tip, which
/// can be a random one.
pub const LATER: u64 = 10 * 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Descriptors,
    Legacy,
}

/// A dashd and an rdashd that are told the same, and the dashd without a wallet that mines for them.
pub struct Both {
    pub nodes: [Node; 2],
    pub miner: Node,
    clock: Cell<u64>,
    _home: RetainedHome,
}

impl Both {
    pub fn start(options: &[&str]) -> Both {
        let home = RetainedHome::new("story-wallet-");
        let start = |index, binary: Binary, first: &[&str]| {
            let mut node = Node::new(&binary, &home, index, &[first, options].concat());
            node.blocksonly = false;
            node.start_with(Some(TIME_GENESIS_BLOCK), &[]);
            node
        };
        let wallet = ["-disablewallet=0", "-fallbackfee=0.00001"];
        Both {
            nodes: [start(0, Binary::dashd(), &wallet), start(1, Binary::rdashd(), &wallet)],
            miner: start(2, Binary::dashd(), &[]),
            clock: Cell::new(TIME_GENESIS_BLOCK),
            _home: home,
        }
    }

    /// Restarts both nodes with `options` too, at the same mock time.
    pub fn restart(&mut self, options: &[&str]) {
        let options: Vec<_> = options.iter().map(|&option| option.to_owned()).collect();
        for node in &mut self.nodes {
            node.stop();
            node.start_with(Some(self.clock.get()), &options);
        }
    }

    pub fn stop(mut self) {
        for node in self.nodes.iter_mut().chain([&mut self.miner]) {
            node.stop();
        }
    }

    /// One node's reply on the endpoint of `wallet`.
    pub fn ask(node: &Node, wallet: &str, method: &str, params: &Value) -> Result<Json, RpcError> {
        let body = json!({"method": method, "params": params, "id": 1}).to_string();
        let path = if wallet.is_empty() {
            "/".into()
        } else {
            format!("/wallet/{wallet}")
        };
        let request = post_request(&path, Some(&cookie(&node.datadir)), &body);
        // dashd's first scan of 100,000 transactions takes two minutes.
        let patience = if method == "rescanblockchain" {
            scaled(600)
        } else {
            PATIENCE
        };
        let reply = http_raw_within(node.rpc_port, request.as_bytes(), patience);
        let reply = Reply::parse(&reply);
        let body = Json::read(reply.body.as_bytes()).expect("a JSON reply");
        assert_eq!(keys(&body), ["result", "error", "id"], "{}", reply.body);
        assert_eq!(field(&body, "id").write(), "1");
        let (result, error) = (field(&body, "result"), field(&body, "error"));
        if error.is_null() {
            assert_eq!(reply.status, 200, "{}", reply.body);
            return Ok(result.clone());
        }
        assert_eq!(keys(error), ["code", "message"], "{}", reply.body);
        assert!(result.is_null(), "{}", reply.body);
        let code = as_i64(field(error, "code"));
        // Core: httprpc.cpp JSONErrorReply
        let status = match code {
            -32600 => 400,
            -32601 => 404,
            _ => 500,
        };
        assert_eq!(reply.status, status, "{}", reply.body);
        Err(RpcError {
            code,
            message: as_str(field(error, "message")).to_owned(),
        })
    }

    /// What both nodes answer. They must answer the same.
    #[track_caller]
    pub fn call(&self, wallet: &str, method: &str, params: Value) -> Result<Json, RpcError> {
        let [mut theirs, ours] = self.nodes.each_ref().map(|node| {
            let mut reply = Self::ask(node, wallet, method, &params);
            if let Ok(reply) = &mut reply {
                same_order(method, reply);
            }
            reply
        });
        // AD-WL2A-2: rdashd has no Berkeley DB.
        if let ("getwalletinfo", Ok(Json::Obj(info))) = (method, &mut theirs) {
            let format = info.iter_mut().find(|(key, _)| key == "format").expect("a format");
            if as_str(&format.1) == "bdb" {
                format.1 = Json::Str("sqlite".to_owned());
            }
        }
        let text =
            |reply: &Result<Json, RpcError>| reply.as_ref().map(Json::write).unwrap_or_default();
        assert!(
            ours == theirs,
            "[{wallet}] {method} {params}\nrdashd: {} {:?}\ndashd:  {} {:?}",
            text(&ours),
            ours.as_ref().err(),
            text(&theirs),
            theirs.as_ref().err(),
        );
        theirs
    }

    #[track_caller]
    pub fn ok(&self, wallet: &str, method: &str, params: Value) -> Json {
        let shown = format!("[{wallet}] {method} {params}");
        match self.call(wallet, method, params) {
            Ok(result) => result,
            Err(e) => panic!("{shown}: {e:?}"),
        }
    }

    /// As [`Both::ok`], for a result that is a string.
    #[track_caller]
    pub fn text(&self, wallet: &str, method: &str, params: Value) -> String {
        as_str(&self.ok(wallet, method, params)).to_owned()
    }

    /// Both nodes refuse the call alike, for a reason that has `reason` in it.
    #[track_caller]
    pub fn refused(&self, wallet: &str, method: &str, params: Value, reason: &str) {
        let shown = format!("[{wallet}] {method} {params}");
        match self.call(wallet, method, params) {
            Ok(result) => panic!("{shown}: {}", result.write()),
            Err(e) => assert!(e.message.contains(reason), "{shown}: {e:?}"),
        }
    }

    /// An empty wallet that is loaded again at the next start.
    pub fn create(&self, wallet: &str, kind: Kind) {
        let descriptors = kind == Kind::Descriptors;
        self.ok("", "createwallet", json!([wallet, false, true, "", false, descriptors, true]));
    }

    /// A wallet with the keys of `phrase`.
    pub fn restore(&self, wallet: &str, kind: Kind, phrase: &str) {
        self.create(wallet, kind);
        self.ok(wallet, "upgradetohd", json!([phrase]));
    }

    /// What `dumpwallet` writes, compared but for the name and the version of the program in the
    /// first line (AD-WL2-6).
    // Core: wallet/rpc/backup.cpp:1012-1025
    pub fn dump(&self, wallet: &str, name: &str) -> String {
        let [theirs, ours] = [0, 1].map(|i| {
            let (node, program) = (&self.nodes[i], ["Dash Core", "rdashd"][i]);
            let path = node.datadir.join(name);
            let told = Self::ask(node, wallet, "dumpwallet", &json!([path])).unwrap();
            let version = as_str(field(&told, "dashcoreversion"));
            let text = std::fs::read_to_string(path).unwrap();
            let (first, rest) = text.split_once('\n').expect("a first line");
            assert_eq!(first, format!("# Wallet dump created by {program} {version}"));
            rest.to_owned()
        });
        for (ours, theirs) in ours.lines().zip(theirs.lines()) {
            assert_eq!(ours, theirs, "rdashd's line, then dashd's");
        }
        assert_eq!(ours.len(), theirs.len());
        theirs
    }

    pub fn address(&self, wallet: &str, label: &str) -> String {
        self.text(wallet, "getnewaddress", json!([label]))
    }

    /// The mock time of the nodes.
    pub fn now(&self) -> u64 {
        self.clock.get()
    }

    pub fn later(&self, secs: u64) {
        self.clock.set(self.clock.get() + secs);
        for node in self.nodes.iter().chain([&self.miner]) {
            assert!(node.call("setmocktime", &format!("[{}]", self.clock.get())).is_null());
        }
    }

    /// Hands both nodes the miner's blocks. The clock goes on, for later payments' lock times.
    pub fn pass_on(&self, hashes: &[String]) {
        for hash in hashes {
            let block = self.miner.raw_block(hash);
            let [theirs, ours] = self.nodes.each_ref().map(|node| node.submit(&block).write());
            assert_eq!(ours, theirs, "rdashd's reply to a block, then dashd's");
        }
        for node in &self.nodes {
            assert_eq!(node.best_hash(), self.miner.best_hash());
            node.call("syncwithvalidationinterfacequeue", "[]");
        }
        self.later(LATER);
    }

    /// Mines what the miner has in its mempool.
    pub fn mine(&self, blocks: u32, address: &str) -> Vec<String> {
        let hashes = self.miner.generate_to(blocks, address);
        self.pass_on(&hashes);
        hashes
    }

    /// A block of these transactions alone, which the miner alone has.
    pub fn block_of(&self, txs: &[&str]) -> String {
        let block = self.miner.call("generateblock", &json!([NOBODY, txs]).to_string());
        as_str(field(&block, "hash")).to_owned()
    }

    pub fn mine_only(&self, txs: &[&str]) -> String {
        let hash = self.block_of(txs);
        self.pass_on(std::slice::from_ref(&hash));
        hash
    }

    /// The chain loses `block` and those on it to `blocks` new ones, one more than it had.
    pub fn reorganize(&self, block: &str, blocks: usize) {
        self.miner.invalidate(block);
        let hashes: Vec<_> = (0..blocks).map(|_| self.block_of(&[])).collect();
        self.pass_on(&hashes);
    }

    /// A transaction with these inputs and outputs, signed by `wallet`.
    pub fn signed(&self, wallet: &str, inputs: &[Coin], outputs: Value) -> String {
        let raw = self.text(wallet, "createrawtransaction", json!([outpoints(inputs), outputs]));
        let signed = self.ok(wallet, "signrawtransactionwithwallet", json!([raw]));
        assert!(field(&signed, "complete").is_true(), "{}", signed.write());
        as_str(field(&signed, "hex")).to_owned()
    }

    /// The miner would take `tx`, by the rules for relay; the transaction without its signatures
    /// and with its inputs in order.
    pub fn accepted(&self, tx: &str) -> (Vec<(Coin, i64)>, [String; 4]) {
        let reply = self.miner.call("testmempoolaccept", &json!([[tx], 0]).to_string());
        assert!(field(&as_array(&reply)[0], "allowed").is_true(), "{}", reply.write());
        let tx = self.miner.call("decoderawtransaction", &json!([tx]).to_string());
        let mut inputs: Vec<_> = as_array(field(&tx, "vin"))
            .iter()
            .map(|input| (Coin::read(input), as_i64(field(input, "sequence"))))
            .collect();
        inputs.sort();
        (inputs, ["version", "type", "locktime", "vout"].map(|key| field(&tx, key).write()))
    }

    /// The coins `sendall` spends. Core takes them in the order of a hash map, so everything else
    /// in the two transactions must be the same.
    pub fn all_coins(&self, wallet: &str) -> Vec<Coin> {
        let params = json!([[NOBODY], null, "unset", null, {"add_to_wallet": false}]);
        let [theirs, ours] = self.nodes.each_ref().map(|node| {
            let reply = Self::ask(node, wallet, "sendall", &params).unwrap();
            assert!(field(&reply, "complete").is_true());
            self.accepted(as_str(field(&reply, "hex")))
        });
        assert_eq!(ours, theirs, "what rdashd's sendall does, then dashd's");
        theirs.0.into_iter().map(|(coin, _)| coin).collect()
    }

    pub fn send_raw(&self, tx: &str) -> String {
        let params = json!([tx, 0]);
        self.miner.call("sendrawtransaction", &params.to_string());
        self.text("", "sendrawtransaction", params)
    }

    /// The miner takes a transaction that `wallet` has sent, by the rules for relay; its hex.
    pub fn relay(&self, wallet: &str, txid: &str) -> String {
        let entry = self.ok(wallet, "gettransaction", json!([txid, true, true]));
        let tx = as_str(field(&entry, "hex")).to_owned();
        self.miner.call("sendrawtransaction", &json!([tx, 0]).to_string());
        tx
    }

    /// `wallet`'s coins at `address`.
    pub fn coins(&self, wallet: &str, address: &str) -> Vec<Coin> {
        let coins = self.ok(wallet, "listunspent", json!([0, 9_999_999, [address]]));
        as_array(&coins).iter().map(Coin::read).collect()
    }

    /// Everything the wallet tells of its money and its history, compared.
    #[track_caller]
    pub fn compare_money(&self, wallet: &str) -> Vec<Json> {
        self.ok(wallet, "getbalances", json!([]));
        self.ok(wallet, "getunconfirmedbalance", json!([]));
        for params in [
            json!([]),
            json!(["*", 0]),
            json!(["*", 1, true]),
            json!(["*", 6]),
            json!(["*", 0, true, true]),
        ] {
            self.ok(wallet, "getbalance", params);
        }
        self.ok(wallet, "getwalletinfo", json!([]));
        for params in [
            json!([]),
            json!([0]),
            json!([0, 9_999_999, [], true, {"include_immature_coinbase": true}]),
        ] {
            self.ok(wallet, "listunspent", params);
        }
        self.ok(wallet, "listaddressgroupings", json!([]));
        self.ok(wallet, "listaddressbalances", json!([]));
        for params in [json!([0, true, true, true]), json!([1, false, true]), json!([])] {
            self.ok(wallet, "listreceivedbyaddress", params);
        }
        let labels = self.ok(wallet, "listreceivedbylabel", json!([0, true, true, true]));
        for label in as_array(&labels) {
            let label = as_str(field(label, "label"));
            for depth in [0, 1, 6] {
                self.ok(wallet, "getreceivedbylabel", json!([label, depth, true]));
            }
            let addresses = self.ok(wallet, "getaddressesbylabel", json!([label]));
            let Json::Obj(addresses) = addresses else {
                panic!("the addresses of a label are an object")
            };
            for (address, _) in addresses {
                self.ok(wallet, "getreceivedbyaddress", json!([address, 0, false, true]));
            }
        }
        let history = self.ok(wallet, "listtransactions", json!(["*", 10_000, 0, true]));
        let history = as_array(&history).to_vec();
        self.ok(wallet, "listtransactions", json!(["*", 7, 3]));
        self.ok(wallet, "listsinceblock", json!([]));
        self.ok(wallet, "listsinceblock", json!([self.miner.block_hash(0), 6, true, true]));
        let txids: BTreeSet<_> =
            history.iter().map(|entry| as_str(field(entry, "txid")).to_owned()).collect();
        for txid in txids {
            self.ok(wallet, "gettransaction", json!([txid, true, true]));
        }
        history
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Coin {
    pub txid: String,
    pub vout: i64,
}

impl Coin {
    pub fn read(entry: &Json) -> Coin {
        Coin {
            txid: as_str(field(entry, "txid")).to_owned(),
            vout: as_i64(field(entry, "vout")),
        }
    }
}

pub fn outpoints(coins: &[Coin]) -> Vec<Value> {
    coins.iter().map(|coin| json!({"txid": coin.txid, "vout": coin.vout})).collect()
}

fn keys(value: &Json) -> Vec<&str> {
    let Json::Obj(fields) = value else {
        panic!("not an object: {}", value.write())
    };
    fields.iter().map(|(key, _)| key.as_str()).collect()
}

/// Puts in order what Core lists in the order of a hash map with a random salt or of a directory's
/// entries, and nothing else.
// Core: wallet/wallet.h mapWallet; wallet/db.cpp ListDatabases
fn same_order(method: &str, reply: &mut Json) {
    match (method, reply) {
        ("listunspent" | "masternode", Json::Arr(items)) => items.sort_by_cached_key(Json::write),
        ("listwalletdir", Json::Obj(fields)) => {
            for (_, wallets) in fields {
                let Json::Arr(wallets) = wallets else {
                    panic!("a list of wallets")
                };
                wallets.sort_by_cached_key(Json::write);
            }
        }
        // The entries of one transaction stay as they are.
        ("listsinceblock", Json::Obj(fields)) => {
            let list = fields.iter_mut().find(|(key, _)| key == "transactions");
            let Some((_, Json::Arr(entries))) = list else {
                panic!("a list of transactions")
            };
            entries.sort_by_cached_key(|entry| as_str(field(entry, "txid")).to_owned());
        }
        ("listreceivedbyaddress", Json::Arr(entries)) => {
            for entry in entries {
                let Json::Obj(fields) = entry else {
                    panic!("not an object")
                };
                for (key, value) in fields {
                    if let ("txids", Json::Arr(txids)) = (key.as_str(), value) {
                        txids.sort_by_cached_key(Json::write);
                    }
                }
            }
        }
        _ => {}
    }
}
