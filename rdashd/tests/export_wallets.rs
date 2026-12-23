//! `rdash-wallet dump` (IM2, US-IMP-09): rdashd's wallets go back to dashd v24. Core's own
//! `dash-wallet createfromdump` makes them of the dumps, and a dashd on the same chain has their
//! addresses, coins and balances, gives the same next addresses and spends from each.
#![cfg(target_os = "linux")]

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::datadir_import::{best, call, launch, pinned, stop};
use common::*;
use serde_json::{Value, json};

/// The arguments for the process that is the tool.
const TOOL: &str = "RDASHD_TEST_WALLET_TOOL";
/// An address of none of the wallets, which one of them watches.
const WATCHED: &str = "yWziQMcwmKjRdzi7eWjwiQX8EjWcd6dSg6";
const PASSPHRASE: &str = "a wallet's passphrase";
/// Each with whether it has descriptors and whether it is encrypted.
const WALLETS: [(&str, bool, bool); 4] = [
    ("described", true, false),
    ("legacy", false, false),
    ("described-sealed", true, true),
    ("legacy-sealed", false, true),
];
const FLAGS: [&str; 4] = ["-connect=0", "-listen=0", "-keypool=5", "-fallbackfee=0.0001"];

/// The tool, where [`tool`] starts this: it reads a passphrase from its standard input.
#[test]
fn the_tool() {
    let Ok(argv) = std::env::var(TOOL) else {
        return;
    };
    let argv: Vec<String> = serde_json::from_str(&argv).unwrap();
    std::process::exit(rdash_wallet::main_with(&argv, &mut std::io::sink(), false));
}

fn with_input(mut command: Command, input: &str) -> Output {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn tool(datadir: &Path, args: &[&str], input: &str) {
    let mut argv = vec!["rdash-wallet".to_owned(), "-regtest".to_owned(), datadir_arg(datadir)];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["the_tool", "--exact", "--nocapture"]).env(TOOL, json!(argv).to_string());
    let out = with_input(command, input);
    assert_eq!((out.status.code(), stderr(&out).as_str()), (Some(0), ""), "{args:?}");
}

fn of_wallet(node: &RpcNode, wallet: &str, method: &str, params: &Value) -> Value {
    let body = json!({"method": method, "params": params, "id": 1}).to_string();
    let reply = post(node.port, &format!("/wallet/{wallet}"), Some(&cookie(&node.datadir)), &body);
    let mut reply: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(reply["error"], Value::Null, "{wallet}: {method} {params}");
    reply["result"].take()
}

fn new_address(node: &RpcNode, wallet: &str, label: &str) -> String {
    of_wallet(node, wallet, "getnewaddress", &json!([label])).as_str().unwrap().to_owned()
}

fn unlock(node: &RpcNode, wallet: &str) {
    of_wallet(node, wallet, "walletpassphrase", &json!([PASSPHRASE, 600]));
}

/// What a node says of `wallet`, whichever node it is.
fn state(node: &RpcNode, wallet: &str, addresses: &[String]) -> Value {
    let ask = |method: &str, params: Value| of_wallet(node, wallet, method, &params);
    let sorted = |mut list: Value| {
        list.as_array_mut().unwrap().sort_by_key(Value::to_string);
        list
    };
    let info = ask("getwalletinfo", json!([]));
    let of_info = ["descriptors", "txcount", "keypoolsize", "keypoolsize_hd_internal"];
    json!({
        "info": of_info.map(|field| info[field].clone()),
        "balances": ask("getbalances", json!([])),
        "coins": sorted(ask("listunspent", json!([0]))),
        "locked": sorted(ask("listlockunspent", json!([]))),
        "labels": sorted(ask("listlabels", json!([]))),
        "transactions": sorted(ask("listtransactions", json!(["*", 1000, 0, true]))),
        "addresses": addresses
            .iter()
            .map(|address| ask("getaddressinfo", json!([address])))
            .collect::<Vec<_>>(),
    })
}

#[test]
fn wallets_go_back_to_dashd_with_equal_addresses_and_balances() {
    let home = RetainedHome::new("im2-wallets-");
    let home = home.path();
    let [ours, cores] = ["ours", "cores"].map(|name| home.join(name));
    private_dir(&ours);
    private_dir(&cores);

    let node = RpcNode::start(home, &ours, &FLAGS);
    let mine = |node: &RpcNode, blocks: u32, address: &str| {
        call(node, "generatetoaddress", &json!([blocks, address]).to_string());
    };
    let mut addresses = Vec::new();
    for (wallet, descriptors, sealed) in WALLETS {
        let passphrase = if sealed {
            PASSPHRASE
        } else {
            ""
        };
        let params = json!([wallet, false, false, passphrase, false, descriptors, false]);
        call(&node, "createwallet", &params.to_string());
        if sealed {
            unlock(&node, wallet);
        }
        addresses.push(new_address(&node, wallet, "mined"));
        mine(&node, 2, addresses.last().unwrap());
    }
    // Some of the first one's are not mature at the end.
    mine(&node, 100, &addresses[0]);
    of_wallet(&node, "legacy", "importaddress", &json!([WATCHED, "seen", false]));
    for (at, (wallet, ..)) in WALLETS.into_iter().enumerate() {
        let (next, ..) = WALLETS[(at + 1) % WALLETS.len()];
        let paid = new_address(&node, next, "paid");
        of_wallet(&node, wallet, "sendtoaddress", &json!([paid, 12.5]));
        of_wallet(&node, wallet, "sendtoaddress", &json!([WATCHED, 1]));
        addresses.push(paid);
    }
    mine(&node, 1, &addresses[0]);
    addresses.push(WATCHED.to_owned());
    for (wallet, ..) in WALLETS {
        of_wallet(&node, wallet, "syncwithvalidationinterfacequeue", &json!([]));
        let coins = of_wallet(&node, wallet, "listunspent", &json!([]));
        let coin = json!([{"txid": coins[0]["txid"], "vout": coins[0]["vout"]}]);
        of_wallet(&node, wallet, "lockunspent", &json!([false, coin, true]));
    }
    let tip = best(&node);
    stop(node);

    let blocks = home.join("bootstrap.dat");
    let argv = ["rdash-wallet", "-regtest", &datadir_arg(&ours), "exportblocks"];
    let mut out = std::fs::File::create(&blocks).unwrap();
    assert_eq!(rdash_wallet::main_with(&argv.map(str::to_owned), &mut out, false), 0);
    for (wallet, _, sealed) in WALLETS {
        let name = format!("-wallet={wallet}");
        let dump = format!("-dumpfile={}", home.join(wallet).display());
        let typed = if sealed {
            format!("{PASSPHRASE}\n")
        } else {
            String::new()
        };
        tool(&ours, &[&name, &dump, "dump"], &typed);
        let cores_tool = pinned().with_file_name("dash-wallet");
        let args = ["-regtest", &datadir_arg(&cores), &name, &dump, "createfromdump"];
        let out = output(command(&cores_tool, home, &args));
        assert_eq!((out.status.code(), stderr(&out).as_str()), (Some(0), ""), "{wallet}");
    }

    let flags =
        [FLAGS.map(str::to_owned).to_vec(), vec![format!("-loadblock={}", blocks.display())]];
    let core = launch(&pinned(), home, &cores, &flags.concat(), &[]);
    wait_until("dashd has the chain", || best(&core) == tip);
    let node = RpcNode::start(home, &ours, &FLAGS);
    for (wallet, ..) in WALLETS {
        for node in [&core, &node] {
            let loaded = call(node, "loadwallet", &json!([wallet]).to_string());
            assert_eq!(loaded, json!({"name": wallet}));
        }
        let [cores, ours] = [&core, &node].map(|node| state(node, wallet, &addresses));
        assert!(ours["balances"]["mine"]["trusted"].as_f64().unwrap() > 900.0, "{wallet}");
        assert_eq!(cores, ours, "{wallet}");
    }
    for (wallet, _, sealed) in WALLETS {
        if sealed {
            unlock(&core, wallet);
            unlock(&node, wallet);
        }
        for _ in 0..3 {
            let next = [&core, &node].map(|node| new_address(node, wallet, ""));
            assert_eq!(next[0], next[1], "{wallet}");
        }
        of_wallet(&core, wallet, "sendtoaddress", &json!([WATCHED, 2]));
    }
    let paid = call(&core, "getrawmempool", "[]");
    assert_eq!(paid.as_array().unwrap().len(), WALLETS.len());
    stop(core);
    stop(node);
}
