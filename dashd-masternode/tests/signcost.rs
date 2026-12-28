use dash_pkc::bls::core::BlsSigValue;
use dash_pkc::bls::{BlsSchemeKind, BlsScIetf, BlsSecretKey, BlsSigId};
use std::hint::black_box;
use std::time::Instant;
fn t(name: &str, mut f: impl FnMut(u32)) {
    let mut v: Vec<u128> = (0..2000u32).map(|i| { let s = Instant::now(); f(i); s.elapsed().as_nanos() }).collect();
    v.sort_unstable();
    println!("{name:28} min {:8.1} p10 {:8.1} p50 {:8.1} us", v[0] as f64 / 1e3, v[200] as f64 / 1e3, v[1000] as f64 / 1e3);
}
#[test]
fn signcost() {
    let mut raw = [7u8; 32]; raw[0] = 1;
    let m = |i: u32| { let mut m = [9u8; 32]; m[..4].copy_from_slice(&i.to_le_bytes()); m };
    let sk = BlsSecretKey::<BlsScIetf>::from_bytes(&raw).unwrap();
    let sig = sk.sign_with(&m(1), BlsSigId::Basic);
    let bytes = sig.to_bytes();
    let value = BlsSigValue::from_canonical(&bytes, BlsSchemeKind::Basic).unwrap();
    t("secret from_bytes", |_| { black_box(BlsSecretKey::<BlsScIetf>::from_bytes(black_box(&raw)).unwrap()); });
    t("sign_with", |i| { black_box(sk.sign_with(&m(i), BlsSigId::Basic)); });
    t("signature to_bytes", |_| { black_box(black_box(&sig).to_bytes()); });
    t("value from_canonical", |_| { black_box(BlsSigValue::from_canonical(black_box(&bytes), BlsSchemeKind::Basic)); });
    t("value to_bytes", |_| { black_box(black_box(&value).to_bytes(BlsSchemeKind::Basic)); });
}
