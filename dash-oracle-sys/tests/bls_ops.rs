//! `oracle_bls_exec`'s aggregate, PAIR, INPLACE, ISVALID and SER_HASH forms (BS11a §7).
//!
//! Expected values are group-law identities, the standard encoding of G1's generator, outcomes
//! Core's wrapper code defines, or Core's recorded reference vectors.

mod common;

use bitcoin_hashes::sha256d;
use common::hex;
use dash_oracle_sys::ffi::{
    ORACLE_BLS_FLAG_INPLACE as INPLACE, ORACLE_BLS_FLAG_LEGACY as LEGACY,
    ORACLE_BLS_FLAG_PAIR as PAIR, ORACLE_BLS_OP_AGG_PK as AGG_PK, ORACLE_BLS_OP_AGG_SIG as AGG_SIG,
    ORACLE_BLS_OP_AGG_SK as AGG_SK, ORACLE_BLS_OP_DECODE as DECODE, ORACLE_BLS_OP_DH as DH,
    ORACLE_BLS_OP_EQ as EQ, ORACLE_BLS_OP_ISVALID as ISVALID, ORACLE_BLS_OP_PUBKEY as PUBKEY,
    ORACLE_BLS_OP_SER as SER, ORACLE_BLS_OP_SER_HASH as SER_HASH, ORACLE_BLS_OP_SIGN as SIGN,
    ORACLE_BLS_OP_SK_SHARE as SK_SHARE, ORACLE_BLS_OP_SUB_SIG as SUB_SIG,
    ORACLE_BLS_OP_VERIFY as VERIFY, ORACLE_BLS_OP_VERIFY_SEC as VERIFY_SEC, ORACLE_E_ARG,
    ORACLE_OK, ORACLE_REJECT,
};
use dash_oracle_sys::{BlsKind, BlsMode, BlsRecord, ErrorKind, Oracle};

const MSG: [u8; 32] = [0x11; 32];

/// The standard compressed encoding of G1's generator.
const G1: &str = "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac58\
                  6c55e83ff97a1aeffb3af00adb22c6bb";

/// An `oracle_bls_exec` script; each op returns the index of its record.
#[derive(Default)]
struct Script {
    bytes: Vec<u8>,
    ops: usize,
}

impl Script {
    fn op(&mut self, op: u8, flags: u8, operands: &[&[u8]]) -> usize {
        self.bytes.extend([op, flags]);
        for operand in operands {
            self.bytes.extend_from_slice(operand);
        }
        self.ops += 1;
        self.ops - 1
    }

    fn eq(&mut self, a: u8, b: u8) -> usize {
        self.op(EQ, 0, &[&[a, b]])
    }

    fn decode(&mut self, flags: u8, kind: BlsKind, bytes: &[u8], dst: u8) -> usize {
        let head = [kind as u8, BlsMode::Eager as u8, bytes.len() as u8];
        self.op(DECODE, flags, &[&head, bytes, &[dst]])
    }

    /// For k = 1, 2 and 3: the key k in register k - 1, k·G1 in 3 + k and k·H(MSG) in 6 + k.
    /// Then an invalid public key in 10 and an invalid signature in 11.
    fn keys(flags: u8) -> Self {
        let mut s = Self::default();
        for k in 1..=3 {
            let mut key = [0; 32];
            key[31] = k;
            s.decode(flags, BlsKind::SecretKey, &key, k - 1);
            s.op(PUBKEY, flags, &[&[k - 1, 3 + k]]);
            // Core signs under the basic scheme alone.
            s.op(SIGN, 0, &[&[k - 1], &MSG, &[6 + k]]);
        }
        s.decode(flags, BlsKind::PublicKey, &[0; 48], 10);
        s.decode(flags, BlsKind::Signature, &[0; 96], 11);
        s
    }
}

/// The ops of [`Script::keys`], and the first of them that makes an invalid object.
const KEYS_OPS: usize = 11;
const KEYS_INVALID: usize = 9;

fn list(regs: &[u8]) -> Vec<u8> {
    [&[regs.len() as u8][..], regs].concat()
}

/// Runs a script that starts with [`Script::keys`] and checks that part's statuses.
fn run(oracle: &Oracle, script: &Script) -> Vec<BlsRecord> {
    let records = oracle.bls_exec(&script.bytes).unwrap();
    assert_eq!(records.len(), script.ops, "{}", oracle.pin());
    for (i, record) in records[..KEYS_OPS].iter().enumerate() {
        let want = [ORACLE_OK, ORACLE_REJECT][usize::from(i >= KEYS_INVALID)];
        assert_eq!(record.status, want, "{} op {i}", oracle.pin());
    }
    records
}

/// The one byte that EQ and ISVALID answer.
fn answer(record: &BlsRecord) -> u8 {
    assert_eq!((record.status, record.output.len()), (ORACLE_OK, 1), "{record:?}");
    record.output[0]
}

/// The shim refuses the script as malformed.
fn refused(oracle: &Oracle, script: &Script) {
    let err = oracle.bls_exec(&script.bytes).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument, "{}: {err:?}", oracle.pin());
}

/// A SER_HASH output's hash is sha256d of the basic encoding, whatever the scheme it serializes
/// under; `basic` is the same register's record under the basic scheme.
fn hash_matches(record: &BlsRecord, basic: &BlsRecord) -> bool {
    let hash = &record.output[record.output.len() - 32..];
    let ser = &basic.output[..basic.output.len() - 32];
    hash == sha256d::Hash::hash(ser).to_byte_array()
}

#[test]
fn validity_and_hashes() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for flags in [0, LEGACY] {
            let mut s = Script::keys(flags);
            let cases = [(4u8, true), (7, true), (10, false), (11, false)].map(|(r, valid)| {
                // GetHash() caches in the register: uncached, then cached.
                let hashes = [0; 2].map(|_| s.op(SER_HASH, flags, &[&[r]]));
                (s.op(ISVALID, flags, &[&[r]]), valid, hashes, s.op(SER_HASH, 0, &[&[r]]))
            });
            let records = run(&oracle, &s);
            let mut generator = hex(G1);
            if flags == LEGACY {
                // The legacy encoding has one flag bit, for the larger y; the generator's is the smaller.
                generator[0] &= 0x7f;
            }
            let [first, _] = cases[0].2;
            assert_eq!(records[first].output[..48], generator, "{pin}");
            // PUBKEY of the key 1: the output of an op with a destination.
            assert_eq!(records[1].output, generator, "{pin}");
            for (i, valid, [first, second], basic) in cases {
                let status = [ORACLE_REJECT, ORACLE_OK][usize::from(valid)];
                for hash in [first, second, basic] {
                    assert_eq!(records[hash].status, status, "{pin} op {hash}");
                }
                assert_eq!(answer(&records[i]), u8::from(valid), "{pin} op {i}");
                assert!(hash_matches(&records[first], &records[basic]), "{pin} op {first}");
                assert_eq!(records[first].output, records[second].output, "{pin} op {second}");
            }
        }
    }
}

#[test]
fn aggregate_spans_and_pairs() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for flags in [0, LEGACY] {
            let mut s = Script::keys(flags);
            let mut cases = Vec::new();
            for (op, one) in [(AGG_PK, 4u8), (AGG_SIG, 7)] {
                let (two, three) = (one + 1, one + 2);
                let empty = s.op(op, flags, &[&list(&[]), &[20]]);
                let single = s.op(op, flags, &[&list(&[one]), &[21]]);
                let sums = [
                    s.op(op, flags, &[&list(&[one, two]), &[22]]),
                    s.op(op, flags | PAIR, &[&list(&[one, two]), &[23]]),
                    s.op(op, flags | PAIR, &[&list(&[one, one]), &[24]]),
                ];
                let equal =
                    [(21, one), (22, three), (23, three), (24, two)].map(|(a, b)| s.eq(a, b));
                let differ = [(one, two), (21, two), (22, two), (24, one)].map(|(a, b)| s.eq(a, b));
                cases.push((empty, single, sums, equal, differ));
            }
            let records = run(&oracle, &s);
            for (empty, single, sums, equal, differ) in cases {
                // An empty span returns the wrapper `{}`, which is invalid.
                assert_eq!(records[empty].status, ORACLE_REJECT, "{pin}");
                assert_eq!(records[single].status, ORACLE_OK, "{pin}");
                for i in sums {
                    assert_eq!(records[i].status, ORACLE_OK, "{pin} op {i}");
                }
                for i in equal {
                    assert_eq!(answer(&records[i]), 1, "{pin} op {i}");
                }
                for i in differ {
                    assert_eq!(answer(&records[i]), 0, "{pin} op {i}");
                }
            }

            // Core asserts on an invalid pair operand: ORACLE_E_ARG, d left empty.
            for (op, valid, invalid) in [(AGG_PK, 4u8, 10u8), (AGG_SIG, 7, 11)] {
                for regs in [[valid, invalid], [invalid, valid]] {
                    // d holds an object before the refused op, so its emptying shows.
                    let mut s = Script::keys(flags);
                    s.op(op, flags, &[&list(&[valid]), &[30]]);
                    let i = s.op(op, flags | PAIR, &[&list(&regs), &[30]]);
                    assert_eq!(run(&oracle, &s)[i].status, ORACLE_E_ARG, "{pin}");
                    s.op(SER, flags, &[&[30]]);
                    refused(&oracle, &s);
                }
            }
            // PAIR takes exactly two registers, and only on ops 8 and 9.
            for (op, regs) in [(AGG_PK, &[4u8, 5, 4][..]), (AGG_PK, &[4]), (AGG_SK, &[0, 1])] {
                let mut s = Script::keys(flags);
                s.op(op, flags | PAIR, &[&list(regs), &[30]]);
                refused(&oracle, &s);
            }
        }
    }
}

#[test]
fn inplace_receivers() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for flags in [0, LEGACY] {
            let mut s = Script::keys(flags);
            // DHKeyExchange clears fValid and returns when an operand is invalid.
            let failed = s.op(DH, flags | INPLACE, &[&[4, 0, 10, 30]]);
            let failed_valid = s.op(ISVALID, flags, &[&[30]]);
            // With valid operands the receiver's element is replaced: 2·G.
            let dh = s.op(DH, flags | INPLACE, &[&[4, 1, 4, 31]]);
            let dh_eq = s.eq(31, 5);
            // The receiver of the failed call is no longer the key it was.
            let failed_eq = s.eq(30, 4);
            // SecretKeyShare on a used receiver gives the fresh receiver's share: at the id 2 the
            // polynomial 1 + 2x is 5.
            let mut id = [0; 32];
            id[31] = 2;
            let share = s.op(SK_SHARE, flags | INPLACE, &[&[1], &list(&[0, 1]), &id, &[32]]);
            let fresh_share = s.op(SK_SHARE, flags, &[&list(&[0, 1]), &id, &[33]]);
            let mut five = [0; 32];
            five[31] = 5;
            s.decode(flags, BlsKind::SecretKey, &five, 34);
            let share_eq = [s.eq(32, 34), s.eq(33, 34)];
            let records = run(&oracle, &s);
            assert_eq!(records[failed].status, ORACLE_REJECT, "{pin}");
            assert_eq!(answer(&records[failed_valid]), 0, "{pin}");
            assert_eq!(answer(&records[failed_eq]), 0, "{pin}");
            assert_eq!(records[dh].status, ORACLE_OK, "{pin}");
            assert_eq!(answer(&records[dh_eq]), 1, "{pin}");
            for i in [share, fresh_share] {
                assert_eq!(records[i].status, ORACLE_OK, "{pin} op {i}");
            }
            for i in share_eq {
                assert_eq!(answer(&records[i]), 1, "{pin} op {i}");
            }

            // The receiver must hold the result's kind.
            for recv in [7u8, 0] {
                let mut s = Script::keys(flags);
                s.op(DH, flags | INPLACE, &[&[recv, 0, 4, 30]]);
                refused(&oracle, &s);
            }
            // INPLACE is refused where Core has no receiver to reuse.
            let mut s = Script::keys(flags);
            s.op(AGG_PK, flags | INPLACE, &[&list(&[4, 5]), &[30]]);
            refused(&oracle, &s);
        }
    }
}

/// A receiver's cached hash does not reach the result of an op that copies it: the INPLACE
/// receiver and the PAIR form's first operand are hashed first, and the result's
/// SER_HASH still hashes its own serialization.
#[test]
fn cached_hash_does_not_carry() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for flags in [0, LEGACY] {
            let mut s = Script::keys(flags);
            let mut hashes = Vec::new();
            for r in [0u8, 4, 7] {
                s.op(SER_HASH, flags, &[&[r]]);
            }
            s.op(DH, flags | INPLACE, &[&[4, 0, 5, 30]]);
            s.op(DH, flags | INPLACE, &[&[4, 0, 10, 31]]);
            s.op(SK_SHARE, flags | INPLACE, &[&[0], &list(&[0, 1]), &[7; 32], &[32]]);
            s.op(AGG_PK, flags | PAIR, &[&list(&[4, 5]), &[33]]);
            s.op(AGG_SIG, flags | PAIR, &[&list(&[7, 8]), &[34]]);
            for r in 30..=34 {
                hashes.push((s.op(SER_HASH, flags, &[&[r]]), s.op(SER_HASH, 0, &[&[r]])));
            }
            let records = run(&oracle, &s);
            for (h, basic) in hashes {
                assert!(
                    hash_matches(&records[h], &records[basic]),
                    "{pin} op {h}: {:?}",
                    records[h]
                );
            }
        }
    }
}

/// Core signs under the basic scheme alone, so the shim refuses SIGN under the other.
#[test]
fn legacy_signing_is_refused() {
    for oracle in Oracle::all() {
        let mut s = Script::keys(0);
        s.op(SIGN, LEGACY, &[&[0], &MSG, &[30]]);
        refused(&oracle, &s);
    }
}

/// A signature verifies with its own key and message, and the sum of two with the sum of their
/// keys.
#[test]
fn signatures_verify() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        let mut s = Script::keys(0);
        s.op(AGG_PK, 0, &[&list(&[4, 5]), &[20]]);
        s.op(AGG_SIG, 0, &[&list(&[7, 8]), &[21]]);
        let cases = [
            (7u8, 4u8, MSG, ORACLE_OK),
            (21, 20, MSG, ORACLE_OK),
            (7, 5, MSG, ORACLE_REJECT),
            (21, 4, MSG, ORACLE_REJECT),
            (7, 4, [0x12; 32], ORACLE_REJECT),
        ]
        .map(|(sig, key, msg, want)| (s.op(VERIFY, 0, &[&[sig, key], &msg]), want));
        let records = run(&oracle, &s);
        for (i, want) in cases {
            assert_eq!(records[i].status, want, "{pin} op {i}");
        }
    }
}

/// A secure aggregate verifies under the scheme it was made for and not under the other one, with
/// its own message, and with all of its keys, in reverse order too. The keys, the message and the two
/// aggregates are Core's (src/test/data/bls_reference_vectors.txt, C.aggsec.legacy.3 and
/// C.aggsec.basic.3; the keys are RefKey(248) to RefKey(250) of bls_reference_tests.cpp).
#[test]
fn secure_aggregates_verify_under_their_own_scheme() {
    let keys = [
        "0148c9376da369e78003c2fb01d8272ded416a06376bc6117d2919647a36322b",
        "493eb8a71ee5d7111c8475f50547140ae8e1c3bb67baf10687388037e61cf0c2",
        "46a1744c3a203c51886ccd059ad4cdee3c7660e4db9ca1d20aaa64577843155d",
    ];
    let legacy = "87b142eb28bb97ed9839900dbcefe90a992b4cd63468dd13d3dc8bcef394f0e7\
                  7715f8da3fd62d3847ab845b2035a880193d116414b1a51a43edce8b2ccc4ee0\
                  8f4492d35e19f9c35fe76cf73598afc085e62af9a6e52927c8f4d8544f9887f4";
    let basic = "8959bdf6c216c1c50eee30aa5ccd21196c058e3e28069cc70d86f4dc1608bbf9\
                 b791db866fb23ee816acd9b8ed3d3964174a16f05c9afc9cdc51790e8bf7a4ea\
                 0b4aef4645119a041ff97fa8500d6167c0db4743aba27f454853451f7229a287";
    let hash = |i: usize| -> [u8; 32] { std::array::from_fn(|j| 0xa5 ^ (i * 31 + j * 13) as u8) };
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for (flags, other, aggregate) in [(LEGACY, 0, legacy), (0, LEGACY, basic)] {
            let mut s = Script::keys(0);
            for (r, key) in (20..).zip(keys) {
                s.decode(0, BlsKind::SecretKey, &hex(key), r);
                s.op(PUBKEY, 0, &[&[r, r + 10]]);
            }
            let decoded = s.decode(flags, BlsKind::Signature, &hex(aggregate), 40);
            let cases = [
                (flags, &[30u8, 31, 32][..], hash(3), ORACLE_OK),
                (flags, &[32, 31, 30], hash(3), ORACLE_OK),
                (other, &[30, 31, 32], hash(3), ORACLE_REJECT),
                (flags, &[30, 31, 32], hash(53), ORACLE_REJECT),
                (flags, &[30, 31], hash(3), ORACLE_REJECT),
            ]
            .map(|(scheme, regs, msg, want)| {
                (s.op(VERIFY_SEC, scheme, &[&[40], &list(regs), &msg]), want)
            });
            let records = run(&oracle, &s);
            assert_eq!(records[decoded].status, ORACLE_OK, "{pin}");
            for (i, want) in cases {
                assert_eq!(records[i].status, want, "{pin} flags {flags} op {i}");
            }
        }
    }
}

/// What the legacy scheme decodes and the basic one doesn't (Core's bls.h, BLSDecode): such an
/// object is valid under the first and is reset under the second.
#[test]
fn only_the_legacy_scheme_decodes_these_objects() {
    let mut zero_x = [0u8; 48];
    zero_x[0] = 0x80;
    let mut one_x = [0u8; 48];
    one_x[47] = 1;
    let mut signature = [0u8; 96];
    signature[47] = 1;
    let objects = [
        (BlsKind::PublicKey, &zero_x[..], 40u8),
        (BlsKind::PublicKey, &one_x, 41),
        (BlsKind::Signature, &signature, 42),
    ];
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        for (flags, status) in [(LEGACY, ORACLE_OK), (0, ORACLE_REJECT)] {
            let mut s = Script::keys(0);
            let cases = objects.map(|(kind, bytes, r)| {
                (s.decode(flags, kind, bytes, r), s.op(ISVALID, 0, &[&[r]]), bytes)
            });
            let verify = s.op(VERIFY, 0, &[&[42, 4], &MSG]);
            let records = run(&oracle, &s);
            for (decode, valid, bytes) in cases {
                assert_eq!(records[decode].status, status, "{pin} op {decode}");
                assert_eq!(answer(&records[valid]), u8::from(flags == LEGACY), "{pin} op {valid}");
                let output = if flags == LEGACY {
                    bytes.to_vec()
                } else {
                    vec![0; bytes.len()]
                };
                assert_eq!(records[decode].output, output, "{pin} op {decode}");
            }
            assert_eq!(records[verify].status, ORACLE_REJECT, "{pin}");
        }
    }
}

/// The difference of a signature and itself is the point at infinity, in a valid object.
#[test]
fn infinity_is_valid() {
    for oracle in Oracle::all() {
        let pin = oracle.pin();
        let mut s = Script::keys(0);
        let sub = s.op(SUB_SIG, 0, &[&[7, 7], &[30]]);
        let valid = s.op(ISVALID, 0, &[&[30]]);
        let records = run(&oracle, &s);
        let mut infinity = [0; 96];
        infinity[0] = 0xc0;
        assert_eq!(records[sub].status, ORACLE_OK, "{pin}");
        assert_eq!(records[sub].output, infinity, "{pin}");
        assert_eq!(answer(&records[valid]), 1, "{pin}");
    }
}

/// The ops and the flag bit that ABI 40 retired, an op no ABI had, and a null script.
#[test]
fn unknown_ops_and_flags_are_refused() {
    for oracle in Oracle::all() {
        for op in [21, 22, 23, 26, 0xff] {
            let mut s = Script::keys(0);
            s.op(op, 0, &[]);
            refused(&oracle, &s);
        }
        let mut s = Script::keys(0);
        s.op(SER, 0x02, &[&[4]]);
        refused(&oracle, &s);
        let err = oracle.bls_exec_null_script().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument, "{}: {err:?}", oracle.pin());
    }
}
