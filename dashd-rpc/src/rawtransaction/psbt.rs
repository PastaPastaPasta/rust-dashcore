//! The node's PSBT commands: `decodepsbt`, `combinepsbt`, `finalizepsbt`, `createpsbt`,
//! `converttopsbt`, `utxoupdatepsbt`, `descriptorprocesspsbt`, `joinpsbts` and `analyzepsbt`.

use std::sync::Arc;

use dash_consensus::primitives::{Transaction, TxType};
use dash_consensus::script::SIGHASH_ALL;
use dash_consensus::{CoreSerialize as _, Tx, money_range};
use dash_primitives::TxHash;

use super::{construct_transaction, parse_sighash_string, thrown};
use crate::UniValue;
use crate::commands::internal_bug;
use crate::core_write::{
    TxJsonParams, TxVerbosity, script_to_asm_str, script_to_univ, sighash_name, tx_to_univ,
};
use crate::descriptor::{KeyOrigin, SigningProvider, format_hd_keypath, hex};
use crate::indexes::TxLookup;
use crate::key_io::{Key, KeyIoParams, encode_base58_check};
use crate::mempool::MempoolView;
use crate::message::encode_base64;
use crate::mining::decode_hex_tx;
use crate::peers::amount;
use crate::protocol::{RPC_DESERIALIZATION_ERROR, RPC_INVALID_PARAMETER, RpcError};
use crate::psbt::{
    KeyPaths, PREIMAGES, ProprietaryMap, Psbt, PsbtInput, PsbtOutput, Unknown, analyze,
    with_script_sigs,
};
use crate::request::{get_array, param};
use crate::server::{Command, NodeControl, RpcServer};
use crate::sign::{self, KeyId, ScriptId};
use crate::util::{eval_descriptor, eval_descriptor_string_or_object};

/// Registers the PSBT commands on `server`.
// Core: rpc/rawtransaction.cpp:2029-2054
pub fn register_psbt_commands(
    server: &RpcServer,
    lookup: Arc<dyn TxLookup>,
    pool: Arc<dyn MempoolView>,
    tx_json: TxJsonParams,
) {
    let p = Arc::new(tx_json);
    let control = Arc::clone(server.control());
    let decode = Arc::clone(&p);
    server.append_command(Command::new("decodepsbt", move |r| {
        decodepsbt(&*control, &decode, &r.params)
    }));
    server.append_command(Command::new("combinepsbt", |r| combinepsbt(&r.params)));
    server.append_command(Command::new("finalizepsbt", |r| finalizepsbt(&r.params)));
    let create = Arc::clone(&p);
    server.append_command(Command::new("createpsbt", move |r| {
        let arg = |i| param(&r.params, i);
        let tx = construct_transaction(&create.key_io, arg(0), arg(1), arg(2))?;
        Ok(to_base64(&Psbt::new(tx)))
    }));
    server.append_command(Command::new("converttopsbt", |r| converttopsbt(&r.params)));
    let (index, pooled, update) = (Arc::clone(&lookup), Arc::clone(&pool), Arc::clone(&p));
    server.append_command(Command::new("utxoupdatepsbt", move |r| {
        utxoupdatepsbt(&*index, &|txid| pooled.transaction(txid), &update.key_io, &r.params)
    }));
    let (control, pooled) = (Arc::clone(server.control()), Arc::clone(&pool));
    server.append_command(Command::new("descriptorprocesspsbt", move |r| {
        let pooled = |txid: &TxHash| pooled.transaction(txid);
        descriptorprocesspsbt(&*control, &*lookup, &pooled, &p.key_io, &r.params)
    }));
    server.append_command(Command::new("joinpsbts", |r| joinpsbts(&r.params)));
    server.append_command(Command::new("analyzepsbt", move |r| {
        analyzepsbt(pool.bytes_per_sigop(), &r.params)
    }));
}

/// `DecodeBase64PSBT` of an argument.
pub(crate) fn decode(value: &UniValue) -> Result<Psbt, RpcError> {
    Psbt::from_base64(value.get_str()?).map_err(|error| {
        RpcError::new(RPC_DESERIALIZATION_ERROR, format!("TX decode failed {error}"))
    })
}

pub(crate) fn to_base64(psbt: &Psbt) -> UniValue {
    encode_base64(&psbt.to_bytes()).into()
}

/// The sum of `total` and `value` while both stay in the money range.
fn add_amount(total: Option<i64>, value: i64) -> Option<i64> {
    total.filter(|_| money_range(value))?.checked_add(value).filter(|&sum| money_range(sum))
}

/// Core's `decodepsbt`. The fee needs every input's UTXO and every amount in range.
// Core: rpc/rawtransaction.cpp:1298-1603
fn decodepsbt(
    control: &dyn NodeControl,
    p: &TxJsonParams,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let psbt = decode(param(params, 0))?;
    let tx_json = |tx: &Tx| {
        tx_to_univ(tx, None, false, None, TxVerbosity::Details, None, p)
            .map_err(|e| e.into_rpc_error(control))
    };

    let mut result = UniValue::new_object();
    result.push_kv_end("tx", tx_json(&psbt.tx)?);
    let mut xpubs = UniValue::new_array();
    for (origin, xpub) in psbt.xpubs() {
        let mut entry = UniValue::new_object();
        entry.push_kv_end("xpub", encode_base58_check(&xpub.0).into());
        push_origin(&mut entry, origin);
        xpubs.push_back(entry);
    }
    result.push_kv_end("global_xpubs", xpubs);
    result.push_kv_end("psbt_version", u64::from(psbt.version()).into());
    result.push_kv_end("proprietary", proprietary_json(&psbt.proprietary));
    result.push_kv_end("unknown", hex_map(&psbt.unknown));

    let mut total_in = Some(0);
    let mut inputs = UniValue::new_array();
    for (i, input) in psbt.inputs.iter().enumerate() {
        total_in = psbt.input_utxo(i).and_then(|utxo| add_amount(total_in, utxo.value()));
        inputs.push_back(input_json(input, &p.key_io, tx_json)?);
    }
    result.push_kv_end("inputs", inputs);

    let mut total_out = Some(0);
    let mut outputs = UniValue::new_array();
    for (output, txout) in psbt.outputs.iter().zip(psbt.tx.outputs()) {
        total_out = add_amount(total_out, txout.value());
        outputs.push_back(output_json(output, &p.key_io));
    }
    result.push_kv_end("outputs", outputs);
    if let (Some(total_in), Some(total_out)) = (total_in, total_out) {
        result.push_kv_end("fee", amount(total_in - total_out));
    }
    Ok(result)
}

/// An entry of `inputs`.
// Core: rpc/rawtransaction.cpp:1404-1534
fn input_json(
    input: &PsbtInput,
    p: &KeyIoParams,
    tx_json: impl Fn(&Tx) -> Result<UniValue, RpcError>,
) -> Result<UniValue, RpcError> {
    let mut entry = UniValue::new_object();
    if let Some(utxo) = &input.non_witness_utxo {
        entry.push_kv_end("non_witness_utxo", tx_json(utxo)?);
    }
    if !input.partial_sigs.is_empty() {
        let mut sigs = UniValue::new_object();
        for (pubkey, sig) in input.partial_sigs.values() {
            sigs.push_kv_end(hex(pubkey), hex(sig).into());
        }
        entry.push_kv_end("partial_signatures", sigs);
    }
    if let Some(sighash) = input.sighash_type {
        entry.push_kv_end("sighash", sighash_name(sighash as u8).unwrap_or_default().into());
    }
    push_common(&mut entry, &input.redeem_script, &input.hd_keypaths, p);
    if !input.final_script_sig.is_empty() {
        let mut script = UniValue::new_object();
        script.push_kv_end("asm", script_to_asm_str(&input.final_script_sig, true).into());
        script.push_kv_end("hex", hex(&input.final_script_sig).into());
        entry.push_kv_end("final_scriptSig", script);
    }
    for ((_, name, _), preimages) in PREIMAGES.iter().zip(&input.preimages) {
        if !preimages.is_empty() {
            entry.push_kv_end(format!("{name}_preimages"), hex_map(preimages));
        }
    }
    push_tail(&mut entry, &input.proprietary, &input.unknown);
    Ok(entry)
}

/// An entry of `outputs`.
// Core: rpc/rawtransaction.cpp:1540-1584
fn output_json(output: &PsbtOutput, p: &KeyIoParams) -> UniValue {
    let mut entry = UniValue::new_object();
    push_common(&mut entry, &output.redeem_script, &output.hd_keypaths, p);
    push_tail(&mut entry, &output.proprietary, &output.unknown);
    entry
}

fn push_common(entry: &mut UniValue, redeem_script: &[u8], paths: &KeyPaths, p: &KeyIoParams) {
    if !redeem_script.is_empty() {
        entry.push_kv_end("redeem_script", script_to_univ(redeem_script, true, false, p));
    }
    if !paths.is_empty() {
        let mut list = UniValue::new_array();
        for (pubkey, origin) in paths {
            let mut path = UniValue::new_object();
            path.push_kv_end("pubkey", hex(pubkey).into());
            push_origin(&mut path, origin);
            list.push_back(path);
        }
        entry.push_kv_end("bip32_derivs", list);
    }
}

fn push_tail(entry: &mut UniValue, proprietary: &ProprietaryMap, unknown: &Unknown) {
    if !proprietary.is_empty() {
        entry.push_kv_end("proprietary", proprietary_json(proprietary));
    }
    if !unknown.is_empty() {
        entry.push_kv_end("unknown", hex_map(unknown));
    }
}

/// `master_fingerprint` and `path` (`WriteHDKeypath`, hardened steps with `h`).
fn push_origin(entry: &mut UniValue, origin: &KeyOrigin) {
    entry.push_kv_end("master_fingerprint", hex(&origin.fingerprint).into());
    entry.push_kv_end("path", format!("m{}", format_hd_keypath(&origin.path, false)).into());
}

fn proprietary_json(entries: &ProprietaryMap) -> UniValue {
    let mut list = UniValue::new_array();
    for (key, entry) in entries {
        let mut o = UniValue::new_object();
        o.push_kv_end("identifier", hex(&entry.identifier).into());
        o.push_kv_end("subtype", entry.subtype.into());
        o.push_kv_end("key", hex(key).into());
        o.push_kv_end("value", hex(&entry.value).into());
        list.push_back(o);
    }
    list
}

fn hex_map(entries: &Unknown) -> UniValue {
    let mut o = UniValue::new_object();
    for (key, value) in entries {
        o.push_kv_end(hex(key), hex(value).into());
    }
    o
}

/// Core's `combinepsbt`: `CombinePSBTs` into the first.
// Core: rpc/rawtransaction.cpp:1605-1651
fn combinepsbt(params: &UniValue) -> Result<UniValue, RpcError> {
    let txs = get_array(param(params, 0))?;
    if txs.is_empty() {
        return Err(RpcError::new(RPC_INVALID_PARAMETER, "Parameter 'txs' cannot be empty"));
    }
    let psbts = txs.iter().map(decode).collect::<Result<Vec<_>, _>>()?;
    let mut psbts = psbts.into_iter();
    let mut merged = psbts.next().expect("not empty");
    for psbt in psbts {
        if !merged.merge(&psbt) {
            // `TransactionError::PSBT_MISMATCH`
            return Err(RpcError::new(
                RPC_INVALID_PARAMETER,
                "PSBTs not compatible (different transactions)",
            ));
        }
    }
    Ok(to_base64(&merged))
}

/// Core's `finalizepsbt`: the signed transaction when complete, unless `extract` is false.
// Core: rpc/rawtransaction.cpp:1653-1708
fn finalizepsbt(params: &UniValue) -> Result<UniValue, RpcError> {
    let mut psbt = decode(param(params, 0))?;
    let extract = match param(params, 1) {
        UniValue::Null => true,
        extract => extract.get_bool()?,
    };
    let tx = psbt.finalize_and_extract();
    let mut result = UniValue::new_object();
    match &tx {
        Some(tx) if extract => result.push_kv_end("hex", hex(&tx.core_serialize()).into()),
        _ => result.push_kv_end("psbt", to_base64(&psbt)),
    }
    result.push_kv_end("complete", tx.is_some().into());
    Ok(result)
}

/// Core's `converttopsbt`: the transaction without its scriptSigs, which `permitsigdata` must
/// allow it to drop.
// Core: rpc/rawtransaction.cpp:1746-1799
fn converttopsbt(params: &UniValue) -> Result<UniValue, RpcError> {
    let permit = match param(params, 1) {
        UniValue::Null => false,
        permit => permit.get_bool()?,
    };
    let tx = decode_hex_tx(param(params, 0).get_str()?)
        .ok_or_else(|| RpcError::new(RPC_DESERIALIZATION_ERROR, "TX decode failed"))?;
    let signed = tx.inputs().iter().any(|txin| !txin.script_sig().as_bytes().is_empty());
    if signed && !permit {
        return Err(RpcError::new(RPC_DESERIALIZATION_ERROR, "Inputs must not have scriptSigs"));
    }
    Ok(to_base64(&Psbt::new(with_script_sigs(tx.raw(), |_| Vec::new()))))
}

/// `HidingSigningProvider` over what descriptors expand to.
#[derive(Clone, Copy)]
struct Hiding<'a> {
    provider: &'a SigningProvider,
    hide_secret: bool,
    hide_origin: bool,
}

impl sign::SigningProvider for Hiding<'_> {
    fn get_key(&self, id: &KeyId) -> Option<&Key> {
        self.provider.secret(id).filter(|_| !self.hide_secret)
    }

    fn get_cscript(&self, id: &ScriptId) -> Option<&[u8]> {
        self.provider.get_cscript(id)
    }

    fn get_pubkey(&self, id: &KeyId) -> Option<Vec<u8>> {
        self.provider.get_pubkey(id)
    }

    fn get_key_origin(&self, id: &KeyId) -> Option<&KeyOrigin> {
        self.provider.get_key_origin(id).filter(|_| !self.hide_origin)
    }
}

/// `ProcessPSBT`: `psbt` with the previous transactions the node has and what `known` has for its
/// inputs, signatures included, and outputs.
// Core: v24.1 rpc/rawtransaction.cpp ProcessPSBT
fn process_psbt(
    lookup: &dyn TxLookup,
    pooled: &dyn Fn(&TxHash) -> Option<Arc<Tx>>,
    psbt: &UniValue,
    known: Hiding<'_>,
    hash_type: i32,
    finalize: bool,
) -> Result<Psbt, RpcError> {
    let mut psbt = decode(psbt)?;
    lookup.txindex_ready();
    for (input, txin) in psbt.inputs.iter_mut().zip(psbt.tx.inputs()) {
        if input.non_witness_utxo.is_some() {
            continue;
        }
        // The txindex goes first: the mempool may hold another instance of an asset unlock.
        let txid = txin.prevout().txid();
        input.non_witness_utxo = match lookup.try_find_tx(&txid).map_err(thrown)? {
            Some((tx, _)) => Some(Arc::new(Tx::new((*tx).clone()))),
            None => pooled(&txid),
        };
    }
    for i in 0..psbt.inputs.len() {
        if !psbt.inputs[i].is_signed() {
            psbt.sign_input(&known, i, Some(hash_type), finalize);
        }
    }
    let public = Hiding {
        hide_secret: true,
        ..known
    };
    for i in 0..psbt.outputs.len() {
        psbt.update_output(&public, i);
    }
    Ok(psbt)
}

/// Core's `utxoupdatepsbt`: `ProcessPSBT` with what the descriptors expand to. Their secrets
/// stay out of it.
// Core: v24.1 rpc/rawtransaction.cpp utxoupdatepsbt
fn utxoupdatepsbt(
    lookup: &dyn TxLookup,
    pooled: &dyn Fn(&TxHash) -> Option<Arc<Tx>>,
    p: &KeyIoParams,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let mut provider = SigningProvider::default();
    let descriptors = param(params, 1);
    if !descriptors.is_null() {
        for descriptor in get_array(descriptors)? {
            eval_descriptor_string_or_object(descriptor, &mut provider, p)?;
        }
    }
    let known = Hiding {
        provider: &provider,
        hide_secret: true,
        hide_origin: false,
    };
    let psbt = process_psbt(lookup, pooled, param(params, 0), known, SIGHASH_ALL, false)?;
    Ok(to_base64(&psbt))
}

/// Core's `descriptorprocesspsbt`: [`utxoupdatepsbt`], signing with the descriptors' secrets.
// Core: v24.1 rpc/rawtransaction.cpp descriptorprocesspsbt
fn descriptorprocesspsbt(
    control: &dyn NodeControl,
    lookup: &dyn TxLookup,
    pooled: &dyn Fn(&TxHash) -> Option<Arc<Tx>>,
    p: &KeyIoParams,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let flag = |i| match param(params, i) {
        UniValue::Null => Ok(true),
        given => given.get_bool(),
    };
    let mut provider = SigningProvider::default();
    for descriptor in get_array(param(params, 1))? {
        eval_descriptor(descriptor, &mut provider, p, true)?;
    }
    let hash_type = parse_sighash_string(param(params, 2))?;
    let bip32derivs = flag(3)?;
    let finalize = flag(4)?;
    let known = Hiding {
        provider: &provider,
        hide_secret: false,
        hide_origin: !bip32derivs,
    };
    let mut psbt = process_psbt(lookup, pooled, param(params, 0), known, hash_type, finalize)?;
    let complete = psbt.inputs.iter().all(PsbtInput::is_signed);
    let mut result = UniValue::new_object();
    result.push_kv_end("psbt", to_base64(&psbt));
    result.push_kv_end("complete", complete.into());
    if complete {
        let tx = psbt.finalize_and_extract().ok_or_else(|| {
            let check = "FinalizeAndExtractPSBT(psbtx_copy, mtx)";
            internal_bug(control, check, file!(), line!(), "operator()")
        })?;
        result.push_kv_end("hex", hex(&tx.core_serialize()).into());
    }
    Ok(result)
}

/// Core's `joinpsbts`: every input and output in order, under the highest version and the lowest
/// lock time.
// Core: rpc/rawtransaction.cpp:1845-1922
fn joinpsbts(params: &UniValue) -> Result<UniValue, RpcError> {
    let txs = get_array(param(params, 0))?;
    if txs.len() <= 1 {
        return Err(RpcError::new(
            RPC_INVALID_PARAMETER,
            "At least two PSBTs are required to join PSBTs.",
        ));
    }
    let psbts = txs.iter().map(decode).collect::<Result<Vec<_>, _>>()?;
    let version = psbts.iter().map(|psbt| psbt.tx.version() as u16).max().unwrap_or(1).max(1);
    let lock_time = psbts.iter().map(|psbt| psbt.tx.raw().lock_time()).min().unwrap_or(u32::MAX);
    let mut txins = Vec::new();
    for txin in psbts.iter().flat_map(|psbt| psbt.tx.inputs()) {
        if txins.contains(txin) {
            let prevout = txin.prevout();
            return Err(RpcError::new(
                RPC_INVALID_PARAMETER,
                format!("Input {}:{} exists in multiple PSBTs", prevout.txid(), prevout.index()),
            ));
        }
        txins.push(txin.clone());
    }
    let txouts = psbts.iter().flat_map(|psbt| psbt.tx.outputs().iter().cloned()).collect();
    let mut joined = Psbt::new(Transaction::new(
        version as i16,
        TxType::Spend,
        txins,
        txouts,
        lock_time,
        Vec::new(),
    ));
    for psbt in &psbts {
        joined.merge_xpubs(psbt);
        for (key, value) in &psbt.unknown {
            joined.unknown.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let (inputs, outputs): (Vec<_>, Vec<_>) =
        psbts.into_iter().map(|psbt| (psbt.inputs, psbt.outputs)).unzip();
    joined.inputs = inputs.into_iter().flatten().collect();
    for input in &mut joined.inputs {
        input.partial_sigs.clear();
        input.final_script_sig.clear();
    }
    joined.outputs = outputs.into_iter().flatten().collect();
    Ok(to_base64(&joined))
}

/// Core's `analyzepsbt`.
// Core: rpc/rawtransaction.cpp:1924-2027
fn analyzepsbt(bytes_per_sigop: u32, params: &UniValue) -> Result<UniValue, RpcError> {
    let analysis = analyze(decode(param(params, 0))?, bytes_per_sigop);
    let ids = |ids: &[KeyId]| {
        let mut list = UniValue::new_array();
        for id in ids {
            list.push_back(hex(id).into());
        }
        list
    };
    let mut result = UniValue::new_object();
    if !analysis.inputs.is_empty() {
        let mut inputs = UniValue::new_array();
        for input in &analysis.inputs {
            let mut entry = UniValue::new_object();
            entry.push_kv_end("has_utxo", input.has_utxo.into());
            entry.push_kv_end("is_final", input.is_final.into());
            entry.push_kv_end("next", input.next.name().into());
            let mut missing = Vec::new();
            if !input.missing_pubkeys.is_empty() {
                missing.push(("pubkeys".to_owned(), ids(&input.missing_pubkeys)));
            }
            if input.missing_redeem_script != [0; 20] {
                missing.push(("redeemscript".to_owned(), hex(&input.missing_redeem_script).into()));
            }
            if !input.missing_sigs.is_empty() {
                missing.push(("signatures".to_owned(), ids(&input.missing_sigs)));
            }
            if !missing.is_empty() {
                entry.push_kv_end("missing", UniValue::Obj(missing));
            }
            inputs.push_back(entry);
        }
        result.push_kv_end("inputs", inputs);
    }
    if let Some(vsize) = analysis.estimated_vsize {
        result.push_kv_end("estimated_vsize", (vsize as i32).into());
    }
    if let Some(rate) = analysis.estimated_feerate {
        result.push_kv_end("estimated_feerate", amount(rate));
    }
    if let Some(fee) = analysis.fee {
        result.push_kv_end("fee", amount(fee));
    }
    result.push_kv_end("next", analysis.next.name().into());
    if !analysis.error.is_empty() {
        result.push_kv_end("error", analysis.error.into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
