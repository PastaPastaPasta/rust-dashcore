//! The two nodes of a test, and the checks that end each of its steps.

use std::cell::Cell;

use dash_testkit::keys::derive_basic_bls_key;
use serde_json::{Value, json};

use crate::common::RetainedHome;
use crate::common::mine::hex;
use crate::common::net::{
    Binary, Json, NODE_ADDRESSES, Node, RpcError, TIME_GENESIS_BLOCK, as_array, as_i64, as_str,
    connect, field, wait_for,
};

/// The first height under V24's rules, a multiple of the deployment's window.
const V24_HEIGHT: i64 = 240;

/// How far the clock moves before a block: past the ten minutes a miner waits for an
/// InstantSend lock.
const BLOCK_SECS: u64 = 601;

/// An address in neither wallet, for blocks whose reward nobody needs.
const NOBODY: &str = NODE_ADDRESSES[3];

/// The fields of a `protx info` or `protx list` entry that belong to one node: `metaInfo` is its
/// own record of connections and mixing with the masternode, and `wallet` tells which of the
/// masternode's keys and scripts its own wallet holds.
const OWN_FIELDS: [&str; 2] = ["metaInfo", "wallet"];

/// A proTxHash of no masternode.
pub const UNKNOWN: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// An operator's key pair in hex. It has no `Debug`, so that no output shows the secret key.
pub struct Operator {
    pub secret: String,
    pub public: String,
}

pub struct Pair {
    nodes: [Node; 2],
    time: Cell<u64>,
    operators: Cell<u32>,
    ports: Cell<u16>,
    _home: RetainedHome,
}

impl Pair {
    /// Starts `programs` as two connected nodes at a height where V24 is not active, each with a
    /// wallet that can spend 40 block rewards.
    pub fn start(programs: &[Binary; 2]) -> Pair {
        let home = RetainedHome::new("protx-interop-");
        let v24 = format!("-vbparams=v24:0:999999999999:{V24_HEIGHT}:10:8:6:5:0");
        let options = [
            "-disablewallet=0",
            "-fallbackfee=0.00001",
            "-keypool=10",
            "-whitelist=noban@127.0.0.1",
            "-dip3params=2:2",
            "-testactivationheight=v20@100",
            "-testactivationheight=mn_rr@100",
            &v24,
        ];
        let nodes = [0, 1].map(|i| {
            let mut node = Node::new(&programs[i], &home, i, &options);
            node.blocksonly = false;
            node.start_with(Some(TIME_GENESIS_BLOCK), &[]);
            node
        });
        let pair = Pair {
            nodes,
            time: Cell::new(TIME_GENESIS_BLOCK),
            operators: Cell::new(0),
            ports: Cell::new(20_000),
            _home: home,
        };
        for who in [0, 1] {
            pair.rpc(who, "createwallet", json!(["w"]));
            // A node drops every transaction it is sent until this sync is done.
            wait_for("the masternode sync", 60, || {
                pair.text(who, "mnsync", json!(["next"]))
                    == "sync updated to MASTERNODE_SYNC_FINISHED"
            });
        }
        connect(&pair.nodes[0], &pair.nodes[1]);
        for who in [0, 1] {
            let address = pair.address(who);
            pair.mine(who, 40, &address);
        }
        pair.mine(0, 100, NOBODY);
        pair
    }

    pub fn stop(&mut self) {
        for node in &mut self.nodes {
            node.stop();
        }
    }

    /// Mines until V24's rules hold for the next block.
    pub fn activate_v24(&self) {
        let height = self.nodes[0].block_count();
        assert!(height < V24_HEIGHT - 1, "V24 is active at {height} already");
        self.mine(0, (V24_HEIGHT - 1 - height) as u32, NOBODY);
    }

    /// Calls `method` on node `who`; an error fails the test without naming the parameters,
    /// which may hold an operator's secret key.
    pub fn rpc(&self, who: usize, method: &str, params: Value) -> Json {
        self.nodes[who]
            .try_call(method, &params.to_string())
            .unwrap_or_else(|e| panic!("node {who} {method}: {e:?}"))
    }

    /// As [`Pair::rpc`], for a result that is a string.
    pub fn text(&self, who: usize, method: &str, params: Value) -> String {
        as_str(&self.rpc(who, method, params)).to_owned()
    }

    fn try_protx(
        &self,
        who: usize,
        command: &str,
        args: impl Into<Value>,
    ) -> Result<Json, RpcError> {
        let Value::Array(mut params) = args.into() else {
            panic!("protx {command}: the arguments are not a list")
        };
        params.insert(0, json!(command));
        self.nodes[who].try_call("protx", &Value::Array(params).to_string())
    }

    pub fn protx(&self, who: usize, command: &str, args: impl Into<Value>) -> Json {
        self.try_protx(who, command, args)
            .unwrap_or_else(|e| panic!("node {who} protx {command}: {e:?}"))
    }

    /// As [`Pair::protx`], for a result that is a string: a transaction or its id.
    pub fn protx_text(&self, who: usize, command: &str, args: impl Into<Value>) -> String {
        as_str(&self.protx(who, command, args)).to_owned()
    }

    /// `protx <command>` fails on node `who` with this code and text.
    pub fn fails(
        &self,
        who: usize,
        command: &str,
        args: impl Into<Value>,
        code: i64,
        message: &str,
    ) {
        let expected = RpcError {
            code,
            message: message.to_owned(),
        };
        match self.try_protx(who, command, args) {
            Ok(_) => panic!("node {who} protx {command} succeeded, expected {expected:?}"),
            Err(e) => assert_eq!(e, expected, "node {who} protx {command}"),
        }
    }

    /// `protx <command>` fails on both nodes with this code and text.
    pub fn both_fail(&self, command: &str, args: impl Into<Value>, code: i64, message: &str) {
        let args = args.into();
        for who in [0, 1] {
            self.fails(who, command, args.clone(), code, message);
        }
    }

    /// A new address of `who`'s wallet.
    pub fn address(&self, who: usize) -> String {
        self.text(who, "getnewaddress", json!([]))
    }

    /// A service address no other masternode of the test has.
    pub fn service(&self) -> String {
        format!("127.0.0.1:{}", self.port())
    }

    pub fn port(&self) -> u16 {
        self.ports.set(self.ports.get() + 1);
        self.ports.get()
    }

    /// An operator key no other masternode of the test has.
    pub fn operator(&self) -> Operator {
        self.operators.set(self.operators.get() + 1);
        let key = derive_basic_bls_key(&[0x57; 32], self.operators.get());
        Operator {
            secret: hex(key.sk.as_bytes()),
            public: key.pk.to_string(),
        }
    }

    /// Pays whole DASH to each address from `who`'s wallet, in one confirmed transaction.
    pub fn fund(&self, who: usize, payments: &[(&str, u32)]) {
        let amounts: Value =
            payments.iter().map(|&(address, amount)| (address.to_owned(), json!(amount))).collect();
        let txid = self.text(who, "sendmany", json!(["", amounts]));
        self.confirm(1 - who, &txid);
    }

    /// The one coin at `address` of `who`'s wallet, as its txid and output index.
    pub fn coin(&self, who: usize, address: &str) -> (String, i64) {
        let coins = self.rpc(who, "listunspent", json!([1, 9_999_999, [address]]));
        let [coin] = as_array(&coins) else {
            panic!("not one coin at {address}: {}", coins.write())
        };
        (as_str(field(coin, "txid")).to_owned(), as_i64(field(coin, "vout")))
    }

    fn advance(&self, secs: u64) {
        self.time.set(self.time.get() + secs);
        for who in [0, 1] {
            self.rpc(who, "setmocktime", json!([self.time.get()]));
        }
    }

    /// `miner` mines `blocks` to `address`; returns the last one's hash once both nodes and
    /// their wallets have it.
    fn mine(&self, miner: usize, blocks: u32, address: &str) -> String {
        self.advance(BLOCK_SECS);
        let tip = self.nodes[miner].generate_to(blocks, address).pop().expect("a block");
        wait_for("both nodes to connect the block", 60, || {
            self.nodes.iter().all(|node| node.best_hash() == tip)
        });
        for who in [0, 1] {
            self.rpc(who, "syncwithvalidationinterfacequeue", json!([]));
        }
        tip
    }

    /// Both nodes take `txid` into their mempools, and both connect a block with it that `miner`
    /// mines.
    fn confirm(&self, miner: usize, txid: &str) {
        let has = |list: &Json| as_array(list).iter().any(|id| as_str(id) == txid);
        wait_for("both mempools to have the transaction", 60, || {
            // Relay timers run on the mock clock.
            self.advance(2);
            [0, 1].iter().all(|&who| has(&self.rpc(who, "getrawmempool", json!([]))))
        });
        let tip = self.mine(miner, 1, NOBODY);
        let block = self.rpc(miner, "getblock", json!([tip, 1]));
        assert!(has(field(&block, "tx")), "{txid} is not in block {tip}");
    }

    /// Confirms `txid`, which `maker` made, in a block of the other node, then compares what both
    /// nodes tell of the masternode and of the whole list. Returns the masternode's state.
    pub fn step(&self, maker: usize, txid: &str, pro_tx_hash: &str) -> Json {
        self.confirm(1 - maker, txid);
        let [ours, theirs] =
            [0, 1].map(|who| common_fields(&self.protx(who, "info", json!([pro_tx_hash]))));
        assert_eq!(ours.write(), theirs.write(), "protx info");
        self.lists_agree();
        field(&ours, "state").clone()
    }

    /// As [`Pair::step`], for a transaction that removes the masternode.
    pub fn removal(&self, maker: usize, txid: &str, pro_tx_hash: &str) {
        self.confirm(1 - maker, txid);
        self.both_fail("info", json!([pro_tx_hash]), -8, &format!("{pro_tx_hash} not found"));
        let list = self.lists_agree();
        assert!(list.iter().all(|entry| as_str(field(entry, "proTxHash")) != pro_tx_hash));
    }

    fn lists_agree(&self) -> Vec<Json> {
        let [ours, theirs] = [0, 1].map(|who| -> Vec<Json> {
            let list = self.protx(who, "list", json!(["registered", true]));
            as_array(&list).iter().map(common_fields).collect()
        });
        assert_eq!(
            Json::Arr(ours.clone()).write(),
            Json::Arr(theirs).write(),
            "protx list registered true"
        );
        ours
    }
}

/// `entry` without its [`OWN_FIELDS`], which it must have.
fn common_fields(entry: &Json) -> Json {
    let Json::Obj(fields) = entry else {
        panic!("not an object: {}", entry.write())
    };
    let (own, common): (Vec<_>, Vec<_>) =
        fields.iter().cloned().partition(|(key, _)| OWN_FIELDS.contains(&key.as_str()));
    assert_eq!(own.len(), OWN_FIELDS.len(), "{}", entry.write());
    Json::Obj(common)
}
