//! The UTXO-set hashes of Core's coin statistics (`kernel/coinstats.cpp`): the coin serialization
//! both hash (`TxOutSer`), MuHash, and `hash_serialized_3`, the SHA256d over the set in
//! coins-database order (`gettxoutsetinfo`'s default hash type).

use std::collections::BTreeMap;
use std::ops::Range;

use dash_primitives::{OutPoint, TxHash};

use super::coin::CoinRef;
use super::compress::MAX_SPECIAL_SCRIPT_LEN;
use super::muhash::MuHash3072;
use crate::hash::HashWriter;
use crate::primitives::{CoreWrite, write_compact_size};

/// Core's `TxOutSer`: the outpoint (txid, then the index as a 32-bit little-endian integer),
/// `nHeight * 2 + fCoinBase` as a 32-bit little-endian integer, then the output (`CTxOut`: the
/// 64-bit value and the script with its length).
// Core: kernel/coinstats.cpp:51 TxOutSer
pub fn tx_out_ser(outpoint: &OutPoint, coin: &CoinRef<'_>, w: &mut impl CoreWrite) {
    w.write(outpoint.txid().as_bytes());
    w.write(&outpoint.index().to_le_bytes());
    let code = coin.height().wrapping_mul(2).wrapping_add(u32::from(coin.is_coinbase()));
    w.write(&code.to_le_bytes());
    w.write(&coin.value().to_le_bytes());
    write_script(coin, w);
}

/// The coin's script as `CScript` serializes it: the expanded script with its length.
fn write_script(coin: &CoinRef<'_>, w: &mut impl CoreWrite) {
    let mut buf = [0; MAX_SPECIAL_SCRIPT_LEN];
    let script = coin.script_pubkey();
    let script = script.expand(&mut buf);
    write_compact_size(script.len() as u64, w);
    w.write(script);
}

/// [`tx_out_ser`]'s bytes.
fn tx_out_bytes(outpoint: &OutPoint, coin: &CoinRef<'_>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(96);
    tx_out_ser(outpoint, coin, &mut bytes);
    bytes
}

impl MuHash3072 {
    /// Adds a coin to the set: [`MuHash3072::insert`] of its [`tx_out_ser`] bytes, as the
    /// coinstats index does for each new spendable output.
    // Core: index/coinstatsindex.cpp:167 (CoinStatsIndex::CustomAppend)
    pub fn insert_coin(&mut self, outpoint: &OutPoint, coin: &CoinRef<'_>) {
        self.insert(&tx_out_bytes(outpoint, coin));
    }

    /// Removes a spent coin (its undo record's height and coinbase flag): [`MuHash3072::remove`]
    /// of its [`tx_out_ser`] bytes.
    // Core: index/coinstatsindex.cpp:188 (CoinStatsIndex::CustomAppend)
    pub fn remove_coin(&mut self, outpoint: &OutPoint, coin: &CoinRef<'_>) {
        self.remove(&tx_out_bytes(outpoint, coin));
    }
}

/// Core's `hash_serialized_3` over a UTXO set, fed coin by coin in the coins database's order: the
/// SHA256d of every coin's [`tx_out_ser`] bytes, a transaction's outputs by index.
///
/// Order: transactions must arrive in ascending txid byte order (Core's key order) with each
/// transaction's outputs together. Within a transaction any order gives Core's hash, as Core
/// collects the outputs of one txid in a map; a repeated index replaces the earlier output.
#[derive(Default)]
pub struct HashSerialized3 {
    writer: HashWriter,
    txid: Option<TxHash>,
    /// The outputs of `txid`: where the bytes of each index are.
    outputs: BTreeMap<u32, Range<usize>>,
    bytes: Vec<u8>,
}

impl HashSerialized3 {
    /// Adds the next coin of the set.
    ///
    /// # Panics
    ///
    /// When `outpoint`'s txid is below the previous coin's (out of the database's order).
    // Core: kernel/coinstats.cpp:116-149 ComputeUTXOStats (the cursor loop)
    pub fn push(&mut self, outpoint: &OutPoint, coin: &CoinRef<'_>) {
        if let Some(txid) = self.txid {
            // Checked before anything of this coin is written.
            assert!(
                txid.as_bytes() <= outpoint.txid().as_bytes(),
                "hash_serialized_3: transactions out of the database's order"
            );
            if txid != outpoint.txid() {
                self.apply();
            }
        }
        self.txid = Some(outpoint.txid());
        let start = self.bytes.len();
        tx_out_ser(outpoint, coin, &mut self.bytes);
        self.outputs.insert(outpoint.index(), start..self.bytes.len());
    }

    /// `ApplyHash` for the outputs collected since the previous transaction.
    // Core: kernel/coinstats.cpp:92-100 ApplyHash
    fn apply(&mut self) {
        for output in self.outputs.values() {
            self.writer.input(&self.bytes[output.clone()]);
        }
        self.outputs.clear();
        self.bytes.clear();
    }

    /// `FinalizeHash`: the SHA256d, in Core's internal byte order (RPC prints it reversed).
    // Core: kernel/coinstats.cpp:182-185 FinalizeHash
    pub fn finish(mut self) -> [u8; 32] {
        self.apply();
        self.writer.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Amount;
    use dash_primitives::TxOut;
    use dash_types::Numeric as _;

    fn outpoint(byte: u8, index: u32) -> OutPoint {
        OutPoint::new(TxHash::from_lendian([byte; 32]), index)
    }

    fn output(value: Amount, script: &[u8]) -> TxOut {
        TxOut::from_duffs(value, script.to_vec().into())
    }

    #[test]
    fn tx_out_ser_layout() {
        let out = output(5_000, &[0x51, 0x52]);
        let mut bytes = Vec::new();
        tx_out_ser(&outpoint(7, 3), &CoinRef::from_output(&out, 10, true), &mut bytes);
        let mut expected = vec![7; 32];
        expected.extend(3u32.to_le_bytes());
        expected.extend(21u32.to_le_bytes());
        expected.extend(5_000i64.to_le_bytes());
        expected.extend([2, 0x51, 0x52]);
        assert_eq!(bytes, expected);
    }

    /// Every coin's height and coinbase flag count, the outputs are hashed by index whatever order
    /// they arrive in, and a repeated index replaces the earlier output.
    // Core: test/functional/feature_utxo_set_hash.py
    #[test]
    fn hash_serialized_3_layout() {
        let (a, b, c) = (output(1, &[0x51]), output(300, &[]), output(7, &[0x6a]));
        let mut hasher = HashSerialized3::default();
        hasher.push(&outpoint(1, 200), &CoinRef::from_output(&b, 5, false));
        hasher.push(&outpoint(1, 0), &CoinRef::from_output(&c, 9, false));
        hasher.push(&outpoint(1, 0), &CoinRef::from_output(&a, 40, true));
        hasher.push(&outpoint(2, 0), &CoinRef::from_output(&c, 0, false));

        let mut w = HashWriter::new();
        for (txid, index, code, value, script) in
            [(1, 0, 81, 1, &[1, 0x51][..]), (1, 200, 10, 300, &[0]), (2, 0, 0, 7, &[1, 0x6a])]
        {
            w.input(&[txid; 32]);
            w.input(&u32::to_le_bytes(index));
            w.input(&u32::to_le_bytes(code));
            w.input(&i64::to_le_bytes(value));
            w.input(script);
        }
        assert_eq!(hasher.finish(), w.finish());
    }

    #[test]
    #[should_panic(expected = "transactions out of the database's order")]
    fn a_lower_txid_after_another_panics() {
        let out = output(1, &[0x51]);
        let coin = CoinRef::from_output(&out, 1, false);
        let mut hash = HashSerialized3::default();
        hash.push(&outpoint(2, 0), &coin);
        hash.push(&outpoint(1, 0), &coin);
    }
}
