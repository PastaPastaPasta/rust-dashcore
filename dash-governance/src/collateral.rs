//! What a mined transaction shows of being valid proposal collateral, and the answers a lookup of
//! it gives. The collateral index keeps the first; `IsCollateralValid` reads the second.
// Core: v24.1.0-rc.3 governance/collateral.h, governance/collateral.cpp (Core PR 7860)

use dash_consensus::Tx;
use dash_consensus::coins::compress::is_unspendable;

use crate::object::PROPOSAL_FEE;

const OP_RETURN: u8 = 0x6a;

/// `governance::CollateralInfo`: the parts of a mined transaction that decide whether it is valid
/// proposal collateral.
// Core: v24.1.0-rc.3 governance/collateral.h:22-32
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollateralInfo {
    pub block_hash: [u8; 32],
    /// Every output pays to P2PKH or is unspendable.
    pub outputs_standard: bool,
    /// The value burned to each `OP_RETURN <32-byte hash>` output, with that hash.
    pub burns: Vec<([u8; 32], i64)>,
}

impl CollateralInfo {
    /// `GetCollateralInfo(tx, block_hash)`.
    // Core: v24.1.0-rc.3 governance/collateral.cpp:20-34
    pub fn of(tx: &Tx, block_hash: [u8; 32]) -> Self {
        let mut info = Self {
            block_hash,
            outputs_standard: true,
            burns: Vec::new(),
        };
        for output in tx.outputs() {
            let script = output.script_pubkey().as_bytes();
            if !is_p2pkh(script) && !is_unspendable(script) {
                info.outputs_standard = false;
            }
            if let [OP_RETURN, 32, hash @ ..] = script
                && let Ok(hash) = <[u8; 32]>::try_from(hash)
            {
                info.burns.push((hash, output.value()));
            }
        }
        info
    }

    /// [`of`](Self::of) without the burns too small to pay for a proposal: what the index keeps
    /// of a transaction, or `None` when no burn is left.
    // Core: v24.1.0-rc.3 index/govcollateralindex.cpp:21-34 GetCollaterals
    pub fn indexed(tx: &Tx, block_hash: [u8; 32]) -> Option<Self> {
        let mut info = Self::of(tx, block_hash);
        info.burns.retain(|&(_, value)| value >= PROPOSAL_FEE);
        (!info.burns.is_empty()).then_some(info)
    }

    /// `BurnsAtLeast(hash, amount)`: one output burns that much to `hash`.
    // Core: v24.1.0-rc.3 governance/collateral.cpp:14-18
    pub fn burns_at_least(&self, hash: &[u8; 32], amount: i64) -> bool {
        self.burns.iter().any(|(to, value)| to == hash && *value >= amount)
    }
}

/// `CScript::IsPayToPublicKeyHash()`.
// Core: script/script.cpp:202-211
fn is_p2pkh(s: &[u8]) -> bool {
    s.len() == 25 && s[0] == 0x76 && s[1] == 0xa9 && s[2] == 0x14 && s[23] == 0x88 && s[24] == 0xac
}

/// The collateral the lookup found, and where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoundCollateral<'a> {
    pub info: &'a CollateralInfo,
    /// `ActiveChain().Height() - pindex->nHeight + 1` when its block is on the active chain,
    /// else 0.
    pub confirmations: i32,
}

/// Why a lookup gives no collateral.
// Core: v24.1.0-rc.3 governance/object.cpp:781-797 FindCollateral
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoCollateral {
    /// No collateral index runs.
    NotRunning,
    /// The index has not read every block up to the active tip.
    NotSynced,
    /// The index has no such collateral.
    Missing,
}

/// A lookup's answer.
pub type Lookup<'a> = Result<FoundCollateral<'a>, NoCollateral>;

#[cfg(test)]
mod tests {
    use dash_consensus::decode_tx;

    use super::*;

    const P2PKH: [u8; 25] = {
        let mut s = [7; 25];
        (s[0], s[1], s[2], s[23], s[24]) = (0x76, 0xa9, 0x14, 0x88, 0xac);
        s
    };

    fn burn(hash: u8) -> Vec<u8> {
        [&[OP_RETURN, 32][..], &[hash; 32]].concat()
    }

    /// A version 2 transaction with one input and `outputs`.
    fn tx(outputs: &[(i64, Vec<u8>)]) -> Tx {
        let mut raw = vec![2, 0, 0, 0, 1];
        raw.extend([9; 36]);
        raw.extend([0, 0xff, 0xff, 0xff, 0xff]);
        raw.push(u8::try_from(outputs.len()).unwrap());
        for (value, script) in outputs {
            raw.extend(value.to_le_bytes());
            raw.push(u8::try_from(script.len()).unwrap());
            raw.extend(script);
        }
        raw.extend([0; 4]);
        decode_tx(&mut raw.as_slice()).unwrap().into_value()
    }

    #[test]
    fn only_the_exact_burn_script_is_a_burn() {
        let long = [burn(1), vec![0]].concat();
        let pushdata = [&[OP_RETURN, 0x4c, 32][..], &[1; 32]].concat();
        let short = burn(1)[..33].to_vec();
        for script in [long, pushdata, short, vec![OP_RETURN], P2PKH.to_vec()] {
            let info = CollateralInfo::of(&tx(&[(PROPOSAL_FEE, script)]), [4; 32]);
            assert_eq!((info.outputs_standard, info.burns), (true, Vec::new()));
        }
        let info = CollateralInfo::of(&tx(&[(5, burn(1)), (6, burn(1)), (7, burn(2))]), [4; 32]);
        assert_eq!(info.burns, [([1; 32], 5), ([1; 32], 6), ([2; 32], 7)]);
        assert_eq!(info.block_hash, [4; 32]);
    }

    #[test]
    fn one_output_must_burn_the_amount_alone() {
        let info = CollateralInfo::of(&tx(&[(5, burn(1)), (6, burn(1)), (9, burn(2))]), [0; 32]);
        assert!(info.burns_at_least(&[1; 32], 6) && !info.burns_at_least(&[1; 32], 7));
        assert!(!info.burns_at_least(&[3; 32], 0));
    }

    #[test]
    fn an_output_neither_p2pkh_nor_unspendable_is_not_standard() {
        let p2sh = [&[0xa9, 0x14][..], &[7; 20], &[0x87]].concat();
        for (script, standard) in [
            (P2PKH.to_vec(), true),
            (vec![OP_RETURN, 0x51], true),
            (p2sh, false),
            (vec![0x51], false),
            (Vec::new(), false),
        ] {
            let info = CollateralInfo::of(&tx(&[(PROPOSAL_FEE, burn(1)), (1, script)]), [0; 32]);
            assert_eq!(info.outputs_standard, standard);
        }
    }

    #[test]
    fn the_index_keeps_only_transactions_with_a_burn_of_the_fee() {
        let kept = tx(&[(PROPOSAL_FEE - 1, burn(1)), (PROPOSAL_FEE, burn(2)), (3, vec![0x51])]);
        let info = CollateralInfo::indexed(&kept, [4; 32]).unwrap();
        assert_eq!(info.burns, [([2; 32], PROPOSAL_FEE)]);
        assert!(!info.outputs_standard);
        let two = tx(&[(PROPOSAL_FEE, burn(1)), (PROPOSAL_FEE + 1, burn(2))]);
        let burns = CollateralInfo::indexed(&two, [4; 32]).unwrap().burns;
        assert_eq!(burns, [([1; 32], PROPOSAL_FEE), ([2; 32], PROPOSAL_FEE + 1)]);
        assert_eq!(CollateralInfo::indexed(&tx(&[(PROPOSAL_FEE - 1, burn(1))]), [4; 32]), None);
        assert_eq!(CollateralInfo::indexed(&tx(&[(PROPOSAL_FEE, P2PKH.to_vec())]), [4; 32]), None);
    }
}
