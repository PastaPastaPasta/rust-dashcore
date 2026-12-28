//! The compact signature sporks use against Core's verdicts (SP0): `tests/fixtures/dashd-v24/
//! verifymessage.txt` holds regtest dashd v24's `signmessagewithprivkey` signatures and its
//! `verifymessage` verdicts on altered ones (every header byte, high-S, bit flips;
//! `contrib/node/sp0-transcripts/verifymessage.py`). What it signed is the text dashd v24.0 made
//! of a spork; Core v24.1's `CSporkMessage` signs another hash with the same key recovery, so
//! ours must sign the same bytes and agree on every verdict.

use dash_evo::spork::{message_hash, recover_key_id, sign_compact};
use dash_params::{ChainParamsBuilder, Network, Release};
use dashd_p2p::sim::transcript::unhex;

mod common;

#[test]
fn message_signatures_match_core() {
    let p = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    let key_id = *p.spork_signers.key_ids.last().unwrap().as_bytes();
    let key = common::regtest_key();
    let (mut signed, mut verdicts, mut valid) = (0, 0, 0);
    for line in include_str!("fixtures/dashd-v24/verifymessage.txt").lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let hash = message_hash(&f[..3].concat());
        let sig = unhex(f[3]);
        match f[4] {
            "signed" => {
                assert_eq!(sign_compact(&hash, &key, true), sig, "{line}");
                signed += 1;
            }
            verdict => {
                let core = verdict == "true";
                assert_eq!(recover_key_id(&hash, &sig) == Some(key_id), core, "{line}");
                verdicts += 1;
                valid += usize::from(core);
            }
        }
    }
    assert_eq!((signed, verdicts, valid), (8, 2576, 264));
}
