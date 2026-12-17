use super::{ClLookupError, ClVerifyError, HistoricalChainLock};
use crate::blockchain::tests::{
    HASH_7, call_method, help_reply, live_server, method_err, reply, unloaded_server,
};
use crate::protocol::{
    RPC_INTERNAL_ERROR, RPC_INVALID_ADDRESS_OR_KEY, RPC_INVALID_PARAMETER, RPC_MISC_ERROR,
    RPC_TYPE_ERROR,
};

const METHOD: &str = "getchainlockbyheight";

fn found() -> HistoricalChainLock {
    let mut signature = [0; 96];
    signature[0] = 0x8a;
    signature[95] = 0x01;
    HistoricalChainLock {
        block_hash: HASH_7.parse().unwrap(),
        signature,
        carrier_height: 309,
    }
}

/// Core's keys in its order: the request's height, the signed block, the signature's bytes and
/// the carrier's height.
#[test]
fn the_reply_has_cores_keys_in_its_order() {
    let (server, live) = live_server(3);
    live.lock().unwrap().chainlock = Some(Ok(found()));
    let got = call_method(&server, METHOD, "[308]").unwrap().write();
    let sig = format!("8a{}01", "00".repeat(94));
    let want =
        format!(r#"{{"height":308,"blockhash":"{HASH_7}","signature":"{sig}","cbtx_height":309}}"#);
    assert_eq!(got, want);
    let named = call_method(&server, METHOD, r#"{"height":308}"#).unwrap().write();
    assert_eq!(named, want);
    // `-0` is 0.
    let _ = call_method(&server, METHOD, "[-0]").unwrap();
    assert_eq!(live.lock().unwrap().calls, ["chainlock 308", "chainlock 308", "chainlock 0"]);
}

#[test]
fn lookup_failures_are_cores_errors() {
    let (server, live) = live_server(3);
    for (answer, want) in [
        (
            ClLookupError::NotFound,
            reply(RPC_INVALID_ADDRESS_OR_KEY, "Chainlock not found for height"),
        ),
        (
            ClLookupError::ChainChanged,
            reply(RPC_MISC_ERROR, "Chain changed during ChainLock lookup; retry"),
        ),
        (
            ClLookupError::Failed("Historical ChainLock block data unavailable".into()),
            reply(RPC_MISC_ERROR, "Historical ChainLock block data unavailable"),
        ),
    ] {
        live.lock().unwrap().chainlock = Some(Err(answer.clone()));
        assert_eq!(method_err(&server, METHOD, "[5]"), want, "{answer:?}");
    }
}

/// The server's arity and type checks, then `getInt<int>`, then the sign, all before the
/// chainman: a negative height is -8 even with none.
#[test]
fn argument_errors_come_before_the_chainman() {
    let (server, live) = live_server(3);
    let help = dash_rpc_spec::command(METHOD).unwrap().help;
    for params in ["[]", "[1, 2]"] {
        assert_eq!(method_err(&server, METHOD, params), (RPC_MISC_ERROR, help_reply(help)));
    }
    for (params, got) in [("[null]", "null"), (r#"["100"]"#, "string"), ("[true]", "bool")] {
        let (code, message) = method_err(&server, METHOD, params);
        assert_eq!(code, RPC_TYPE_ERROR, "{params}");
        let want = format!("JSON value of type {got} is not of expected type number");
        assert!(message.contains(&want), "{params}: {message}");
        assert!(message.contains("Position 1 (height)"), "{params}: {message}");
    }
    let not_int = reply(RPC_MISC_ERROR, "JSON integer out of range");
    for params in ["[1.5]", "[1e2]", "[2147483648]", "[-2147483649]"] {
        assert_eq!(method_err(&server, METHOD, params), not_int, "{params}");
    }
    let negative = reply(RPC_INVALID_PARAMETER, "height must be non-negative");
    assert_eq!(method_err(&server, METHOD, "[-1]"), negative);
    assert!(live.lock().unwrap().calls.is_empty(), "no lookup");

    let unloaded = unloaded_server();
    assert_eq!(method_err(&unloaded, METHOD, "[-1]"), negative);
    assert_eq!(
        method_err(&unloaded, METHOD, "[0]"),
        reply(RPC_INTERNAL_ERROR, "Node chainman not found")
    );
}

const VERIFY: &str = "verifychainlock";

fn sample_sig_hex() -> String {
    format!("8a{}01", "00".repeat(94))
}

/// Core's refusal order: bad blockHash first (before chainman), then missing chainman, then
/// null-height lookup miss or negative height (both before signature parsing), then bad
/// signature (before LLMQ context).
// Core: rpc/quorums.cpp:1220-1258
#[test]
fn verifychainlock_refusal_order() {
    let unloaded = unloaded_server();
    // 1. Bad hash comes before missing chainman and before bad signature.
    assert_eq!(
        method_err(&unloaded, VERIFY, r#"["not-a-hash", "bad-sig", -1]"#),
        reply(RPC_INVALID_PARAMETER, "blockHash must be of length 64 (not 10, for 'not-a-hash')")
    );
    let non_hex_64 = "g".repeat(64);
    assert_eq!(
        method_err(&unloaded, VERIFY, &format!(r#"["{non_hex_64}", "bad-sig"]"#)),
        reply(
            RPC_INVALID_PARAMETER,
            &format!("blockHash must be hexadecimal string (not '{non_hex_64}')")
        )
    );
    // 2. Missing chainman comes before height check and signature check.
    assert_eq!(
        method_err(&unloaded, VERIFY, &format!(r#"["{HASH_7}", "bad-sig", -1]"#)),
        reply(RPC_INTERNAL_ERROR, "Node chainman not found")
    );
    assert_eq!(
        method_err(&unloaded, VERIFY, &format!(r#"["{HASH_7}", "bad-sig"]"#)),
        reply(RPC_INTERNAL_ERROR, "Node chainman not found")
    );

    // 3. Lookup miss (null height) and negative height both come before signature read.
    let (server, live) = live_server(3);
    live.lock().unwrap().indexed = false;
    assert_eq!(
        method_err(&server, VERIFY, &format!(r#"["{HASH_7}", "bad-sig"]"#)),
        reply(RPC_INTERNAL_ERROR, "blockHash not found")
    );
    assert_eq!(
        method_err(&server, VERIFY, &format!(r#"["{HASH_7}", "bad-sig", null]"#)),
        reply(RPC_INTERNAL_ERROR, "blockHash not found")
    );
    assert_eq!(
        method_err(&server, VERIFY, &format!(r#"["{HASH_7}", "bad-sig", -1]"#)),
        reply(RPC_INVALID_PARAMETER, "Block height out of range")
    );
    live.lock().unwrap().calls.clear();

    // 4. Bad signature hex/length comes before verify_chainlock (and therefore before LLMQ check).
    live.lock().unwrap().verify_cl = Some(Err(ClVerifyError::NoLlmq));
    let bad_sig = reply(RPC_INVALID_PARAMETER, "invalid signature format");
    let short_95 = "aa".repeat(95);
    let long_97 = "aa".repeat(97);
    let odd_len = "aaa";
    let non_hex_192 = "zz".repeat(96);
    for sig in ["", odd_len, &non_hex_192, &short_95, &long_97] {
        assert_eq!(
            method_err(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", 1]"#)),
            bad_sig,
            "sig len {}",
            sig.len()
        );
    }
    assert!(live.lock().unwrap().calls.is_empty(), "verify_chainlock not called on bad hex");
}

/// With an explicit height, an unknown hash is not refused and lookup_block_index is not called;
/// block_height is Some(h) only when h <= tip, and on the null path it is the lookup's height.
// Core: rpc/quorums.cpp:1227-1242
#[test]
fn verifychainlock_passes_block_height_and_allows_unknown_hash_with_height() {
    let (server, live) = live_server(3); // tip height = 2
    let sig = sample_sig_hex();
    live.lock().unwrap().indexed = false;
    live.lock().unwrap().verify_cl = Some(Ok(true));

    // Explicit height <= tip: unknown hash allowed, block_height = Some(h).
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", 0]"#)).unwrap().write(),
        "true"
    );
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", 2]"#)).unwrap().write(),
        "true"
    );
    // Explicit height > tip: block_height = None.
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", 3]"#)).unwrap().write(),
        "true"
    );
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", 2147483647]"#))
            .unwrap()
            .write(),
        "true"
    );
    // Named arguments.
    assert_eq!(
        call_method(
            &server,
            VERIFY,
            &format!(r#"{{"blockHash":"{HASH_7}","signature":"{sig}","blockHeight":1}}"#)
        )
        .unwrap()
        .write(),
        "true"
    );
    assert_eq!(
        live.lock().unwrap().calls,
        [
            format!("verify_cl 0 {HASH_7} 8a00 Some(0)"),
            format!("verify_cl 2 {HASH_7} 8a00 Some(2)"),
            format!("verify_cl 3 {HASH_7} 8a00 None"),
            format!("verify_cl 2147483647 {HASH_7} 8a00 None"),
            format!("verify_cl 1 {HASH_7} 8a00 Some(1)"),
        ]
    );

    // Null height: lookup_block_index resolves height and passes Some(index.height).
    live.lock().unwrap().calls.clear();
    live.lock().unwrap().indexed = true;
    live.lock().unwrap().height = 17;
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}"]"#)).unwrap().write(),
        "true"
    );
    assert_eq!(
        call_method(&server, VERIFY, &format!(r#"["{HASH_7}", "{sig}", null]"#)).unwrap().write(),
        "true"
    );
    assert_eq!(
        live.lock().unwrap().calls,
        [
            format!("lookup {HASH_7}"),
            format!("verify_cl 17 {HASH_7} 8a00 Some(17)"),
            format!("lookup {HASH_7}"),
            format!("verify_cl 17 {HASH_7} 8a00 Some(17)"),
        ]
    );
}

/// Every `ClVerifyError` variant and both boolean verdicts map to Core's replies.
#[test]
fn verifychainlock_maps_verdicts_and_errors() {
    let (server, live) = live_server(3);
    let sig = sample_sig_hex();
    let params = format!(r#"["{HASH_7}", "{sig}", 1]"#);

    live.lock().unwrap().verify_cl = Some(Ok(true));
    assert_eq!(call_method(&server, VERIFY, &params).unwrap().write(), "true");
    live.lock().unwrap().verify_cl = Some(Ok(false));
    assert_eq!(call_method(&server, VERIFY, &params).unwrap().write(), "false");

    for (err, want) in [
        (ClVerifyError::BadSignature, reply(RPC_INVALID_PARAMETER, "invalid signature format")),
        (ClVerifyError::NoLlmq, reply(RPC_INTERNAL_ERROR, "Node LLMQ context not found")),
        (
            ClVerifyError::Failed("the active tip is not available".into()),
            reply(RPC_MISC_ERROR, "the active tip is not available"),
        ),
    ] {
        live.lock().unwrap().verify_cl = Some(Err(err.clone()));
        assert_eq!(method_err(&server, VERIFY, &params), want, "{err:?}");
    }
}

/// Arity and type checks from the command spec.
#[test]
fn verifychainlock_argument_errors() {
    let (server, _) = live_server(3);
    let sig = sample_sig_hex();
    let help = dash_rpc_spec::command(VERIFY).unwrap().help;
    for params in
        ["[]".to_owned(), format!(r#"["{HASH_7}"]"#), format!(r#"["{HASH_7}", "{sig}", 1, 2]"#)]
    {
        assert_eq!(method_err(&server, VERIFY, &params), (RPC_MISC_ERROR, help_reply(help)));
    }
    for params in [format!(r#"["{HASH_7}", 123]"#), format!(r#"["{HASH_7}", "{sig}", "1"]"#)] {
        let (code, _) = method_err(&server, VERIFY, &params);
        assert_eq!(code, RPC_TYPE_ERROR, "{params}");
    }
    let not_int = reply(RPC_MISC_ERROR, "JSON integer out of range");
    for params in
        [format!(r#"["{HASH_7}", "{sig}", 1.5]"#), format!(r#"["{HASH_7}", "{sig}", 2147483648]"#)]
    {
        assert_eq!(method_err(&server, VERIFY, &params), not_int, "{params}");
    }
}
