#[path = "../../dashd-chainstate/tests/support/signed.rs"]
mod signed;
use dash_consensus::decode_tx;
use dash_consensus::script::{DirectVerifier, InputCheck, ScriptFlags, TxSigData};
use dash_types::codec::BaseCodec;
use signed::{Unlock, spend_scripts, p2pkh, pubkey, secret};

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args[1] == "gen" {
        let _ = secret(0);
        for tag in 0..100 {
            let s = spend_scripts(vec![p2pkh(&pubkey(0))], &[Unlock::Signed], tag);
            let mut raw = Vec::new();
            BaseCodec::<std::convert::Infallible>::encode(s.tx.raw(), &mut raw);
            println!("{} {}", hex(&s.spent[0]), hex(&raw));
        }
        return;
    }
    if args[1] == "compressed" || args[1] == "uncompressed" {
        let keys: Vec<_> = (0..100u32)
            .map(|i| {
                let key = secret(i as usize);
                let hash = dash_consensus::hash::sha256d(&(i as i32).to_le_bytes());
                let sig = secp256k1::ecdsa::sign(secp256k1::Message::from_digest(hash), &key);
                let public = secp256k1::PublicKey::from_secret_key(&key);
                let public = match args[1] == "compressed" {
                    true => public.serialize().to_vec(),
                    false => public.serialize_uncompressed().to_vec(),
                };
                (public, hash, sig.serialize_der().to_vec())
            })
            .collect();
        for i in 0..args[2].parse().unwrap() {
            let (key, hash, sig) = &keys[i % 100];
            let key = dash_consensus::script::PubKeyRef::new(key).unwrap();
            assert!(dash_consensus::script::verify_lax(key, hash, sig));
        }
        return;
    }
    let text = std::fs::read_to_string(&args[1]).unwrap();
    let cases: Vec<(Vec<u8>, Vec<u8>)> = text
        .lines()
        .map(|l| l.split_once(' ').unwrap())
        .map(|(a, b)| (unhex(a), unhex(b)))
        .collect();
    let n: usize = args[2].parse().unwrap();
    for i in 0..n {
        let (script, raw) = &cases[i % cases.len()];
        let tx = decode_tx(&mut &raw[..]).unwrap();
        let data = TxSigData::new(tx.value().raw());
        InputCheck::new(&data, 0, script, ScriptFlags::MANDATORY_V24_0).unwrap().run(&DirectVerifier).unwrap();
    }
}
