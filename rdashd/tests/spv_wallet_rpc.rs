//! `rdashd -spv` read-only wallet RPCs against the pinned regtest `dashd` (SB18 S4).
#![cfg(unix)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;

use common::net::{Binary, NODE_ADDRESSES, Node, json_str};
use common::spv::*;
use common::*;
use serde_json::{Value, json};

const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
    abandon abandon about";
const NO_WALLET_MSG: &str = "No wallet is loaded. Load a wallet using loadwallet or create a new \
    one with createwallet. (Note: A default wallet is no longer automatically created)";

fn parse_reply(reply: &Reply) -> Result<Value, (i64, String)> {
    let body: Value = serde_json::from_str(&reply.body)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {} {}", reply.status, reply.body));
    if body["error"].is_null() {
        assert_eq!(reply.status, 200, "{}", reply.body);
        Ok(body["result"].clone())
    } else {
        Err((
            body["error"]["code"].as_i64().unwrap(),
            body["error"]["message"].as_str().unwrap().to_owned(),
        ))
    }
}

fn call_ok(node: &RpcNode, method: &str, params: &str) -> Value {
    parse_reply(&node.call(method, params))
        .unwrap_or_else(|e| panic!("spv {method} {params}: {e:?}"))
}

fn call_err(node: &RpcNode, method: &str, params: &str) -> (i64, String) {
    parse_reply(&node.call(method, params))
        .expect_err(&format!("spv {method} {params} unexpectedly succeeded"))
}

fn dashd_ok(server: &Node, method: &str, params: &str) -> Value {
    let raw = server.call(method, params).write();
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("dashd {method}: {e}: {raw}"))
}

fn dashd_err(server: &Node, method: &str, params: &str) -> (i64, String) {
    let err = server
        .try_call(method, params)
        .expect_err(&format!("dashd {method} {params} unexpectedly succeeded"));
    (err.code, err.message)
}

fn mutate_p2pkh_sig(tx_hex: &str) -> String {
    use dash_consensus::CoreSerialize as _;
    use dash_consensus::primitives::{Transaction, TxIn, decode_tx_exact};

    let raw: Vec<u8> = (0..tx_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&tx_hex[i..i + 2], 16).unwrap())
        .collect();
    let tx = decode_tx_exact(&raw).unwrap().into_value();
    let mut inputs = tx.inputs().to_vec();
    let mut sig = inputs[0].script_sig().as_bytes().to_vec();
    assert_eq!(sig[1], 0x30, "DER sequence");
    assert_eq!(sig[3], 0x02, "DER integer R");
    let r_len = usize::from(sig[4]);
    sig[5 + r_len - 1] ^= 0x01;
    inputs[0] = TxIn::new(inputs[0].prevout(), sig.into(), inputs[0].sequence());
    let mutated = Transaction::new(
        tx.version(),
        tx.tx_type(),
        inputs,
        tx.outputs().to_vec(),
        tx.lock_time(),
        tx.extra_payload().to_vec(),
    );
    mutated.core_serialize().iter().map(|b| format!("{b:02x}")).collect()
}

fn dashd_wallet_ok(server: &Node, wallet: &str, method: &str, params: &str) -> Value {
    let body = format!(r#"{{"method":"{method}","params":{params},"id":1}}"#);
    let path = format!("/wallet/{wallet}");
    let reply = post(server.rpc_port, &path, Some(&cookie(&server.datadir)), &body);
    parse_reply(&reply).unwrap_or_else(|e| panic!("dashd/{wallet} {method} {params}: {e:?}"))
}

fn dashd_wallet_err(server: &Node, wallet: &str, method: &str, params: &str) -> (i64, String) {
    let body = format!(r#"{{"method":"{method}","params":{params},"id":1}}"#);
    let path = format!("/wallet/{wallet}");
    let reply = post(server.rpc_port, &path, Some(&cookie(&server.datadir)), &body);
    parse_reply(&reply)
        .expect_err(&format!("dashd/{wallet} {method} {params} unexpectedly succeeded"))
}

fn derive_wif(change: u32, index: u32) -> String {
    use key_wallet::bip32::{DerivationPath, ExtendedPrivKey};
    use key_wallet::{Mnemonic, Network};
    use std::str::FromStr as _;

    let mnemonic = Mnemonic::from_phrase(MNEMONIC).unwrap();
    let seed = mnemonic.to_seed("");
    let master = ExtendedPrivKey::new_master(Network::Regtest, &*seed).unwrap();
    let path = DerivationPath::from_str(&format!("m/44'/1'/0'/{change}/{index}")).unwrap();
    master.derive_priv(&path).unwrap().to_priv().to_wif()
}

fn derive_address(node: &RpcNode, change: u32, index: u32) -> String {
    let desc =
        call_ok(node, "getdescriptorinfo", &format!(r#"["pkh({TPUB}/{change}/*)"]"#))["descriptor"]
            .as_str()
            .unwrap()
            .to_owned();
    call_ok(node, "deriveaddresses", &format!("[{}, [{index},{index}]]", json_str(&desc)))[0]
        .as_str()
        .unwrap()
        .to_owned()
}

fn wait_spv_synced(node: &RpcNode, height: i64) {
    wait_until(&format!("spv synced to {height}"), || {
        let info = call_ok(node, "getspvinfo", "[]");
        info["synced"] == json!(true)
            && info["headers"] == json!(height)
            && info["filters_committed"] == json!(height)
            && info["wallet_synced_height"] == json!(height)
    });
}

fn wait_spv_tip(node: &RpcNode, height: i64, hash: &str) {
    wait_until(&format!("spv tip at {height} {hash}"), || {
        call_ok(node, "getblockcount", "[]") == json!(height)
            && call_ok(node, "getbestblockhash", "[]") == json!(hash)
            && call_ok(node, "getspvinfo", "[]")["wallet_synced_height"] == json!(height)
    });
}

/// Starts a regtest `dashd` with compact block filters AND wallets enabled, with `TPUB` imported
/// as watch-only descriptor wallet `"spvref"`.
fn filter_server_with_ref_wallet(home: &RetainedHome, blocks: u32) -> Node {
    let flags =
        ["-blockfilterindex=1", "-peerblockfilters=1", "-peerbloomfilters=1", "-disablewallet=0"];
    let mut server = Node::new(&Binary::dashd(), home, 0, &flags);
    server.blocksonly = false;
    server.start_with(None, &[]);
    if blocks > 0 {
        server.generate(blocks);
    }
    dashd_ok(&server, "createwallet", r#"["spvref",true,true,"",false,true,false]"#);
    let ext =
        dashd_ok(&server, "getdescriptorinfo", &format!(r#"["pkh({TPUB}/0/*)"]"#))["descriptor"]
            .as_str()
            .unwrap()
            .to_owned();
    let int =
        dashd_ok(&server, "getdescriptorinfo", &format!(r#"["pkh({TPUB}/1/*)"]"#))["descriptor"]
            .as_str()
            .unwrap()
            .to_owned();
    let reqs = json!([
        {"desc": ext, "active": true, "internal": false, "range": [0, 50], "timestamp": 0},
        {"desc": int, "active": true, "internal": true, "range": [0, 50], "timestamp": 0}
    ]);
    let res = dashd_wallet_ok(&server, "spvref", "importdescriptors", &format!("[{reqs}]"));
    for item in res.as_array().unwrap() {
        assert_eq!(item["success"], json!(true), "{res}");
    }
    server
}

fn txid_set(list: &Value) -> BTreeSet<String> {
    list.as_array().unwrap().iter().map(|e| e["txid"].as_str().unwrap().to_owned()).collect()
}

fn assert_matches_ref_wallet(node: &RpcNode, server: &Node, expect_pke: bool) {
    assert_matches_ref_wallet_but(node, server, expect_pke, &[]);
}

/// [`assert_matches_ref_wallet`] after a reorg took the coinbases `orphans` out of the chain: dashd
/// keeps them in its wallet as `orphan` entries, the SPV wallet forgets them.
fn assert_matches_ref_wallet_but(
    node: &RpcNode,
    server: &Node,
    expect_pke: bool,
    orphans: &[&str],
) {
    let spv_wi = call_ok(node, "getwalletinfo", "[]");
    let ref_wi = dashd_wallet_ok(server, "spvref", "getwalletinfo", "[]");
    for k in ["balance", "unconfirmed_balance", "immature_balance", "lastprocessedblock"] {
        assert_eq!(spv_wi[k], ref_wi[k], "getwalletinfo.{k}: spv={spv_wi} ref={ref_wi}");
    }
    assert!(spv_wi.get("coinjoin_balance").is_none(), "SPV omits coinjoin_balance: {spv_wi}");
    assert!(spv_wi.get("scanning").is_none(), "SPV omits scanning: {spv_wi}");
    let ref_txcount = ref_wi["txcount"].as_u64().unwrap() - orphans.len() as u64;
    assert_eq!(spv_wi["txcount"], json!(ref_txcount), "getwalletinfo.txcount");
    assert_eq!(spv_wi["private_keys_enabled"], json!(expect_pke));

    let spv_bal = call_ok(node, "getbalances", "[]");
    let ref_bal = dashd_wallet_ok(server, "spvref", "getbalances", "[]");
    let spv_mine = spv_bal["mine"].as_object().unwrap();
    let ref_mine = ref_bal["mine"].as_object().unwrap();
    assert!(spv_mine.get("coinjoin").is_none(), "SPV omits getbalances.mine.coinjoin: {spv_bal}");
    assert_eq!(
        spv_mine.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        BTreeSet::from(["immature", "trusted", "untrusted_pending"]),
        "getbalances.mine keys"
    );
    for k in ["trusted", "untrusted_pending", "immature"] {
        assert_eq!(spv_mine[k], ref_mine[k], "getbalances.mine.{k}");
    }
    assert_eq!(spv_bal["lastprocessedblock"], ref_bal["lastprocessedblock"]);
    assert_eq!(
        call_ok(node, "getbalance", "[]"),
        dashd_wallet_ok(server, "spvref", "getbalance", "[]")
    );
    assert_eq!(
        call_ok(node, "getbalance", r#"["*", 1]"#),
        dashd_wallet_ok(server, "spvref", "getbalance", r#"["*", 1]"#)
    );

    let spv_u = call_ok(node, "listunspent", "[]");
    let ref_u = dashd_wallet_ok(server, "spvref", "listunspent", "[]");
    let map_utxos = |v: &Value| -> BTreeMap<(String, u64), Value> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|e| {
                ((e["txid"].as_str().unwrap().to_owned(), e["vout"].as_u64().unwrap()), e.clone())
            })
            .collect()
    };
    let su = map_utxos(&spv_u);
    let ru = map_utxos(&ref_u);
    assert_eq!(
        su.keys().collect::<Vec<_>>(),
        ru.keys().collect::<Vec<_>>(),
        "listunspent outpoints"
    );
    for (op, s) in &su {
        let r = &ru[op];
        for k in ["address", "scriptPubKey", "amount", "confirmations", "solvable", "safe"] {
            assert_eq!(s[k], r[k], "listunspent {op:?}.{k}: spv={s} ref={r}");
        }
        assert_eq!(s["spendable"], json!(expect_pke), "listunspent {op:?}.spendable");
    }

    let spv_lt = call_ok(node, "listtransactions", r#"["*", 1000, 0, true]"#);
    let ref_lt = dashd_wallet_ok(server, "spvref", "listtransactions", r#"["*", 1000, 0, true]"#);
    let (orphaned, ref_lt): (Vec<Value>, Vec<Value>) =
        ref_lt.as_array().unwrap().iter().cloned().partition(|e| e["category"] == "orphan");
    let (orphaned, ref_lt) = (Value::from(orphaned), Value::from(ref_lt));
    assert_eq!(txid_set(&orphaned), orphans.iter().map(|t| (*t).to_owned()).collect());
    assert_eq!(txid_set(&spv_lt), txid_set(&ref_lt), "listtransactions txid sets");
    assert_eq!(
        spv_lt.as_array().unwrap().len(),
        ref_lt.as_array().unwrap().len(),
        "listtransactions entry counts: spv={spv_lt} ref={ref_lt}"
    );
    for (s, r) in spv_lt.as_array().unwrap().iter().zip(ref_lt.as_array().unwrap()) {
        for k in [
            "txid",
            "category",
            "amount",
            "vout",
            "confirmations",
            "blockhash",
            "blockheight",
            "blockindex",
            "blocktime",
        ] {
            assert_eq!(s[k], r[k], "listtransactions.{k}: spv={s} ref={r}");
        }
        if r.get("fee").is_some() {
            assert_eq!(s["fee"], r["fee"], "listtransactions.fee: spv={s} ref={r}");
        }
        if r.get("address").is_some() {
            assert_eq!(s["address"], r["address"], "listtransactions.address");
        }
        assert!(s.get("walletconflicts").is_none(), "SPV omits walletconflicts: {s}");
    }

    for txid in txid_set(&ref_lt) {
        let p = format!("[{}, true, true]", json_str(&txid));
        let sg = call_ok(node, "gettransaction", &p);
        let rg = dashd_wallet_ok(server, "spvref", "gettransaction", &p);
        for k in [
            "amount",
            "confirmations",
            "blockhash",
            "blockheight",
            "blockindex",
            "blocktime",
            "hex",
            "lastprocessedblock",
        ] {
            assert_eq!(sg[k], rg[k], "gettransaction({txid}).{k}: spv={sg} ref={rg}");
        }
        if rg.get("fee").is_some() {
            assert_eq!(sg["fee"], rg["fee"], "gettransaction({txid}).fee");
        }
        assert_eq!(sg["decoded"], rg["decoded"], "gettransaction({txid}).decoded");
    }
}

/// End-to-end comparison of SPV read-only wallet RPCs against `dashd`'s imported descriptor wallet
/// across empty wallet, immature coinbase, mature coinbase, mempool spend, send-with-change,
/// spend-only, query_options, watch-only vs key-holding wallets, and refused arguments.
#[test]
fn spv_wallet_rpcs_match_dashd_across_lifecycle_and_watch_only() {
    let home = RetainedHome::new("spv-wallet-rpc-");
    let mut server = filter_server_with_ref_wallet(&home, 5);
    let conn = connect(&server);

    // Node 1: regtest mnemonic (keys enabled).
    let dd_keys = home.path().join("spv-keys");
    private_dir(&dd_keys);
    let net_keys = net(&dd_keys);
    std::fs::create_dir_all(&net_keys).unwrap();
    let keys_file = net_keys.join("keys");
    std::fs::write(&keys_file, format!("{MNEMONIC}\n")).unwrap();
    std::fs::set_permissions(&keys_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let node_keys =
        RpcNode::start(home.path(), &dd_keys, &["-spv", "-debug=net", "-spvwallet=keys", &conn]);

    // Node 2: watch-only account xpub (`TPUB`).
    let dd_watch = home.path().join("spv-watch");
    private_dir(&dd_watch);
    let net_watch = net(&dd_watch);
    std::fs::create_dir_all(&net_watch).unwrap();
    std::fs::write(net_watch.join("watch"), format!("{TPUB}\n")).unwrap();
    let node_watch =
        RpcNode::start(home.path(), &dd_watch, &["-spv", "-debug=net", "-spvwallet=watch", &conn]);

    wait_spv_synced(&node_keys, 5);
    wait_spv_synced(&node_watch, 5);

    // 1. Empty wallet: both SPV nodes match dashd's reference wallet.
    assert_matches_ref_wallet(&node_keys, &server, true);
    assert_matches_ref_wallet(&node_watch, &server, false);

    // 2. Immature coinbase at height 6, plus 5 blocks -> 6 confirmations (immature).
    let recv0 = derive_address(&node_keys, 0, 0);
    let change0 = derive_address(&node_keys, 1, 0);
    server.generate_to(1, &recv0);
    server.generate_to(5, NODE_ADDRESSES[0]);
    wait_spv_synced(&node_keys, 11);
    wait_spv_synced(&node_watch, 11);
    assert_matches_ref_wallet(&node_keys, &server, true);
    assert_matches_ref_wallet(&node_watch, &server, false);
    assert_eq!(call_ok(&node_keys, "listunspent", "[]"), json!([]));
    assert!(call_ok(&node_keys, "getbalances", "[]")["mine"]["immature"].as_f64().unwrap() > 0.0);

    // 3. Mature the coinbase (95 more blocks -> height 106, 101 confs).
    server.generate_to(95, NODE_ADDRESSES[0]);
    wait_spv_synced(&node_keys, 106);
    wait_spv_synced(&node_watch, 106);
    assert_matches_ref_wallet(&node_keys, &server, true);
    assert_matches_ref_wallet(&node_watch, &server, false);

    // Check listunspent amount/count/address filters against dashd.
    let filter_addr_p = format!(r#"[1, 9999999, [{}]]"#, json_str(&recv0));
    assert_eq!(call_ok(&node_keys, "listunspent", &filter_addr_p).as_array().unwrap().len(), 1);
    let filter_other_p = format!(r#"[1, 9999999, [{}]]"#, json_str(&change0));
    assert_eq!(call_ok(&node_keys, "listunspent", &filter_other_p), json!([]));
    assert_eq!(
        call_ok(&node_keys, "listunspent", r#"[1, 9999999, [], true, {"maximumCount": 1}]"#)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        call_ok(&node_keys, "listunspent", r#"[1, 9999999, [], true, {"minimumAmount": 1000000}]"#),
        json!([])
    );

    // 4. Send-with-change: spend coinbase -> 30 DASH external + change to change0 (0.001 fee).
    let cb_utxo = call_ok(&node_keys, "listunspent", "[]")[0].clone();
    let cb_txid = cb_utxo["txid"].as_str().unwrap().to_owned();
    let cb_val = cb_utxo["amount"].as_f64().unwrap();
    let send_amt = 30.0;
    let change_amt = ((cb_val - send_amt - 0.001) * 1e8).round() / 1e8;
    let raw1 = dashd_ok(
        &server,
        "createrawtransaction",
        &format!(
            r#"[[{{"txid":"{cb_txid}","vout":0}}],{{"{}":{send_amt},"{change0}":{change_amt}}}]"#,
            NODE_ADDRESSES[0]
        ),
    );
    let signed1 = dashd_ok(
        &server,
        "signrawtransactionwithkey",
        &format!("[{},[{}]]", json_str(raw1.as_str().unwrap()), json_str(&derive_wif(0, 0))),
    );
    let balances_before = call_ok(&node_keys, "getbalances", "[]");
    let utxos_before = call_ok(&node_keys, "listunspent", "[]");
    let raw1_hex = raw1.as_str().unwrap();
    let bad_sig_hex = mutate_p2pkh_sig(signed1["hex"].as_str().unwrap());
    let dup_raw = dashd_ok(
        &server,
        "createrawtransaction",
        &format!(
            r#"[[{{"txid":"{cb_txid}","vout":0}},{{"txid":"{cb_txid}","vout":0}}],{{"{}":{send_amt},"{change0}":{change_amt}}}]"#,
            NODE_ADDRESSES[0]
        ),
    );
    let dup_hex = dup_raw.as_str().unwrap();
    let over_amt = ((cb_val + 1.0) * 1e8).round() / 1e8;
    let over_raw = dashd_ok(
        &server,
        "createrawtransaction",
        &format!(r#"[[{{"txid":"{cb_txid}","vout":0}}],{{"{}":{over_amt}}}]"#, NODE_ADDRESSES[0]),
    );
    let over_signed = dashd_ok(
        &server,
        "signrawtransactionwithkey",
        &format!("[{},[{}]]", json_str(over_raw.as_str().unwrap()), json_str(&derive_wif(0, 0))),
    );
    assert_eq!(over_signed["complete"], json!(true));
    let over_hex = over_signed["hex"].as_str().unwrap();
    for (label, params) in [
        ("unsigned", format!("[{}]", json_str(raw1_hex))),
        ("unsigned maxfeerate=0", format!("[{},0]", json_str(raw1_hex))),
        ("unsigned tiny maxfeerate", format!("[{},0.00000001]", json_str(raw1_hex))),
        ("changed signature", format!("[{}]", json_str(&bad_sig_hex))),
        ("repeated input", format!("[{}]", json_str(dup_hex))),
        ("outputs exceed inputs", format!("[{}]", json_str(over_hex))),
    ] {
        assert_eq!(
            call_err(&node_keys, "sendrawtransaction", &params),
            dashd_err(&server, "sendrawtransaction", &params),
            "sendrawtransaction ({label})"
        );
    }
    assert_eq!(call_ok(&node_keys, "getbalances", "[]"), balances_before);
    assert_eq!(call_ok(&node_keys, "listunspent", "[]"), utxos_before);
    let signed1_hex = signed1["hex"].as_str().unwrap();
    let txid1 = call_ok(&node_keys, "sendrawtransaction", &format!("[{}]", json_str(signed1_hex)))
        .as_str()
        .unwrap()
        .to_owned();

    // Mempool visibility: confirmations == 0 before mining.
    wait_until("spv sees mempool send-with-change", || {
        parse_reply(&node_keys.call("gettransaction", &format!("[{}]", json_str(&txid1)))).is_ok()
    });
    wait_until("dashd mempool has txid1", || {
        dashd_ok(&server, "getrawmempool", "[]")
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t.as_str() == Some(&txid1))
    });
    let mp_gt = call_ok(&node_keys, "gettransaction", &format!("[{}]", json_str(&txid1)));
    assert_eq!(mp_gt["confirmations"], json!(0));
    assert_eq!(mp_gt["amount"], json!(-send_amt));
    assert_eq!(mp_gt["fee"], json!(-0.001));

    // While txid1 is unconfirmed: unsigned spend of the same coin is refused as mempool conflict,
    // balances and txcount stay unchanged, and resending signed1 still succeeds.
    let bal_mempool = call_ok(&node_keys, "getbalances", "[]");
    let txcount_mempool = call_ok(&node_keys, "getwalletinfo", "[]")["txcount"].clone();
    let raw1_params = format!("[{}]", json_str(raw1_hex));
    assert_eq!(
        call_err(&node_keys, "sendrawtransaction", &raw1_params),
        dashd_err(&server, "sendrawtransaction", &raw1_params),
        "unsigned spend while conflicting tx is in mempool"
    );
    assert_eq!(call_ok(&node_keys, "getbalances", "[]"), bal_mempool);
    assert_eq!(call_ok(&node_keys, "getwalletinfo", "[]")["txcount"], txcount_mempool);
    let signed1_params = format!("[{}]", json_str(signed1_hex));
    assert_eq!(
        call_ok(&node_keys, "sendrawtransaction", &signed1_params),
        dashd_ok(&server, "sendrawtransaction", &signed1_params),
        "resend of signed tx while in mempool"
    );

    // Mine send-with-change -> both nodes match dashd.
    server.generate_to(1, NODE_ADDRESSES[0]);
    wait_spv_synced(&node_keys, 107);
    wait_spv_synced(&node_watch, 107);
    assert_matches_ref_wallet(&node_keys, &server, true);
    assert_matches_ref_wallet(&node_watch, &server, false);

    // After txid1 confirms: unsigned spend answers -25 and resending signed1 answers -27, matching
    // dashd and leaving balances and txcount unchanged.
    let bal_confirmed = call_ok(&node_keys, "getbalances", "[]");
    let txcount_confirmed = call_ok(&node_keys, "getwalletinfo", "[]")["txcount"].clone();
    assert_eq!(
        call_err(&node_keys, "sendrawtransaction", &raw1_params),
        dashd_err(&server, "sendrawtransaction", &raw1_params),
        "unsigned spend after conflicting tx confirmed"
    );
    assert_eq!(
        call_err(&node_keys, "sendrawtransaction", &signed1_params),
        dashd_err(&server, "sendrawtransaction", &signed1_params),
        "resend of signed tx after confirmation"
    );
    assert_eq!(call_ok(&node_keys, "getbalances", "[]"), bal_confirmed);
    assert_eq!(call_ok(&node_keys, "getwalletinfo", "[]")["txcount"], txcount_confirmed);

    // 5. Spend-only: spend the entire change UTXO to external NODE_ADDRESSES[0] (no wallet output).
    let ch_utxo = call_ok(&node_keys, "listunspent", "[]")[0].clone();
    let ch_vout = ch_utxo["vout"].as_u64().unwrap();
    let ch_val = ch_utxo["amount"].as_f64().unwrap();
    let out_amt = ((ch_val - 0.001) * 1e8).round() / 1e8;
    let raw2 = dashd_ok(
        &server,
        "createrawtransaction",
        &format!(
            r#"[[{{"txid":"{txid1}","vout":{ch_vout}}}],{{"{}":{out_amt}}}]"#,
            NODE_ADDRESSES[0]
        ),
    );
    let signed2 = dashd_ok(
        &server,
        "signrawtransactionwithkey",
        &format!("[{},[{}]]", json_str(raw2.as_str().unwrap()), json_str(&derive_wif(1, 0))),
    );
    let txid2 = dashd_ok(
        &server,
        "sendrawtransaction",
        &format!("[{}]", json_str(signed2["hex"].as_str().unwrap())),
    )
    .as_str()
    .unwrap()
    .to_owned();
    server.generate_to(1, NODE_ADDRESSES[0]);
    wait_spv_synced(&node_keys, 108);
    wait_spv_synced(&node_watch, 108);
    assert_matches_ref_wallet(&node_keys, &server, true);
    assert_matches_ref_wallet(&node_watch, &server, false);
    assert_eq!(call_ok(&node_keys, "getbalance", "[]"), json!(0.0));
    let spend_only_gt = call_ok(&node_keys, "gettransaction", &format!("[{}]", json_str(&txid2)));
    assert_eq!(spend_only_gt["details"][0]["category"], json!("send"));

    // 6. Query options & error paths on a wallet-enabled node.
    assert_eq!(call_ok(&node_keys, "listtransactions", r#"["unknown-label"]"#), json!([]));
    assert_eq!(
        call_err(&node_keys, "listtransactions", r#"[""]"#),
        dashd_wallet_err(&server, "spvref", "listtransactions", r#"[""]"#)
    );
    assert_eq!(
        call_err(&node_keys, "listtransactions", r#"["*", -1]"#),
        dashd_wallet_err(&server, "spvref", "listtransactions", r#"["*", -1]"#)
    );
    assert_eq!(
        call_err(&node_keys, "listtransactions", r#"["*", 10, -1]"#),
        dashd_wallet_err(&server, "spvref", "listtransactions", r#"["*", 10, -1]"#)
    );

    let missing_txid = "1111111111111111111111111111111111111111111111111111111111111111";
    assert_eq!(
        call_err(&node_keys, "gettransaction", &format!("[{}]", json_str(missing_txid))),
        dashd_wallet_err(
            &server,
            "spvref",
            "gettransaction",
            &format!("[{}]", json_str(missing_txid))
        )
    );
    assert_eq!(
        call_err(&node_keys, "gettransaction", r#"["not-hex"]"#),
        dashd_wallet_err(&server, "spvref", "gettransaction", r#"["not-hex"]"#)
    );
    assert_eq!(
        call_err(&node_keys, "getbalance", r#"["other"]"#),
        dashd_wallet_err(&server, "spvref", "getbalance", r#"["other"]"#)
    );
    for (method, params, needle) in [
        ("getbalance", r#"["*", 2]"#, "minconf"),
        ("getbalance", r#"["*", -1]"#, "minconf"),
        ("getbalance", r#"["*", 0, true]"#, "addlocked"),
        ("getbalance", r#"["*", 0, false, false, true]"#, "avoid_reuse"),
        ("listunspent", r#"[1, 9999999, [], true, {"coinType": 1}]"#, "coinType"),
        (
            "listunspent",
            r#"[1, 9999999, [], true, {"include_immature_coinbase": true}]"#,
            "include_immature_coinbase",
        ),
    ] {
        let (code, msg) = call_err(&node_keys, method, params);
        assert_eq!(code, -8, "{method} {params}: {msg}");
        assert!(msg.contains(needle), "{method} {params}: {msg}");
    }

    node_watch.stop();
    node_keys.stop();
    server.stop();
}

/// Dashd-side reorgs: one removes a wallet transaction (coinbase on invalidated fork) and one
/// moves a wallet transaction to another block. Polls during each reorg to verify `getblockcount`
/// never names a new-branch block ahead of what the wallet has scanned, and checks final agreement.
#[test]
fn spv_wallet_rpcs_follow_reorg_removing_and_moving_transactions() {
    let home = RetainedHome::new("spv-wallet-reorg-");
    let mut server = filter_server_with_ref_wallet(&home, 5);
    let conn = connect(&server);

    let datadir = home.path().join("spv");
    private_dir(&datadir);
    let net_dir = net(&datadir);
    std::fs::create_dir_all(&net_dir).unwrap();
    let wallet_file = net_dir.join("keys");
    std::fs::write(&wallet_file, format!("{MNEMONIC}\n")).unwrap();
    std::fs::set_permissions(&wallet_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let node =
        RpcNode::start(home.path(), &datadir, &["-spv", "-debug=net", "-spvwallet=keys", &conn]);
    wait_spv_synced(&node, 5);

    let recv0 = derive_address(&node, 0, 0);
    let recv1 = derive_address(&node, 0, 1);
    let recv2 = derive_address(&node, 0, 2);

    // Mature one coinbase at height 6 so we have a spendable input for Reorg B.
    server.generate_to(1, &recv0);
    server.generate_to(100, NODE_ADDRESSES[0]);
    wait_spv_synced(&node, 106);

    // --- Reorg A: removes a wallet transaction (coinbase mined at height 107 to recv1) ---
    let blk107 = server.generate_to(1, &recv1)[0].clone();
    server.generate_to(2, NODE_ADDRESSES[0]);
    wait_spv_synced(&node, 109);
    let blk107_json = dashd_ok(&server, "getblock", &format!("[{},2]", json_str(&blk107)));
    let removed_txid = blk107_json["tx"][0]["txid"].as_str().unwrap().to_owned();
    assert!(
        parse_reply(&node.call("gettransaction", &format!("[{}]", json_str(&removed_txid))))
            .is_ok()
    );
    assert!(call_ok(&node, "getbalances", "[]")["mine"]["immature"].as_f64().unwrap() > 0.0);

    // Invalidate height 107 and build a longer branch without the wallet's coinbase (tip 111).
    server.invalidate(&blk107);
    let new_hashes_a = server.generate_to(5, NODE_ADDRESSES[1]);
    let new_tip_a_height = server.block_count();
    let new_tip_a_hash = server.best_hash();
    assert_eq!(new_tip_a_height, 111);
    let new_branch_a: BTreeMap<String, i64> =
        new_hashes_a.iter().enumerate().map(|(i, h)| (h.clone(), 107 + i as i64)).collect();

    // Poll during Reorg A: whenever getblockchaininfo names a new-branch block at height k,
    // the wallet must already have scanned >= k and removed the old-branch tx.
    wait_until("spv caught up after Reorg A", || {
        let bci = call_ok(&node, "getblockchaininfo", "[]");
        let best = bci["bestblockhash"].as_str().unwrap().to_owned();
        let count = bci["blocks"].as_i64().unwrap();
        let w_synced = call_ok(&node, "getspvinfo", "[]")["wallet_synced_height"].as_i64().unwrap();
        if let Some(&branch_h) = new_branch_a.get(&best) {
            assert_eq!(count, branch_h);
            assert!(
                w_synced >= branch_h,
                "getblockcount {count} (new branch {best}) led wallet_synced_height {w_synced}"
            );
            assert_eq!(
                call_err(&node, "gettransaction", &format!("[{}]", json_str(&removed_txid))).0,
                -5,
                "new-branch block {best} exposed before wallet dropped removed tx"
            );
        }
        count == new_tip_a_height && best == new_tip_a_hash && w_synced == new_tip_a_height
    });

    assert_eq!(
        call_err(&node, "gettransaction", &format!("[{}]", json_str(&removed_txid))),
        (-5, "Invalid or non-wallet transaction id".to_owned())
    );
    assert_eq!(call_ok(&node, "getbalances", "[]")["mine"]["immature"], json!(0.0));
    assert_matches_ref_wallet_but(&node, &server, true, &[&removed_txid]);

    // --- Reorg B: moves a wallet transaction to another block (height 112 -> height 113) ---
    let cb6_utxo = call_ok(&node, "listunspent", "[]")[0].clone();
    let cb6_txid = cb6_utxo["txid"].as_str().unwrap().to_owned();
    let cb6_val = cb6_utxo["amount"].as_f64().unwrap();
    let move_amt = ((cb6_val - 0.001) * 1e8).round() / 1e8;
    let raw_move = dashd_ok(
        &server,
        "createrawtransaction",
        &format!(r#"[[{{"txid":"{cb6_txid}","vout":0}}],{{"{recv2}":{move_amt}}}]"#),
    );
    let signed_move = dashd_ok(
        &server,
        "signrawtransactionwithkey",
        &format!("[{},[{}]]", json_str(raw_move.as_str().unwrap()), json_str(&derive_wif(0, 0))),
    );
    let moved_txid = dashd_ok(
        &server,
        "sendrawtransaction",
        &format!("[{}]", json_str(signed_move["hex"].as_str().unwrap())),
    )
    .as_str()
    .unwrap()
    .to_owned();

    let old_blk112 = dashd_ok(
        &server,
        "generateblock",
        &format!(r#"["{}",["{moved_txid}"]]"#, NODE_ADDRESSES[0]),
    )["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    dashd_ok(&server, "generateblock", &format!(r#"["{}",[]]"#, NODE_ADDRESSES[0]));
    wait_spv_synced(&node, 113);
    let before_move = call_ok(&node, "gettransaction", &format!("[{}]", json_str(&moved_txid)));
    assert_eq!(before_move["blockhash"], json!(old_blk112));
    assert_eq!(before_move["blockheight"], json!(112));

    // Invalidate 112; mine an empty block at 112, then mine moved_txid at 113, then 114 & 115.
    server.invalidate(&old_blk112);
    let new_blk112 =
        dashd_ok(&server, "generateblock", &format!(r#"["{}",[]]"#, NODE_ADDRESSES[1]))["hash"]
            .as_str()
            .unwrap()
            .to_owned();
    let new_blk113 = dashd_ok(
        &server,
        "generateblock",
        &format!(r#"["{}",["{moved_txid}"]]"#, NODE_ADDRESSES[1]),
    )["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let new_blk114 =
        dashd_ok(&server, "generateblock", &format!(r#"["{}",[]]"#, NODE_ADDRESSES[1]))["hash"]
            .as_str()
            .unwrap()
            .to_owned();
    let new_blk115 =
        dashd_ok(&server, "generateblock", &format!(r#"["{}",[]]"#, NODE_ADDRESSES[1]))["hash"]
            .as_str()
            .unwrap()
            .to_owned();
    let new_branch_b: BTreeMap<String, i64> = [
        (new_blk112, 112),
        (new_blk113.clone(), 113),
        (new_blk114, 114),
        (new_blk115.clone(), 115),
    ]
    .into();

    wait_until("spv caught up after Reorg B", || {
        let bci = call_ok(&node, "getblockchaininfo", "[]");
        let best = bci["bestblockhash"].as_str().unwrap().to_owned();
        let count = bci["blocks"].as_i64().unwrap();
        let w_synced = call_ok(&node, "getspvinfo", "[]")["wallet_synced_height"].as_i64().unwrap();
        if let Some(&branch_h) = new_branch_b.get(&best) {
            assert_eq!(count, branch_h);
            assert!(
                w_synced >= branch_h,
                "getblockcount {count} (new branch {best}) led wallet_synced_height {w_synced}"
            );
        }
        count == 115 && best == new_blk115 && w_synced == 115
    });

    wait_spv_tip(&node, 115, &new_blk115);
    let after_move = call_ok(&node, "gettransaction", &format!("[{}]", json_str(&moved_txid)));
    assert_eq!(after_move["blockhash"], json!(new_blk113));
    assert_eq!(after_move["blockheight"], json!(113));
    assert_eq!(after_move["confirmations"], json!(3));
    assert_matches_ref_wallet_but(&node, &server, true, &[&removed_txid]);

    node.stop();
    server.stop();
}

/// Without `-spvwallet`, all six wallet RPCs return `-18` with Core's exact message; with
/// `-disablewallet=1`, none is registered so all six return `-32601`.
#[test]
fn spv_wallet_rpcs_error_without_spvwallet_and_unregistered_with_disablewallet() {
    let methods: [(&str, &str); 6] = [
        ("getwalletinfo", "[]"),
        ("getbalance", "[]"),
        ("getbalances", "[]"),
        ("listunspent", "[]"),
        ("listtransactions", "[]"),
        (
            "gettransaction",
            r#"["1111111111111111111111111111111111111111111111111111111111111111"]"#,
        ),
    ];

    let (home, datadir) = home_and_datadir();
    let no_wallet = RpcNode::start(home.path(), &datadir, &["-spv", "-connect=0"]);
    for (method, params) in methods {
        assert_eq!(
            call_err(&no_wallet, method, params),
            (-18, NO_WALLET_MSG.to_owned()),
            "without -spvwallet: {method}"
        );
    }
    no_wallet.stop();

    let (home, datadir) = home_and_datadir();
    let disabled =
        RpcNode::start(home.path(), &datadir, &["-spv", "-disablewallet=1", "-connect=0"]);
    for (method, params) in methods {
        assert_eq!(
            call_err(&disabled, method, params).0,
            -32601,
            "with -disablewallet=1: {method}"
        );
    }
    disabled.stop();
}
