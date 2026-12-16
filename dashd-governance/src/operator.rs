//! The active masternode as the governance signer reads and signs with it.

use dash_primitives::OutPoint;
use dashd_masternode::active::ActiveMasternode;

/// The governance signer's operator: who the masternode is and its basic-scheme signature. The
/// key stays behind it; neither method logs.
pub trait GovOperator: Send + Sync {
    /// `GetProTxHash()` and `GetOutPoint()` from one read: the proTxHash, `None` while the
    /// masternode is not active, and the collateral, the null outpoint until READY.
    // Core: active/masternode.h:67-68
    fn identity(&self) -> (Option<[u8; 32]>, OutPoint);

    /// `SignBasic(hash)`: the operator key's basic-scheme signature bytes, `None` for the invalid
    /// signature Core asserts against.
    // Core: active/masternode.cpp:296-302
    fn sign_basic(&self, hash: &[u8; 32]) -> Option<Vec<u8>>;
}

impl GovOperator for ActiveMasternode {
    fn identity(&self) -> (Option<[u8; 32]>, OutPoint) {
        let state = self.snapshot();
        (state.pro_tx_hash, state.outpoint())
    }

    fn sign_basic(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
        self.sign(hash, false).is_valid().then(|| ActiveMasternode::sign_basic(self, hash))
    }
}

/// An operator whose key derives from a label as `contrib/node/gs1-transcripts/capture.py` derives
/// it: `sha256(label)` as a big-endian integer modulo the BLS12-381 group order.
#[cfg(test)]
pub(crate) mod label {
    use std::sync::{Mutex, PoisonError};

    use dash_consensus::hash::sha256;
    use dash_pkc::bls::{BlsScIetf, BlsSecretKey, BlsSigId};
    use dash_primitives::{OutPoint, TxHash};
    use dash_types::Numeric as _;

    use super::GovOperator;

    const ORDER: [u8; 32] = [
        0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8,
        0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00,
        0x00, 0x01,
    ];

    /// `a - b` on big-endian 256-bit integers, `a >= b`.
    fn sub(a: &mut [u8; 32], b: &[u8; 32]) {
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let d = i16::from(a[i]) - i16::from(b[i]) - borrow;
            borrow = i16::from(d < 0);
            a[i] = (d + 256 * borrow) as u8;
        }
    }

    /// The label's secret scalar, big-endian.
    pub(crate) fn scalar(label: &str) -> [u8; 32] {
        let mut k = sha256(label.as_bytes());
        while k >= ORDER {
            sub(&mut k, &ORDER);
        }
        k
    }

    fn key(label: &str) -> BlsSecretKey<BlsScIetf> {
        BlsSecretKey::<BlsScIetf>::from_bytes(&scalar(label)).expect("a label key")
    }

    /// The null outpoint `GetOutPoint` gives until READY.
    pub(crate) fn null_outpoint() -> OutPoint {
        OutPoint::new(TxHash::from_lendian([0; 32]), u32::MAX)
    }

    /// A test operator: a settable identity, and a key that signs or, when `invalid`, yields
    /// the signature Core asserts against. It records each hash it is asked to sign.
    pub(crate) struct LabelOperator {
        key: BlsSecretKey<BlsScIetf>,
        identity: Mutex<(Option<[u8; 32]>, OutPoint)>,
        pub(crate) invalid: Mutex<bool>,
        pub(crate) signed: Mutex<Vec<[u8; 32]>>,
    }

    impl LabelOperator {
        /// The key derived from `label`.
        pub(crate) fn new(label: &str) -> Self {
            Self::with_key(key(label))
        }

        pub(crate) fn with_key(key: BlsSecretKey<BlsScIetf>) -> Self {
            Self {
                key,
                identity: Mutex::new((None, null_outpoint())),
                invalid: Mutex::new(false),
                signed: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn set_identity(&self, identity: Option<([u8; 32], OutPoint)>) {
            *self.identity.lock().unwrap_or_else(PoisonError::into_inner) = identity
                .map_or((None, null_outpoint()), |(pro_tx, outpoint)| (Some(pro_tx), outpoint));
        }

        pub(crate) fn set_invalid(&self, invalid: bool) {
            *self.invalid.lock().unwrap_or_else(PoisonError::into_inner) = invalid;
        }

        pub(crate) fn signed(&self) -> Vec<[u8; 32]> {
            self.signed.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    impl GovOperator for LabelOperator {
        fn identity(&self) -> (Option<[u8; 32]>, OutPoint) {
            *self.identity.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn sign_basic(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
            self.signed.lock().unwrap_or_else(PoisonError::into_inner).push(*hash);
            if *self.invalid.lock().unwrap_or_else(PoisonError::into_inner) {
                return None;
            }
            Some(self.key.sign_with(hash, BlsSigId::Basic).to_bytes().to_vec())
        }
    }
}
