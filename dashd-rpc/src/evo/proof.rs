//! `verifyquorumproofchain` and `ProofState` JSON conversion.

use dash_evo::proof::{MAX_PROOF_BYTES, ProofState, QuorumProofChain};

use crate::UniValue;
use crate::blockchain::get_hex;
use crate::protocol::{RPC_INVALID_PARAMETER, RpcError};
use crate::request::{JsonRpcRequest, get_int_u8, get_int_u32, param, parse_hex, uint256_s};
use crate::server::{Command, RpcServer};

fn err_text(err: RpcError) -> String {
    match err {
        RpcError::Json {
            message,
            ..
        }
        | RpcError::Type(message)
        | RpcError::Runtime(message) => message,
    }
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:449-458
fn to_json(state: &ProofState) -> UniValue {
    let mut value = UniValue::new_object();
    value.push_kv_end("network", u64::from(state.network).into());
    value.push_kv_end("height", u64::from(state.height).into());
    value.push_kv_end("block_hash", get_hex(&state.block_hash).into());
    value.push_kv_end("masternode_root", get_hex(&state.masternode_root).into());
    value.push_kv_end("quorum_root", get_hex(&state.quorum_root).into());
    value
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:460-477
fn from_json(value: &UniValue) -> Result<ProofState, String> {
    let UniValue::Obj(entries) = value else {
        return Err("snapshot fields missing".into());
    };
    let field = |name: &str| entries.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    let (Some(net), Some(height), Some(block_hash), Some(masternode_root), Some(quorum_root)) = (
        field("network"),
        field("height"),
        field("block_hash"),
        field("masternode_root"),
        field("quorum_root"),
    ) else {
        return Err("snapshot fields missing".into());
    };
    let network = get_int_u8(net).map_err(err_text)?;
    let height = get_int_u32(height).map_err(err_text)?;
    let parse_hash = |v: &UniValue| -> Result<[u8; 32], String> {
        let text = v.get_str().map_err(|e| e.0)?;
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("snapshot hash encoding".into());
        }
        Ok(uint256_s(text))
    };
    Ok(ProofState {
        network,
        height,
        block_hash: parse_hash(block_hash)?,
        masternode_root: parse_hash(masternode_root)?,
        quorum_root: parse_hash(quorum_root)?,
    })
}

// Core: v24.0.7 src/rpc/quorums.cpp:1621-1632
fn parse_args(params: &UniValue) -> Result<(ProofState, &str, u32), String> {
    let trusted = from_json(param(params, 0))?;
    let text = param(params, 1).get_str().map_err(|e| e.0)?;
    let min_arg = param(params, 2);
    let minimum = if min_arg.is_null() {
        0
    } else {
        get_int_u32(min_arg).map_err(err_text)?
    };
    Ok((trusted, text, minimum))
}

// Core: v24.0.7 src/rpc/quorums.cpp:1637-1647
fn verify_chain(bytes: &[u8], trusted: &ProofState, minimum: u32) -> Result<ProofState, String> {
    let proof = QuorumProofChain::decode(bytes).map_err(|e| e.to_string())?;
    let target = proof.verify(trusted).map_err(|e| e.to_string())?;
    if target.height < minimum {
        return Err("Stale proof target".into());
    }
    Ok(target)
}

// Core: v24.0.7 src/rpc/quorums.cpp:1599-1648
fn verify_quorum_proof_chain(request: &JsonRpcRequest) -> Result<UniValue, RpcError> {
    let (trusted, text, minimum) =
        parse_args(&request.params).map_err(|msg| RpcError::new(RPC_INVALID_PARAMETER, msg))?;
    let bytes = (text.len() <= MAX_PROOF_BYTES * 2)
        .then(|| parse_hex(text))
        .flatten()
        .ok_or_else(|| RpcError::new(RPC_INVALID_PARAMETER, "Proof hex size/encoding"))?;
    let mut result = UniValue::new_object();
    match verify_chain(&bytes, &trusted, minimum) {
        Ok(target) => {
            result.push_kv_end("valid", true.into());
            result.push_kv_end("target", to_json(&target));
        }
        Err(error) => {
            result.push_kv_end("valid", false.into());
            result.push_kv_end("error", error.into());
        }
    }
    Ok(result)
}

/// Registers `verifyquorumproofchain` on `server`.
// Core: v24.0.7 src/rpc/quorums.cpp:1675
pub fn register_proof_commands(server: &RpcServer) {
    server.append_command(Command::new("verifyquorumproofchain", verify_quorum_proof_chain));
}

#[cfg(test)]
mod tests;
