//! Checks `getcanonicalmnlist` against `oracle_mnlist_canonical` (node-program O8 spec §13.4,
//! DEC-177).
//!
//! Reads samples as JSON lines on stdin, written by `contrib/node/statedigest/extract.py` from a
//! frozen copy of a StateDigest-patched node: `height`, `chain`, `chain_args` (the chainparams
//! args the node ran with, e.g. `-dip3params=…`), and the RPC's `hex` and `hash`. For each pin,
//! Core's strict canonical reader must accept `hex` and write the same bytes back, the RPC's
//! `hash` (RPC byte order) must be sha256d of `hex`, and Core's `CanonicalMNListHash`, which since
//! v24.1 covers neither the internal ids nor the registration counter, must be ours. Prints
//! one JSON line per sample and pin: `{"height", "pin", "result": "match" | "mismatch" |
//! "error", ...}`; a mismatch names the `failed` legs.

use std::io::{self, BufRead, Write};

use bitcoin_hashes::sha256d;
use dash_dml::codec::{canonical_mn_list_content_hash, decode_canonical_list};
use dash_dml::netinfo::{CoreNetInfoValidity, NetInfoConfig, NetInfoRules};
use dash_oracle_sys::{Chain, ListEncoding, Oracle};
use dash_params::{ChainParamsBuilder, Network, Release};
use serde_json::{Value, json};

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length");
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A hash as Core's `GetHex` prints it: internal byte order reversed.
fn rpc_hex(hash: &[u8; 32]) -> String {
    let mut reversed = *hash;
    reversed.reverse();
    to_hex(&reversed)
}

fn content_hash(chain: &str, canonical: &[u8]) -> Option<[u8; 32]> {
    let params = |n| ChainParamsBuilder::new(n, Release::V24_0).build().expect("chain parameters");
    let network = Network::from_network_id(chain).expect("sample chain");
    let rules =
        NetInfoRules::new(&params(network), &params(Network::Main), NetInfoConfig::default());
    let mut input = canonical;
    let list = decode_canonical_list(
        &mut input,
        &CoreNetInfoValidity {
            rules,
        },
    )
    .ok()?;
    input.is_empty().then(|| *canonical_mn_list_content_hash(&list).as_bytes())
}

fn check(oracle: &Oracle, sample: &Value) -> Value {
    let field = |name: &str| sample[name].as_str().unwrap_or_else(|| panic!("sample field {name}"));
    let args: Vec<&str> = sample["chain_args"]
        .as_array()
        .expect("chain_args")
        .iter()
        .map(|a| a.as_str().expect("chain arg"))
        .collect();
    let chain = Chain::new(field("chain"), &args);
    let hex = unhex(field("hex"));
    let list = match oracle.mnlist_canonical(&chain, ListEncoding::Canonical, &hex) {
        Ok(list) => list,
        Err(e) => return json!({"result": "error", "error": format!("{e:?}")}),
    };
    let mut failed = Vec::new();
    if list.canonical != hex {
        failed.push("reencode");
    }
    if rpc_hex(&sha256d::Hash::hash(&hex).to_byte_array()) != field("hash") {
        failed.push("sha256d");
    }
    if content_hash(field("chain"), &hex) != Some(list.hash) {
        failed.push("content_hash");
    }
    if failed.is_empty() {
        json!({"result": "match", "bytes": hex.len()})
    } else {
        json!({"result": "mismatch", "failed": failed, "oracle_hash": rpc_hex(&list.hash)})
    }
}

fn main() {
    let oracles: Vec<Oracle> = Oracle::all().collect();
    let stdout = io::stdout();
    for line in io::stdin().lock().lines() {
        let line = line.expect("stdin");
        if line.trim().is_empty() {
            continue;
        }
        let sample: Value = serde_json::from_str(&line).expect("sample JSON");
        for oracle in &oracles {
            let mut out = check(oracle, &sample);
            out["height"] = sample["height"].clone();
            out["pin"] = json!(oracle.pin().name());
            let mut lock = stdout.lock();
            writeln!(lock, "{out}").expect("stdout");
            lock.flush().expect("stdout");
        }
    }
}
