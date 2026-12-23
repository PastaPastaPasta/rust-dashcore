//! Wallets of dashd v24 in rdashd (US-IMP-03, 04, 05 and 13): `rdash-wallet import-core` of the
//! files, and `importwallet`, `importdescriptors` and `sethdseed` of what dashd tells of them. On
//! the same chain both nodes have the same addresses, coins, balances, prepared proposals and next
//! addresses.
#![cfg(target_os = "linux")]

mod common;

use std::time::SystemTime;

use common::datadir_import::{best, call, launch, pinned, stop};
use common::wallets::*;
use common::*;
use serde_json::{Value, json};

/// Each with whether it has descriptors, whether it is encrypted and whether it is made without
/// keys.
const WALLETS: [(&str, bool, bool, bool); 6] = [
    ("described", true, false, false),
    ("legacy", false, false, false),
    ("described-sealed", true, true, false),
    ("legacy-sealed", false, true, false),
    ("one-key", true, false, true),
    ("watching", false, false, true),
];
/// The generator point's key: [`WATCHED`] is its address.
const ONE_KEY: &str = "cMahea7zqjxrtgAbB7LSGbcQUr1uX1ojuat9jZodMN87JcbXMTcA";

#[test]
fn the_tool() {
    be_the_tool();
}

fn create(node: &RpcNode, wallet: &str, no_keys: bool, blank: bool, seal: &str, desc: bool) {
    let params = json!([wallet, no_keys, blank, seal, false, desc, false]);
    call(node, "createwallet", &params.to_string());
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
}

/// The data of a proposal as `gobject prepare` takes it.
fn proposal(name: &str, now: u64) -> String {
    let data = json!({
        "type": 1,
        "name": name,
        "start_epoch": now,
        "end_epoch": now + 1_000_000,
        "payment_amount": 3.5,
        "payment_address": WATCHED,
        "url": "https://dash.org",
    });
    data.to_string().bytes().map(|byte| format!("{byte:02x}")).collect()
}

/// Both nodes say the same of `wallet`, except of its pool: the tool fills one of Core's default
/// size.
fn same(nodes: [&RpcNode; 2], wallet: &str, addresses: &[String]) -> Value {
    let [cores, ours] = nodes.map(|node| {
        let mut said = state(node, wallet, addresses);
        said["pool"].take();
        said
    });
    assert_eq!(cores, ours, "{wallet}");
    ours
}

fn same_next_addresses(nodes: [&RpcNode; 2], wallet: &str) {
    for _ in 0..3 {
        let [cores, ours] = nodes.map(|node| new_address(node, wallet, ""));
        assert_eq!(cores, ours, "{wallet}");
    }
}

#[test]
fn wallets_of_dashd_have_equal_addresses_and_balances() {
    let home = RetainedHome::new("wl3-wallets-");
    let home = home.path();
    let [ours, cores] = ["ours", "cores"].map(|name| home.join(name));
    private_dir(&ours);
    private_dir(&cores);
    // dashd warns when it loads a legacy wallet twice in a minute: their backups have one name.
    let flags = [&FLAGS[..], &["-createwalletbackups=0"]].concat();
    let flags: Vec<_> = flags.into_iter().map(str::to_owned).collect();

    let core = launch(&pinned(), home, &cores, &flags, &[]);
    let mine = |blocks: u32, address: &str| {
        call(&core, "generatetoaddress", &json!([blocks, address]).to_string());
    };
    let now = unix_time();
    let mut addresses = Vec::new();
    for (wallet, descriptors, sealed, bare) in WALLETS {
        let seal = if sealed {
            PASSPHRASE
        } else {
            ""
        };
        create(&core, wallet, wallet == "watching", bare, seal, descriptors);
        if sealed {
            unlock(&core, wallet);
        }
        if !bare {
            addresses.push(new_address(&core, wallet, "mined"));
            mine(2, addresses.last().unwrap());
        }
    }
    let descriptor = format!("pkh({ONE_KEY})");
    let info = call(&core, "getdescriptorinfo", &json!([descriptor]).to_string());
    let checksum = info["checksum"].as_str().unwrap();
    let one = json!([[{"desc": format!("{descriptor}#{checksum}"), "timestamp": 0}]]);
    let done = of_wallet(&core, "one-key", "importdescriptors", &one);
    assert_eq!(done[0]["success"], true, "{done}");
    of_wallet(&core, "watching", "importaddress", &json!([WATCHED, "seen", false]));
    of_wallet(&core, "watching", "importaddress", &json!([addresses[0], "other", false]));
    // Some of the first one's are not mature at the end.
    mine(100, &addresses[0]);
    let paying = WALLETS.iter().filter(|(.., bare)| !bare).map(|(wallet, ..)| *wallet);
    let paying: Vec<_> = paying.collect();
    for (at, wallet) in paying.iter().enumerate() {
        let paid = new_address(&core, paying[(at + 1) % paying.len()], "paid");
        of_wallet(&core, wallet, "sendtoaddress", &json!([paid, 12.5]));
        of_wallet(&core, wallet, "sendtoaddress", &json!([WATCHED, 1]));
        addresses.push(paid);
        let prepared = json!(["prepare", "0", 1, now, proposal(wallet, now)]);
        of_wallet(&core, wallet, "gobject", &prepared);
    }
    mine(1, &addresses[0]);
    addresses.push(WATCHED.to_owned());
    for (wallet, ..) in WALLETS {
        of_wallet(&core, wallet, "syncwithvalidationinterfacequeue", &json!([]));
        let coins = of_wallet(&core, wallet, "listunspent", &json!([]));
        let coin = json!([{"txid": coins[0]["txid"], "vout": coins[0]["vout"]}]);
        of_wallet(&core, wallet, "lockunspent", &json!([false, coin, true]));
    }
    let tip = best(&core);
    let dump = home.join("dump");
    of_wallet(&core, "legacy", "dumpwallet", &json!([dump]));
    let listed = of_wallet(&core, "described", "listdescriptors", &json!([true]));
    stop(core);

    for (wallet, _, sealed, _) in WALLETS {
        let file = cores.join("regtest/wallets").join(wallet).join("wallet.dat");
        let typed = if sealed {
            format!("{PASSPHRASE}\n")
        } else {
            String::new()
        };
        let name = format!("-wallet={wallet}");
        tool(&ours, &[&name, "import-core", file.to_str().unwrap()], &typed);
    }

    let blocks = format!("-loadblock={}", cores.join("regtest/blocks/blk00000.dat").display());
    let node = RpcNode::start(home, &ours, &[&FLAGS[..], &[&blocks]].concat());
    wait_until("rdashd has the chain", || best(&node) == tip);
    let core = launch(&pinned(), home, &cores, &flags, &[]);
    let nodes = [&core, &node];
    for (wallet, _, sealed, bare) in WALLETS {
        for node in nodes {
            let loaded = call(node, "loadwallet", &json!([wallet]).to_string());
            assert_eq!(loaded, json!({"name": wallet}));
        }
        let state = same(nodes, wallet, &addresses);
        assert!(!state["coins"].as_array().unwrap().is_empty(), "{wallet}");
        assert_eq!(state["locked"].as_array().unwrap().len(), 1, "{wallet}");
        if sealed {
            for node in nodes {
                unlock(node, wallet);
            }
        }
        if !bare {
            let list = json!(["list-prepared"]);
            let [cores, ours] = nodes.map(|node| of_wallet(node, wallet, "gobject", &list));
            assert_eq!(cores, ours, "{wallet}");
            assert_eq!(ours.as_array().unwrap().len(), 1, "{wallet}");
            same_next_addresses(nodes, wallet);
        }
    }

    // What dashd wrote and told of its wallets goes into new ones of both, at one time: they keep
    // when they came to know each transaction.
    let now = unix_time();
    for node in nodes {
        call(node, "setmocktime", &json!([now]).to_string());
        create(node, "dumped", false, true, "", false);
        of_wallet(node, "dumped", "importwallet", &json!([dump]));

        create(node, "listed", false, true, "", true);
        let wanted = listed["descriptors"].as_array().unwrap().iter().map(|of_core| {
            let mut wanted = json!({"timestamp": 0});
            for field in ["desc", "active", "internal", "range", "next_index"] {
                if let Some(value) = of_core.get(field) {
                    wanted[field] = value.clone();
                }
            }
            wanted
        });
        let wanted = json!([wanted.collect::<Vec<_>>()]);
        let done = of_wallet(node, "listed", "importdescriptors", &wanted);
        assert!(done.as_array().unwrap().iter().all(|one| one["success"] == true), "{done}");

        create(node, "seeded", false, true, "", false);
        of_wallet(node, "seeded", "sethdseed", &json!([true, ONE_KEY]));
    }
    for (wallet, coins) in [("dumped", true), ("listed", true), ("seeded", false)] {
        let state = same(nodes, wallet, &addresses);
        assert_eq!(!state["coins"].as_array().unwrap().is_empty(), coins, "{wallet}");
        // The new wallet of a dump has no keys but those of the dump.
        if wallet != "dumped" {
            same_next_addresses(nodes, wallet);
        }
    }
    stop(core);
    stop(node);
}
