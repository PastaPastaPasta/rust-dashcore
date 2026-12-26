//! `getnewoperatorkey` and `getoperatorkey`: the wallet's own keys for masternodes to sign with.

use std::sync::Arc;

use dash_dml::{OperatorPoint, ProTxHash};
use dashd_wallet_api::SecretBytes;

use super::{RegisterRpc, ensure_unlocked, invalid};
use crate::UniValue;
use crate::evo::bls::key_pair;
use crate::protocol::RpcError;
use crate::request::{JsonRpcRequest, get_int_i64, param};
use crate::server::{Command, RpcServer};
use crate::wallet::{locked, push_warnings, rescanning, wallet_for_request};

const PRUNED: &str = "This node is pruned, so provider transactions in pruned blocks were not scanned: a key rotated away before this wallet was restored may be issued again. Issue the key on a node with full blocks or rotate the operator key after registering.";

pub(super) fn register_commands(server: &RpcServer, ctx: &Arc<RegisterRpc>) {
    let new = Arc::clone(ctx);
    server.append_command(Command::new("getnewoperatorkey", move |request| {
        getnewoperatorkey(&new, request)
    }));
    let ctx = Arc::clone(ctx);
    server.append_command(Command::new("getoperatorkey", move |request| {
        getoperatorkey(&ctx, request)
    }));
}

// Core: rpc/evo.cpp OperatorKeyToJSON
fn operator_key(index: u32, secret: &SecretBytes) -> UniValue {
    let mut value = UniValue::new_object();
    value.push_kv_end("index", i64::from(index).into());
    let secret = secret.as_bytes().try_into().expect("a BLS secret key has 32 bytes");
    if let UniValue::Obj(pair) = key_pair(secret, false) {
        for (key, part) in pair {
            value.push_kv_end(&key, part);
        }
    }
    value
}

// Core: rpc/evo.cpp getnewoperatorkey
fn getnewoperatorkey(ctx: &RegisterRpc, request: &JsonRpcRequest) -> Result<UniValue, RpcError> {
    let wallet = wallet_for_request(&*ctx.wallet.loader, request)?;
    wallet.sync_with_chain()?;
    ensure_unlocked(&*wallet)?;
    let list = ctx.node.masternodes()?;
    let (index, secret) = locked(&*wallet, |ops| {
        // The scan may still find that the next key was used.
        if wallet.scanning().is_some() {
            return Err(rescanning());
        }
        Ok(ops.issue_operator_key(&mut |key| {
            let key = OperatorPoint::from_set_bytes_basic(key);
            list.has_operator_key_under_any_scheme(&key, &ProTxHash::default())
        })?)
    })?;
    let mut value = operator_key(index, &secret);
    if ctx.wallet.chain.have_pruned() {
        push_warnings(&mut value, vec![PRUNED.into()]);
    }
    Ok(value)
}

// Core: rpc/evo.cpp getoperatorkey
fn getoperatorkey(ctx: &RegisterRpc, request: &JsonRpcRequest) -> Result<UniValue, RpcError> {
    let wallet = wallet_for_request(&*ctx.wallet.loader, request)?;
    ensure_unlocked(&*wallet)?;
    let index = u32::try_from(get_int_i64(param(&request.params, 0))?).ok();
    let index = index.filter(|index| index >> 31 == 0);
    let index = index.ok_or_else(|| invalid("Operator key index out of range"))?;
    let secret = locked(&*wallet, |ops| Ok(ops.operator_key(index)?))?;
    Ok(operator_key(index, &secret))
}
