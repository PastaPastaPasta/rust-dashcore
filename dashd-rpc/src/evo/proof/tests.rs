use std::fs;
use std::path::Path;
use std::sync::Arc;

use dash_evo::proof::ProofState;

use super::*;
use crate::protocol::{RPC_INVALID_PARAMETER, RPC_MISC_ERROR, RPC_TYPE_ERROR};
use crate::request::find_value;
use crate::testutil::FakeControl;

fn proof_server() -> Arc<RpcServer> {
    let server = Arc::new(RpcServer::new(Arc::new(FakeControl::default())));
    register_proof_commands(&server);
    server.start();
    server.set_warmup_finished();
    server
}

fn call(server: &RpcServer, params: UniValue) -> Result<UniValue, RpcError> {
    server.execute(&JsonRpcRequest {
        method: "verifyquorumproofchain".into(),
        params,
        ..Default::default()
    })
}

fn rpc_err(err: RpcError) -> (i32, String) {
    match err {
        RpcError::Json {
            code,
            message,
        } => (code, message),
        RpcError::Type(message) => (RPC_TYPE_ERROR, message),
        RpcError::Runtime(message) => (RPC_MISC_ERROR, message),
    }
}

fn fixture_json() -> (UniValue, UniValue, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../test-vectors/core/0364ed626ec2/test/functional/data/quorum_proof.json");
    let raw = fs::read(&path).expect("read quorum_proof.json");
    let UniValue::Obj(fields) = UniValue::read(&raw).expect("parse quorum_proof.json") else {
        panic!("expected fixture object");
    };
    let checkpoint = find_value(&fields, "checkpoint").clone();
    let target = find_value(&fields, "target").clone();
    let proof_hex = find_value(&fields, "proof_hex").get_str().expect("proof_hex").to_owned();
    (checkpoint, target, proof_hex)
}

fn obj_with_replaced(base: &UniValue, key: &str, replacement: UniValue) -> UniValue {
    let UniValue::Obj(entries) = base else {
        panic!("expected object");
    };
    UniValue::Obj(
        entries
            .iter()
            .map(|(k, v)| {
                if k == key {
                    (k.clone(), replacement.clone())
                } else {
                    (k.clone(), v.clone())
                }
            })
            .collect(),
    )
}

fn obj_without(base: &UniValue, missing: &str) -> UniValue {
    let UniValue::Obj(entries) = base else {
        panic!("expected object");
    };
    UniValue::Obj(entries.iter().filter(|(k, _)| k != missing).cloned().collect())
}

#[test]
fn to_json_of_known_state() {
    let mut block_hash = [0u8; 32];
    block_hash[0] = 0x01;
    block_hash[31] = 0xab;
    let mut masternode_root = [0u8; 32];
    masternode_root[0] = 0x23;
    let mut quorum_root = [0u8; 32];
    quorum_root[31] = 0xfe;

    let state = ProofState {
        network: 1,
        height: 1_548_500,
        block_hash,
        masternode_root,
        quorum_root,
    };
    let json = to_json(&state);
    let expected = format!(
        r#"{{"network":1,"height":1548500,"block_hash":"ab{}01","masternode_root":"{}23","quorum_root":"fe{}"}}"#,
        "00".repeat(30),
        "00".repeat(31),
        "00".repeat(31),
    );
    assert_eq!(json.write(), expected);
}

#[test]
fn from_json_accepts_valid_and_uppercase_and_first_duplicate() {
    let (checkpoint, _, _) = fixture_json();
    let parsed = from_json(&checkpoint).expect("valid checkpoint");
    assert_eq!(to_json(&parsed).write(), checkpoint.write());

    // Uppercase hex is accepted and round-trips to lowercase.
    let UniValue::Obj(entries) = &checkpoint else {
        panic!("object");
    };
    let upper = UniValue::Obj(
        entries
            .iter()
            .map(|(k, v)| match v {
                UniValue::Str(s) => (k.clone(), UniValue::Str(s.to_ascii_uppercase())),
                other => (k.clone(), other.clone()),
            })
            .collect(),
    );
    assert_eq!(from_json(&upper).expect("uppercase hex"), parsed);

    // Duplicate key takes the first entry (Core's UniValue::operator[]).
    let mut dup_entries = entries.clone();
    dup_entries.push(("network".into(), 99i64.into()));
    assert_eq!(
        from_json(&UniValue::Obj(dup_entries)).expect("duplicate key").network,
        parsed.network
    );
}

#[test]
fn from_json_rejects_non_object_and_missing_fields() {
    let (checkpoint, _, _) = fixture_json();
    for non_obj in [
        UniValue::Null,
        UniValue::new_array(),
        UniValue::Bool(true),
        UniValue::Num("0".into()),
        UniValue::Str("{}".into()),
    ] {
        assert_eq!(from_json(&non_obj).unwrap_err(), "snapshot fields missing");
    }

    for key in ["network", "height", "block_hash", "masternode_root", "quorum_root"] {
        assert_eq!(
            from_json(&obj_without(&checkpoint, key)).unwrap_err(),
            "snapshot fields missing",
            "missing {key}"
        );
    }
}

#[test]
fn from_json_rejects_bad_numbers() {
    let (checkpoint, _, _) = fixture_json();

    // Null network exists as a key, so it reaches getInt<uint8_t> type check.
    assert_eq!(
        from_json(&obj_with_replaced(&checkpoint, "network", UniValue::Null)).unwrap_err(),
        "JSON value of type null is not of expected type number"
    );
    for bad_net in ["256", "-1"] {
        assert_eq!(
            from_json(&obj_with_replaced(&checkpoint, "network", UniValue::Num(bad_net.into())))
                .unwrap_err(),
            "JSON integer out of range",
            "network {bad_net}"
        );
    }
    assert_eq!(
        from_json(&obj_with_replaced(&checkpoint, "height", UniValue::Num("4294967296".into())))
            .unwrap_err(),
        "JSON integer out of range"
    );
}

#[test]
fn from_json_rejects_bad_hashes() {
    let (checkpoint, _, _) = fixture_json();

    for key in ["block_hash", "masternode_root", "quorum_root"] {
        assert_eq!(
            from_json(&obj_with_replaced(&checkpoint, key, UniValue::Num("0".into()))).unwrap_err(),
            "JSON value of type number is not of expected type string",
            "non-string {key}"
        );
    }

    let h63 = "a".repeat(63);
    let h65 = "a".repeat(65);
    let non_hex = format!("{}zz", "a".repeat(62));
    for (label, bad) in [("63-char", h63), ("65-char", h65), ("non-hex", non_hex)] {
        assert_eq!(
            from_json(&obj_with_replaced(&checkpoint, "block_hash", bad.into())).unwrap_err(),
            "snapshot hash encoding",
            "{label}"
        );
    }
}

#[test]
fn handler_phase_one_parse_errors_and_proof_hex_encoding() {
    let server = proof_server();
    let (checkpoint, _, proof_hex) = fixture_json();

    // Missing snapshot field -> -8 with exact text.
    let err = call(
        &server,
        UniValue::Arr(vec![obj_without(&checkpoint, "quorum_root"), proof_hex.clone().into()]),
    )
    .unwrap_err();
    assert_eq!(rpc_err(err), (RPC_INVALID_PARAMETER, "snapshot fields missing".into()));

    // Null network -> -8 with type error text.
    let err = call(
        &server,
        UniValue::Arr(vec![
            obj_with_replaced(&checkpoint, "network", UniValue::Null),
            proof_hex.clone().into(),
        ]),
    )
    .unwrap_err();
    assert_eq!(
        rpc_err(err),
        (RPC_INVALID_PARAMETER, "JSON value of type null is not of expected type number".into())
    );

    // Out-of-range minimum_height -> -8 with range text.
    for bad_min in ["-1", "4294967296"] {
        let err = call(
            &server,
            UniValue::Arr(vec![
                checkpoint.clone(),
                proof_hex.clone().into(),
                UniValue::Num(bad_min.into()),
            ]),
        )
        .unwrap_err();
        assert_eq!(
            rpc_err(err),
            (RPC_INVALID_PARAMETER, "JSON integer out of range".into()),
            "minimum_height {bad_min}"
        );
    }

    // Proof hex size/encoding -> -8 for 2097154 chars, odd length, non-hex, and "".
    for (label, bad_hex) in [
        ("too-long", "00".repeat(1_048_577)),
        ("odd", "abc".into()),
        ("non-hex", "zz".into()),
        ("empty", String::new()),
    ] {
        let err =
            call(&server, UniValue::Arr(vec![checkpoint.clone(), bad_hex.into()])).unwrap_err();
        assert_eq!(
            rpc_err(err),
            (RPC_INVALID_PARAMETER, "Proof hex size/encoding".into()),
            "{label}"
        );
    }
}

#[test]
fn handler_phase_two_valid_decode_verify_and_stale() {
    let server = proof_server();
    let (checkpoint, target, proof_hex) = fixture_json();

    // Recorded proof succeeds with valid: true and exact fixture target.
    let reply = call(&server, UniValue::Arr(vec![checkpoint.clone(), proof_hex.clone().into()]))
        .expect("recorded proof succeeds");
    assert_eq!(reply.write(), format!(r#"{{"valid":true,"target":{}}}"#, target.write()));

    // Explicit null minimum_height behaves as 0.
    let reply_null_min = call(
        &server,
        UniValue::Arr(vec![checkpoint.clone(), proof_hex.clone().into(), UniValue::Null]),
    )
    .expect("null minimum_height succeeds");
    assert_eq!(reply_null_min.write(), reply.write());

    // Decode failure returns {"valid": false, "error": ...}, not an RPC error.
    let old_magic = format!("444153484e433031{}", &proof_hex[16..]);
    let decode_fail = call(&server, UniValue::Arr(vec![checkpoint.clone(), old_magic.into()]))
        .expect("no rpc err");
    assert_eq!(decode_fail.write(), r#"{"valid":false,"error":"proof version"}"#);

    // The largest proof text is decoded, not refused with -8.
    let largest =
        call(&server, UniValue::Arr(vec![checkpoint.clone(), "00".repeat(1_048_576).into()]))
            .expect("no rpc err");
    assert_eq!(largest.write(), r#"{"valid":false,"error":"proof version"}"#);

    // Verify failure returns {"valid": false, "error": ...}, not an RPC error.
    let wrong_root = obj_with_replaced(&checkpoint, "quorum_root", "01".repeat(32).into());
    let verify_fail = call(&server, UniValue::Arr(vec![wrong_root, proof_hex.clone().into()]))
        .expect("no rpc err");
    assert_eq!(verify_fail.write(), r#"{"valid":false,"error":"untrusted snapshot"}"#);

    // Stale proof target returns {"valid": false, "error": "Stale proof target"}.
    let UniValue::Obj(target_fields) = &target else {
        panic!("target object");
    };
    let target_height = find_value(target_fields, "height").get_int64().expect("target height");
    let stale = call(
        &server,
        UniValue::Arr(vec![checkpoint, proof_hex.into(), (target_height + 1).into()]),
    )
    .expect("no rpc err");
    assert_eq!(stale.write(), r#"{"valid":false,"error":"Stale proof target"}"#);
}
