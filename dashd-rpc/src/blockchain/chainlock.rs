//! `getchainlockbyheight` (BL-689a): a ChainLock a later coinbase on the active chain embeds,
//! read from the block files (Core's `CoinbaseChainLockReader`).

use dash_primitives::BlockHash;

use super::{NodeChain, ensure_chain, ensure_chainman, parse_hash_v};
use crate::UniValue;
use crate::descriptor::hex;
use crate::protocol::{
    RPC_INTERNAL_ERROR, RPC_INVALID_ADDRESS_OR_KEY, RPC_INVALID_PARAMETER, RPC_MISC_ERROR, RpcError,
};
use crate::request::{get_int_i32, param, parse_hex};

/// The certificate `Find(height, height)` found, as the reply prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoricalChainLock {
    /// The signed block's hash.
    pub block_hash: BlockHash,
    /// `Signed().getSig()`'s serialization under the process flag.
    pub signature: [u8; 96],
    /// The carrier's height.
    pub carrier_height: u32,
}

/// Why `getchainlockbyheight` has no certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClLookupError {
    /// `Find` completed without one.
    NotFound,
    /// The carrier left the active chain during the lookup.
    ChainChanged,
    /// What the reader or `Signed()` threw, by its `what()`.
    Failed(String),
}

/// Core's `getchainlockbyheight`: the height, which must be non-negative, before the chainman;
/// then the reader's lookup on the tip as one read.
// Core: rpc/quorums.cpp:1404-1459
pub(super) fn getchainlockbyheight(
    chain: &dyn NodeChain,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let height = get_int_i32(param(params, 0))?;
    if height < 0 {
        return Err(RpcError::new(RPC_INVALID_PARAMETER, "height must be non-negative"));
    }
    let found = ensure_chainman(chain)?.chainlock_by_height(height).map_err(|e| match e {
        ClLookupError::NotFound => {
            RpcError::new(RPC_INVALID_ADDRESS_OR_KEY, "Chainlock not found for height")
        }
        ClLookupError::ChainChanged => {
            RpcError::new(RPC_MISC_ERROR, "Chain changed during ChainLock lookup; retry")
        }
        ClLookupError::Failed(what) => RpcError::Runtime(what),
    })?;
    let mut result = UniValue::new_object();
    result.push_kv_end("height", height.into());
    result.push_kv_end("blockhash", found.block_hash.to_string().into());
    result.push_kv_end("signature", hex(&found.signature).into());
    result.push_kv_end("cbtx_height", i64::from(found.carrier_height).into());
    Ok(result)
}

/// Why `verifychainlock` gave no verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClVerifyError {
    /// `SetHexStr` failed under the block's scheme, or under both without a block.
    BadSignature,
    /// `EnsureLLMQContext` found no context.
    NoLlmq,
    /// What a read threw, by its text.
    Failed(String),
}

// Core: rpc/quorums.cpp:1207-1265
pub(super) fn verifychainlock(
    chain: &dyn NodeChain,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let block_hash: BlockHash = parse_hash_v(param(params, 0), "blockHash")?;
    let chainman = ensure_chainman(chain)?;
    let (height, block_height) = if param(params, 2).is_null() {
        let index = chainman
            .lookup_block_index(&block_hash)
            .ok_or_else(|| RpcError::new(RPC_INTERNAL_ERROR, "blockHash not found"))?;
        let height = i32::try_from(index.height)
            .map_err(|_| RpcError::new(RPC_INVALID_PARAMETER, "Block height out of range"))?;
        (height, Some(index.height))
    } else {
        let height = get_int_i32(param(params, 2))?;
        if height < 0 {
            return Err(RpcError::new(RPC_INVALID_PARAMETER, "Block height out of range"));
        }
        let tip = ensure_chain(chain)?.height();
        (height, (height <= tip).then(|| u32::try_from(height).expect("height >= 0")))
    };
    let bad_sig = || RpcError::new(RPC_INVALID_PARAMETER, "invalid signature format");
    let sig = parse_hex(param(params, 1).get_str()?)
        .and_then(|bytes| <[u8; 96]>::try_from(bytes).ok())
        .ok_or_else(bad_sig)?;
    let valid = chainman.verify_chainlock(height, &block_hash, &sig, block_height).map_err(
        |e| match e {
            ClVerifyError::BadSignature => bad_sig(),
            ClVerifyError::NoLlmq => {
                RpcError::new(RPC_INTERNAL_ERROR, "Node LLMQ context not found")
            }
            ClVerifyError::Failed(what) => RpcError::Runtime(what),
        },
    )?;
    Ok(valid.into())
}

#[cfg(test)]
mod tests;
