// SPDX-License-Identifier: MIT

//! The collateral row's value, byte for byte Core's serialisation. Its key is the transaction ID.

use dash_governance::collateral::CollateralInfo;
use dash_types::codec::BaseCodec;
use dash_types::{CompactSize, Numeric as _};

use crate::IndexError;

const BURN_LEN: usize = 40;

/// `block hash ‖ bool ‖ CompactSize n ‖ n × (hash ‖ LE64 value)`.
// Core: v24.1.0-rc.3 src/governance/collateral.h:29
pub fn encode(info: &CollateralInfo) -> Vec<u8> {
    let mut value = Vec::with_capacity(34 + info.burns.len() * BURN_LEN);
    value.extend(info.block_hash);
    value.push(u8::from(info.outputs_standard));
    CompactSize::new(info.burns.len() as u64).encode(&mut value);
    for (hash, burned) in &info.burns {
        value.extend(hash);
        value.extend(burned.to_le_bytes());
    }
    value
}

/// Decodes [`encode`]'s bytes; any others are [`IndexError::Corrupt`].
pub fn decode(bytes: &[u8]) -> Result<CollateralInfo, IndexError> {
    let corrupt =
        || IndexError::Corrupt(format!("govcollateralindex value: {} bytes", bytes.len()));
    let (block_hash, rest) = bytes.split_first_chunk::<32>().ok_or_else(corrupt)?;
    let (standard, mut rest) = rest.split_first().ok_or_else(corrupt)?;
    let count = CompactSize::decode(&mut rest).map_err(|_| corrupt())?;
    let (burns, []) = rest.as_chunks::<BURN_LEN>() else {
        return Err(corrupt());
    };
    if *standard > 1 || burns.len() as u64 != count.to_base() {
        return Err(corrupt());
    }
    let burns = burns.iter().map(|burn| {
        let (hash, value) = burn.split_first_chunk::<32>().expect("40 bytes");
        (*hash, i64::from_le_bytes(value.try_into().expect("8")))
    });
    Ok(CollateralInfo {
        block_hash: *block_hash,
        outputs_standard: *standard == 1,
        burns: burns.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(burns: usize) -> CollateralInfo {
        CollateralInfo {
            block_hash: std::array::from_fn(|i| i as u8),
            outputs_standard: true,
            burns: (0..burns)
                .map(|i| ([0x40_u8.wrapping_add(i as u8); 32], 100_000_000 + i as i64))
                .collect(),
        }
    }

    #[test]
    fn the_value_is_cores_layout() {
        let want = [
            &std::array::from_fn::<u8, 32, _>(|i| i as u8)[..],
            &[1, 2],
            &[0x40; 32],
            &[0x00, 0xe1, 0xf5, 0x05, 0, 0, 0, 0],
            &[0x41; 32],
            &[0x01, 0xe1, 0xf5, 0x05, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(encode(&info(2)), want);
        assert_eq!(decode(&want), Ok(info(2)));
        let odd = CollateralInfo {
            outputs_standard: false,
            burns: vec![([1; 32], i64::MIN)],
            ..info(0)
        };
        assert_eq!(decode(&encode(&odd)), Ok(odd));
        assert_eq!(decode(&encode(&info(300))), Ok(info(300)));
    }

    #[test]
    fn any_other_value_is_corrupt() {
        let value = encode(&info(2));
        for end in 0..value.len() {
            assert!(matches!(decode(&value[..end]), Err(IndexError::Corrupt(_))), "{end}");
        }
        let mut bool2 = value.clone();
        bool2[32] = 2;
        let mut count = value.clone();
        count[33] = 3;
        for bad in [bool2, count, [&value[..], &[0]].concat()] {
            assert!(matches!(decode(&bad), Err(IndexError::Corrupt(_))));
        }
    }
}
