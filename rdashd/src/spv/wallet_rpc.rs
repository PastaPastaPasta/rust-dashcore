//! Read-only wallet RPCs over `key-wallet` in `-spv` mode (SB18 S4).
//!
//! Temporary bridge until the node's own wallet service replaces `-spvwallet`: one file, no new
//! trait, no `Wallet`/`WalletOps` impl. Every handler reads wallet state under one read guard
//! (bounded by the wallet's own size, no store read while held) and measures heights against the
//! processed tip resolved in the same [`RpcSlot::call`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dash_args::univalue::ValueType;
use dash_consensus::primitives::decode_tx_exact;
use dash_consensus::{BlsCtx, MAX_MONEY};
use dash_primitives::{BlockHash, TxHash};
use dashcore::blockdata::transaction::special_transaction::TransactionPayload;
use dashd_rpc::UniValue;
use dashd_rpc::blockchain::parse_hash_v;
use dashd_rpc::core_write::{TxJsonParams, TxVerbosity, tx_to_univ};
use dashd_rpc::descriptor::{SigningProvider, hex, infer_descriptor_with};
use dashd_rpc::key_io::{
    Destination, KeyIoParams, decode_destination, encode_destination, extract_destination,
};
use dashd_rpc::peers::amount;
use dashd_rpc::protocol::{
    RPC_INTERNAL_ERROR, RPC_INVALID_ADDRESS_OR_KEY, RPC_INVALID_PARAMETER, RPC_METHOD_DEPRECATED,
    RPC_WALLET_NOT_FOUND, RpcError,
};
use dashd_rpc::rawtransaction::amount_from_value;
use dashd_rpc::request::{get_array, get_int_i64, get_obj, param};
use dashd_rpc::server::{Command, NodeControl, RpcServer};
use dashd_rpc::wallet::{
    NO_WALLET_LOADED, label_from_value, member, not_in_wallet, optional_bool, optional_i32,
    type_check_obj,
};
use key_wallet::Utxo;
use key_wallet::managed_account::address_pool::PublicKeyType;
use key_wallet::managed_account::managed_account_trait::ManagedAccountTrait as _;
use key_wallet::managed_account::managed_account_type::ManagedAccountType;
use key_wallet::managed_account::transaction_record::{OutputRole, TransactionDirection};
use key_wallet::transaction_checking::{BlockInfo, TransactionContext};
use key_wallet::wallet::balance::WalletCoreBalance;
use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface as _;

use super::Wallets;
use super::rpc::{
    CALL_BOUND, RpcSlot, SpvStaticInfo, processed_tip_for_wallet_snapshot, wallet_sync_snapshot,
};

const COINBASE_MATURITY: u32 = 100;

/// Registers the six read-only SPV wallet commands on `table`.
pub(super) fn register(table: &Arc<RpcServer>, state: Arc<RpcSlot>) {
    let s = Arc::clone(&state);
    table.append_command(Command::new("getwalletinfo", move |_| getwalletinfo(&s)));
    let s = Arc::clone(&state);
    table.append_command(Command::new("getbalance", move |r| getbalance(&s, &r.params)));
    let s = Arc::clone(&state);
    table.append_command(Command::new("getbalances", move |_| getbalances(&s)));
    let s = Arc::clone(&state);
    table.append_command(Command::new("listunspent", move |r| listunspent(&s, &r.params)));
    let s = Arc::clone(&state);
    table
        .append_command(Command::new("listtransactions", move |r| listtransactions(&s, &r.params)));
    let control = Arc::clone(table.control());
    table.append_command(Command::new("gettransaction", move |r| {
        gettransaction(&state, &*control, &r.params)
    }));
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(RPC_INVALID_PARAMETER, message)
}

fn no_wallet() -> RpcError {
    RpcError::new(RPC_WALLET_NOT_FOUND, NO_WALLET_LOADED)
}

fn require_wallet(state: &RpcSlot) -> Result<SpvStaticInfo, RpcError> {
    let info = state.info()?;
    if !info.has_wallet {
        return Err(no_wallet());
    }
    Ok(info)
}

/// Processed tip height and hash read together inside one `state.call`.
#[derive(Clone, Copy, Debug)]
struct ProcessedHeight {
    height: u32,
    hash: BlockHash,
}

fn push_last_processed_block(obj: &mut UniValue, tip: ProcessedHeight) {
    let mut block = UniValue::new_object();
    block.push_kv_end("hash", tip.hash.to_string().into());
    block.push_kv_end("height", i64::from(tip.height).into());
    obj.push_kv_end("lastprocessedblock", block);
}

/// Runs `read(&wallets)` under one wallet read guard, drops it, then resolves the processed tip
/// against the wallet's sync snapshot inside the same `RpcSlot::call`.
fn read_wallet_and_tip<T, F>(
    state: &RpcSlot,
    info: &SpvStaticInfo,
    read: F,
) -> Result<(T, ProcessedHeight), RpcError>
where
    T: Send + 'static,
    F: FnOnce(&Wallets) -> Result<T, RpcError> + Send + 'static,
{
    let cap = state.processed_cap_for(info.filters_enabled);
    state.call(CALL_BOUND, move |c| async move {
        let (data, snap) = {
            let wallets = c.wallet().read().await;
            let snap = wallet_sync_snapshot(&wallets).ok_or_else(no_wallet)?;
            let data = read(&wallets)?;
            (data, snap)
        };
        let tip = processed_tip_for_wallet_snapshot(&c, cap, &snap)
            .await?
            .ok_or_else(|| RpcError::new(RPC_INTERNAL_ERROR, "No blocks in chain"))?;
        Ok((
            data,
            ProcessedHeight {
                height: tip.height,
                hash: tip.hash,
            },
        ))
    })
}

fn wallet_balance_sum(wallets: &Wallets) -> WalletCoreBalance {
    let mut total = WalletCoreBalance::default();
    for info in wallets.get_all_wallet_infos().values() {
        total += info.balance();
    }
    total
}

fn private_keys_enabled(wallets: &Wallets) -> bool {
    wallets.get_all_wallets().values().any(|w| !w.is_watch_only() && !w.is_external_signable())
}

fn external_signer(wallets: &Wallets) -> bool {
    wallets.get_all_wallets().values().any(|w| w.is_external_signable())
}

// ---------------------------------------------------------------------------
// getwalletinfo
// ---------------------------------------------------------------------------

struct WalletInfoSnapshot {
    name: String,
    balance: WalletCoreBalance,
    tx_count: usize,
    keypool_ext: u64,
    keypool_int: u64,
    private_keys_enabled: bool,
    external_signer: bool,
}

fn snapshot_wallet_info(wallets: &Wallets) -> Result<WalletInfoSnapshot, RpcError> {
    if wallets.wallet_count() == 0 {
        return Err(no_wallet());
    }
    let name = wallets
        .get_all_wallet_infos()
        .values()
        .next()
        .and_then(|info| info.name())
        .unwrap_or("")
        .to_owned();
    let balance = wallet_balance_sum(wallets);
    let mut txids = BTreeSet::new();
    let mut keypool_ext = 0u64;
    let mut keypool_int = 0u64;
    for info in wallets.get_all_wallet_infos().values() {
        for rec in info.transaction_history() {
            txids.insert(rec.txid);
        }
        for account in info.accounts().standard_bip44_accounts.values() {
            if let ManagedAccountType::Standard {
                external_addresses,
                internal_addresses,
                ..
            } = account.managed_account_type()
            {
                keypool_ext += external_addresses.unused_addresses().len() as u64;
                keypool_int += internal_addresses.unused_addresses().len() as u64;
            }
        }
    }
    Ok(WalletInfoSnapshot {
        name,
        balance,
        tx_count: txids.len(),
        keypool_ext,
        keypool_int,
        private_keys_enabled: private_keys_enabled(wallets),
        external_signer: external_signer(wallets),
    })
}

fn format_wallet_info(snap: &WalletInfoSnapshot, tip: ProcessedHeight) -> UniValue {
    let mut obj = UniValue::new_object();
    obj.push_kv_end("walletname", snap.name.as_str().into());
    obj.push_kv_end("balance", amount(snap.balance.confirmed() as i64));
    obj.push_kv_end("coinjoin_balance", amount(0));
    obj.push_kv_end("unconfirmed_balance", amount(snap.balance.unconfirmed() as i64));
    obj.push_kv_end("immature_balance", amount(snap.balance.immature() as i64));
    obj.push_kv_end("txcount", (snap.tx_count as u64).into());
    obj.push_kv_end("keypoolsize", snap.keypool_ext.into());
    obj.push_kv_end("keypoolsize_hd_internal", snap.keypool_int.into());
    obj.push_kv_end("private_keys_enabled", snap.private_keys_enabled.into());
    obj.push_kv_end("avoid_reuse", false.into());
    obj.push_kv_end("scanning", false.into());
    obj.push_kv_end("descriptors", false.into());
    obj.push_kv_end("external_signer", snap.external_signer.into());
    push_last_processed_block(&mut obj, tip);
    obj
}

fn getwalletinfo(state: &RpcSlot) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    let (snap, tip) = read_wallet_and_tip(state, &info, snapshot_wallet_info)?;
    Ok(format_wallet_info(&snap, tip))
}

// ---------------------------------------------------------------------------
// getbalance / getbalances
// ---------------------------------------------------------------------------

fn parse_getbalance_args(params: &UniValue) -> Result<(), RpcError> {
    let arg = |i| param(params, i);
    if !arg(0).is_null() && arg(0).get_str()? != "*" {
        return Err(RpcError::new(
            RPC_METHOD_DEPRECATED,
            "dummy first argument must be excluded or set to \"*\".",
        ));
    }
    let min_conf = optional_i32(arg(1))?.unwrap_or(0);
    if !(0..=1).contains(&min_conf) {
        return Err(invalid("minconf above 1 (or negative) is not supported in SPV mode"));
    }
    if optional_bool(arg(2))?.unwrap_or(false) {
        return Err(invalid("addlocked is not supported in SPV mode"));
    }
    let _include_watchonly = optional_bool(arg(3))?;
    if optional_bool(arg(4))?.unwrap_or(false) {
        return Err(invalid("avoid_reuse is not supported in SPV mode"));
    }
    Ok(())
}

fn getbalance(state: &RpcSlot, params: &UniValue) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    parse_getbalance_args(params)?;
    let (balance, _) =
        read_wallet_and_tip(state, &info, |wallets| Ok(wallet_balance_sum(wallets)))?;
    Ok(amount(balance.confirmed() as i64))
}

fn format_balances(bal: WalletCoreBalance, tip: ProcessedHeight) -> UniValue {
    let mut mine = UniValue::new_object();
    mine.push_kv_end("trusted", amount(bal.confirmed() as i64));
    mine.push_kv_end("untrusted_pending", amount(bal.unconfirmed() as i64));
    mine.push_kv_end("immature", amount(bal.immature() as i64));
    mine.push_kv_end("coinjoin", amount(0));
    let mut balances = UniValue::new_object();
    balances.push_kv_end("mine", mine);
    push_last_processed_block(&mut balances, tip);
    balances
}

fn getbalances(state: &RpcSlot) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    let (bal, tip) = read_wallet_and_tip(state, &info, |wallets| Ok(wallet_balance_sum(wallets)))?;
    Ok(format_balances(bal, tip))
}

// ---------------------------------------------------------------------------
// listunspent
// ---------------------------------------------------------------------------

struct UnspentFilter {
    min_depth: i32,
    max_depth: i32,
    wanted: HashSet<Destination>,
    include_unsafe: bool,
    min_amount: i64,
    max_amount: i64,
    min_sum: i64,
    max_count: u64,
}

fn parse_listunspent_args(
    params: &UniValue,
    key_io: &KeyIoParams,
) -> Result<UnspentFilter, RpcError> {
    let arg = |i| param(params, i);
    let min_depth = optional_i32(arg(0))?.unwrap_or(1);
    let max_depth = optional_i32(arg(1))?.unwrap_or(9_999_999);
    let mut wanted = HashSet::new();
    if !arg(2).is_null() {
        for input in get_array(arg(2))? {
            let text = input.get_str()?;
            let dest = decode_destination(text, key_io).ok_or_else(|| {
                RpcError::new(RPC_INVALID_ADDRESS_OR_KEY, format!("Invalid Dash address: {text}"))
            })?;
            if !wanted.insert(dest) {
                return Err(invalid(format!("Invalid parameter, duplicated address: {text}")));
            }
        }
    }
    let include_unsafe = optional_bool(arg(3))?.unwrap_or(true);
    let mut min_amount = 0i64;
    let mut max_amount = MAX_MONEY;
    let mut min_sum = MAX_MONEY;
    let mut max_count = 0u64;
    if !arg(4).is_null() {
        let options = arg(4);
        type_check_obj(
            get_obj(options)?,
            &[
                ("coinType", Some(ValueType::Num)),
                ("include_immature_coinbase", Some(ValueType::Bool)),
                ("maximumAmount", None),
                ("maximumCount", Some(ValueType::Num)),
                ("minimumAmount", None),
                ("minimumSumAmount", None),
            ],
        )?;
        if let Some(v) = member(options, "minimumAmount") {
            min_amount = amount_from_value(v)?;
        }
        if let Some(v) = member(options, "maximumAmount") {
            max_amount = amount_from_value(v)?;
        }
        if let Some(v) = member(options, "minimumSumAmount") {
            min_sum = amount_from_value(v)?;
        }
        if let Some(v) = member(options, "maximumCount") {
            max_count = get_int_i64(v)? as u64;
        }
        if member(options, "coinType").is_some() {
            return Err(invalid("coinType in query_options is not supported in SPV mode"));
        }
        if member(options, "include_immature_coinbase").is_some() {
            return Err(invalid(
                "include_immature_coinbase in query_options is not supported in SPV mode",
            ));
        }
    }
    Ok(UnspentFilter {
        min_depth,
        max_depth,
        wanted,
        include_unsafe,
        min_amount,
        max_amount,
        min_sum,
        max_count,
    })
}

struct UtxoEntry {
    utxo: Utxo,
    pubkey: Option<Vec<u8>>,
}

struct UnspentSnapshot {
    private_keys_enabled: bool,
    utxos: Vec<UtxoEntry>,
}

fn snapshot_unspent(wallets: &Wallets) -> Result<UnspentSnapshot, RpcError> {
    if wallets.wallet_count() == 0 {
        return Err(no_wallet());
    }
    let pke = private_keys_enabled(wallets);
    let mut pubkeys: HashMap<dashcore::Address, Vec<u8>> = HashMap::new();
    let mut utxos: Vec<Utxo> = wallets.get_all_utxos().into_iter().cloned().collect();
    utxos.sort_by_key(|u| u.outpoint);
    for utxo in &utxos {
        if pubkeys.contains_key(&utxo.address) {
            continue;
        }
        for info in wallets.get_all_wallet_infos().values() {
            if let Some(pk) = info.accounts().all_accounts().into_iter().find_map(|acc| {
                acc.get_address_info(&utxo.address).and_then(|ai| match ai.public_key {
                    Some(PublicKeyType::ECDSA(bytes)) => Some(bytes),
                    _ => None,
                })
            }) {
                pubkeys.insert(utxo.address.clone(), pk);
                break;
            }
        }
    }
    let entries = utxos
        .into_iter()
        .map(|utxo| {
            let pubkey = pubkeys.get(&utxo.address).cloned();
            UtxoEntry {
                utxo,
                pubkey,
            }
        })
        .collect();
    Ok(UnspentSnapshot {
        private_keys_enabled: pke,
        utxos: entries,
    })
}

fn format_listunspent(
    snap: &UnspentSnapshot,
    tip_height: u32,
    filter: &UnspentFilter,
    key_io: &KeyIoParams,
) -> UniValue {
    let mut selected = Vec::new();
    let mut sum = 0i64;
    for entry in &snap.utxos {
        let u = &entry.utxo;
        if u.is_locked {
            continue;
        }
        if u.is_confirmed && u.height > tip_height {
            continue;
        }
        if u.is_coinbase && (!u.is_confirmed || !u.is_mature(tip_height)) {
            continue;
        }
        let confs = u.confirmations(tip_height) as i32;
        if !(filter.min_depth..=filter.max_depth).contains(&confs) {
            continue;
        }
        let safe = u.is_confirmed || u.is_instantlocked || u.is_trusted;
        if !filter.include_unsafe && !safe {
            continue;
        }
        let value = u.txout.value as i64;
        if !(filter.min_amount..=filter.max_amount).contains(&value) {
            continue;
        }
        selected.push((entry, confs, safe, value));
        sum = sum.saturating_add(value);
        if (filter.min_sum != MAX_MONEY && sum >= filter.min_sum)
            || (filter.max_count > 0 && selected.len() as u64 >= filter.max_count)
        {
            break;
        }
    }

    let mut results = UniValue::new_array();
    for (entry, confs, safe, value) in selected {
        let u = &entry.utxo;
        let script = u.txout.script_pubkey.as_bytes();
        let dest = extract_destination(script);
        if !filter.wanted.is_empty() && !dest.as_ref().is_some_and(|d| filter.wanted.contains(d)) {
            continue;
        }
        let solvable = entry.pubkey.is_some();
        let spendable = snap.private_keys_enabled && solvable;
        let mut obj = UniValue::new_object();
        obj.push_kv_end("txid", u.outpoint.txid.to_string().into());
        obj.push_kv_end("vout", i64::from(u.outpoint.vout).into());
        if let Some(dest) = dest {
            obj.push_kv_end("address", encode_destination(&dest, key_io).into());
        }
        obj.push_kv_end("scriptPubKey", hex(script).into());
        obj.push_kv_end("amount", amount(value));
        obj.push_kv_end("confirmations", confs.into());
        obj.push_kv_end("spendable", spendable.into());
        obj.push_kv_end("solvable", solvable.into());
        if let Some(pk) = &entry.pubkey {
            let mut provider = SigningProvider::default();
            provider.add_pubkey(pk.clone());
            let desc = infer_descriptor_with(script, &provider, key_io);
            obj.push_kv_end("desc", desc.into());
        }
        obj.push_kv_end("parent_descs", UniValue::new_array());
        obj.push_kv_end("safe", safe.into());
        results.push_back(obj);
    }
    results
}

fn listunspent(state: &RpcSlot, params: &UniValue) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    let filter = parse_listunspent_args(params, &info.tx_json.key_io)?;
    let (snap, tip) = read_wallet_and_tip(state, &info, snapshot_unspent)?;
    Ok(format_listunspent(&snap, tip.height, &filter, &info.tx_json.key_io))
}

// ---------------------------------------------------------------------------
// listtransactions / gettransaction
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MergedTx {
    txid: dashcore::Txid,
    tx: dashcore::Transaction,
    block: Option<BlockInfo>,
    instantlock_internal: bool,
    chainlock: bool,
    trusted_utxo: bool,
    from_me: bool,
    is_coinjoin: bool,
    /// Known wallet-owned inputs: `vin -> spent value in duffs`.
    known_inputs: BTreeMap<u32, u64>,
    /// Owned outputs: `vout -> Received | Change`.
    owned_outputs: BTreeMap<u32, OutputRole>,
}

impl MergedTx {
    fn all_inputs_known(&self) -> bool {
        !self.tx.is_coin_base()
            && !self.tx.input.is_empty()
            && self.known_inputs.len() == self.tx.input.len()
    }

    fn debit(&self) -> i64 {
        self.known_inputs.values().copied().sum::<u64>() as i64
    }

    /// Positive fee in duffs, only when every input's value is known to the wallet.
    fn fee_duffs(&self) -> Option<i64> {
        if !self.all_inputs_known() {
            return None;
        }
        let total_in: i64 = self.debit();
        let total_out: i64 = self.tx.output.iter().map(|o| o.value).sum::<u64>() as i64;
        Some(total_in - total_out)
    }

    fn confirmed_block(&self, tip_height: u32) -> Option<BlockInfo> {
        self.block.filter(|b| b.height() <= tip_height)
    }

    fn confirmations(&self, tip_height: u32) -> i32 {
        match self.confirmed_block(tip_height) {
            Some(b) => (tip_height - b.height()) as i32 + 1,
            None => 0,
        }
    }

    fn is_immature(&self, tip_height: u32) -> bool {
        if !self.tx.is_coin_base() {
            return false;
        }
        match self.confirmed_block(tip_height) {
            Some(b) => tip_height < b.height().saturating_add(COINBASE_MATURITY),
            None => true,
        }
    }

    fn is_platform_transfer(&self) -> bool {
        matches!(
            self.tx.special_transaction_payload,
            Some(TransactionPayload::AssetUnlockPayloadType(_))
        )
    }

    fn is_trusted_unconfirmed(&self) -> bool {
        self.instantlock_internal || self.from_me || self.trusted_utxo
    }

    fn newest_first_key(&self, tip_height: u32) -> (u8, u32, u32, dashcore::Txid) {
        match self.confirmed_block(tip_height) {
            Some(b) => (0, b.height(), b.position().unwrap_or(0), self.txid),
            None => (1, 0, 0, self.txid),
        }
    }
}

fn context_rank(ctx: &TransactionContext) -> u8 {
    match ctx {
        TransactionContext::Mempool => 0,
        TransactionContext::InstantSend(_) => 1,
        TransactionContext::InBlock(_) => 2,
        TransactionContext::InChainLockedBlock(_) => 3,
    }
}

fn collect_merged_txs(wallets: &Wallets) -> Result<BTreeMap<dashcore::Txid, MergedTx>, RpcError> {
    collect_merged_txs_filtered(wallets, None)
}

fn collect_merged_tx(wallets: &Wallets, txid: dashcore::Txid) -> Result<MergedTx, RpcError> {
    collect_merged_txs_filtered(wallets, Some(txid))?.remove(&txid).ok_or_else(not_in_wallet)
}

fn collect_merged_txs_filtered(
    wallets: &Wallets,
    only: Option<dashcore::Txid>,
) -> Result<BTreeMap<dashcore::Txid, MergedTx>, RpcError> {
    if wallets.wallet_count() == 0 {
        return Err(no_wallet());
    }
    let mut trusted_utxo_txids: HashSet<dashcore::Txid> = HashSet::new();
    for u in wallets.get_all_utxos() {
        if u.is_trusted && only.is_none_or(|want| u.outpoint.txid == want) {
            trusted_utxo_txids.insert(u.outpoint.txid);
        }
    }

    let mut by_txid: BTreeMap<dashcore::Txid, (u8, MergedTx)> = BTreeMap::new();
    for info in wallets.get_all_wallet_infos().values() {
        let is_locks = info.instant_send_locks();
        for rec in info.transaction_history() {
            if only.is_some_and(|want| rec.txid != want) {
                continue;
            }
            let rank = context_rank(&rec.context);
            let is_locked = matches!(rec.context, TransactionContext::InstantSend(_))
                || is_locks.contains(&rec.txid);
            let cl = rec.context.is_chain_locked();
            let block = rec.context.block_info().copied();
            let rec_from_me = !rec.input_details.is_empty()
                || matches!(
                    rec.direction,
                    TransactionDirection::Outgoing
                        | TransactionDirection::Internal
                        | TransactionDirection::CoinJoin
                );
            let is_cj = rec.direction == TransactionDirection::CoinJoin;

            let entry = by_txid.entry(rec.txid).or_insert_with(|| {
                (
                    rank,
                    MergedTx {
                        txid: rec.txid,
                        tx: rec.transaction.clone(),
                        block,
                        instantlock_internal: is_locked,
                        chainlock: cl,
                        trusted_utxo: trusted_utxo_txids.contains(&rec.txid),
                        from_me: rec_from_me,
                        is_coinjoin: is_cj,
                        known_inputs: BTreeMap::new(),
                        owned_outputs: BTreeMap::new(),
                    },
                )
            });
            if rank > entry.0 {
                entry.0 = rank;
                entry.1.block = block;
            } else if entry.1.block.is_none() {
                entry.1.block = block;
            }
            entry.1.instantlock_internal |= is_locked;
            entry.1.chainlock |= cl;
            entry.1.from_me |= rec_from_me;
            entry.1.is_coinjoin |= is_cj;
            for inp in &rec.input_details {
                entry.1.known_inputs.entry(inp.index).or_insert(inp.value);
            }
            for out in &rec.output_details {
                match out.role {
                    OutputRole::Received => {
                        entry.1.owned_outputs.insert(out.index, OutputRole::Received);
                    }
                    OutputRole::Change => {
                        entry.1.owned_outputs.entry(out.index).or_insert(OutputRole::Change);
                    }
                    OutputRole::Sent | OutputRole::Unspendable => {}
                }
            }
        }
    }
    Ok(by_txid.into_iter().map(|(k, (_, v))| (k, v)).collect())
}

fn push_wallet_tx_fields(tx: &MergedTx, tip_height: u32, entry: &mut UniValue) {
    let block = tx.confirmed_block(tip_height);
    let confs = tx.confirmations(tip_height);
    let chainlock = block.is_some() && tx.chainlock;
    let instant_internal = tx.instantlock_internal;
    entry.push_kv_end("confirmations", confs.into());
    entry.push_kv_end("instantlock", (instant_internal || chainlock).into());
    entry.push_kv_end("instantlock_internal", instant_internal.into());
    entry.push_kv_end("chainlock", chainlock.into());
    if tx.tx.is_coin_base() {
        entry.push_kv_end("generated", true.into());
    }
    if tx.is_platform_transfer() {
        entry.push_kv_end("platform-transfer", true.into());
    }
    match block {
        Some(b) => {
            entry.push_kv_end("blockhash", b.block_hash().to_string().into());
            entry.push_kv_end("blockheight", i64::from(b.height()).into());
            if let Some(pos) = b.position() {
                entry.push_kv_end("blockindex", i64::from(pos).into());
            }
            entry.push_kv_end("blocktime", i64::from(b.timestamp()).into());
        }
        None => entry.push_kv_end("trusted", tx.is_trusted_unconfirmed().into()),
    }
    entry.push_kv_end("txid", tx.txid.to_string().into());
    entry.push_kv_end("walletconflicts", UniValue::new_array());
    if let Some(b) = block {
        entry.push_kv_end("time", i64::from(b.timestamp()).into());
    }
}

fn push_tx_entries(
    tx: &MergedTx,
    tip_height: u32,
    key_io: &KeyIoParams,
    long: bool,
    out: &mut Vec<UniValue>,
) {
    let fee = tx.fee_duffs();
    let mut sent = Vec::new();
    let mut received = Vec::new();
    for (idx, txout) in tx.tx.output.iter().enumerate() {
        let vout = idx as u32;
        let role = tx.owned_outputs.get(&vout).copied();
        let is_mine = role.is_some();
        let is_change = role == Some(OutputRole::Change);
        let is_sent = tx.from_me;
        if (is_sent && is_change) || !(is_sent || is_mine) {
            continue;
        }
        let script = txout.script_pubkey.as_bytes();
        let address = extract_destination(script).map(|d| encode_destination(&d, key_io));
        let item = (vout, txout.value as i64, address);
        if is_mine {
            received.push(item.clone());
        }
        if is_sent {
            sent.push(item);
        }
    }

    let send_category = if tx.is_coinjoin {
        "coinjoin"
    } else {
        "send"
    };
    for (vout, value, address) in sent {
        let mut entry = UniValue::new_object();
        if let Some(addr) = address {
            entry.push_kv_end("address", addr.into());
        }
        entry.push_kv_end("category", send_category.into());
        entry.push_kv_end("amount", amount(-value));
        entry.push_kv_end("vout", i64::from(vout).into());
        if let Some(f) = fee {
            entry.push_kv_end("fee", amount(-f));
        }
        if long {
            push_wallet_tx_fields(tx, tip_height, &mut entry);
        }
        entry.push_kv_end("abandoned", false.into());
        out.push(entry);
    }

    if received.is_empty() {
        return;
    }
    let confs = tx.confirmations(tip_height);
    let recv_category = if tx.tx.is_coin_base() {
        if confs < 1 {
            "orphan"
        } else if tx.is_immature(tip_height) {
            "immature"
        } else {
            "generate"
        }
    } else if tx.is_platform_transfer() {
        "platform-transfer"
    } else {
        "receive"
    };
    for (vout, value, address) in received {
        let mut entry = UniValue::new_object();
        if let Some(addr) = address {
            entry.push_kv_end("address", addr.into());
        }
        entry.push_kv_end("parent_descs", UniValue::new_array());
        entry.push_kv_end("category", recv_category.into());
        entry.push_kv_end("amount", amount(value));
        entry.push_kv_end("vout", i64::from(vout).into());
        entry.push_kv_end("abandoned", false.into());
        if long {
            push_wallet_tx_fields(tx, tip_height, &mut entry);
        }
        out.push(entry);
    }
}

struct ListTxArgs {
    has_label_filter: bool,
    count: usize,
    skip: usize,
}

fn parse_listtransactions_args(params: &UniValue) -> Result<ListTxArgs, RpcError> {
    let arg = |i| param(params, i);
    let has_label_filter = match arg(0) {
        v if v.is_null() || v.get_str()? == "*" => false,
        v => match label_from_value(v)? {
            "" => return Err(invalid("Label argument must be a valid label name or \"*\".")),
            _ => true,
        },
    };
    let count = optional_i32(arg(1))?.unwrap_or(10);
    let skip = optional_i32(arg(2))?.unwrap_or(0);
    let _include_watchonly = optional_bool(arg(3))?;
    let count = usize::try_from(count).map_err(|_| invalid("Negative count"))?;
    let skip = usize::try_from(skip).map_err(|_| invalid("Negative from"))?;
    Ok(ListTxArgs {
        has_label_filter,
        count,
        skip,
    })
}

fn format_listtransactions(
    txs: &BTreeMap<dashcore::Txid, MergedTx>,
    tip_height: u32,
    args: &ListTxArgs,
    key_io: &KeyIoParams,
) -> UniValue {
    if args.has_label_filter || args.count == 0 {
        return UniValue::new_array();
    }
    let mut ordered: Vec<&MergedTx> = txs.values().collect();
    ordered.sort_by_key(|tx| Reverse(tx.newest_first_key(tip_height)));

    let limit = args.count.saturating_add(args.skip);
    let mut entries = Vec::new();
    for tx in ordered {
        push_tx_entries(tx, tip_height, key_io, true, &mut entries);
        if entries.len() >= limit {
            break;
        }
    }
    let mut ret: Vec<_> = entries.into_iter().skip(args.skip).take(args.count).collect();
    ret.reverse();
    UniValue::Arr(ret)
}

fn listtransactions(state: &RpcSlot, params: &UniValue) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    let args = parse_listtransactions_args(params)?;
    let (txs, tip) = read_wallet_and_tip(state, &info, collect_merged_txs)?;
    Ok(format_listtransactions(&txs, tip.height, &args, &info.tx_json.key_io))
}

fn format_gettransaction(
    tx: &MergedTx,
    tip: ProcessedHeight,
    verbose: bool,
    tx_json: &TxJsonParams,
    control: &dyn NodeControl,
) -> Result<UniValue, RpcError> {
    let credit: i64 = if tx.is_immature(tip.height) {
        0
    } else {
        tx.owned_outputs
            .keys()
            .filter_map(|&vout| tx.tx.output.get(vout as usize))
            .map(|o| o.value)
            .sum::<u64>() as i64
    };
    let net = credit - tx.debit();
    let fee = tx.fee_duffs();
    let top_amount = match fee {
        Some(f) => net + f,
        None => net,
    };

    let mut entry = UniValue::new_object();
    entry.push_kv_end("amount", amount(top_amount));
    if let Some(f) = fee {
        entry.push_kv_end("fee", amount(-f));
    }
    push_wallet_tx_fields(tx, tip.height, &mut entry);
    let mut details = Vec::new();
    push_tx_entries(tx, tip.height, &tx_json.key_io, false, &mut details);
    entry.push_kv_end("details", UniValue::Arr(details));
    let raw = dashcore::consensus::serialize(&tx.tx);
    entry.push_kv_end("hex", hex(&raw).into());
    if verbose {
        let decoded_tx = decode_tx_exact(&raw)
            .map_err(|e| {
                RpcError::new(RPC_INTERNAL_ERROR, format!("Stored transaction decode failed: {e}"))
            })?
            .into_value();
        let decoded = tx_to_univ(
            &decoded_tx,
            None,
            false,
            None,
            TxVerbosity::Details,
            None,
            tx_json,
            BlsCtx::BASIC,
        )
        .map_err(|e| e.into_rpc_error(control))?;
        entry.push_kv_end("decoded", decoded);
    }
    push_last_processed_block(&mut entry, tip);
    Ok(entry)
}

fn gettransaction(
    state: &RpcSlot,
    control: &dyn NodeControl,
    params: &UniValue,
) -> Result<UniValue, RpcError> {
    let info = require_wallet(state)?;
    let txid: TxHash = parse_hash_v(param(params, 0), "txid")?;
    let _include_watchonly = optional_bool(param(params, 1))?;
    let verbose = optional_bool(param(params, 2))?.unwrap_or(false);
    let core_txid = dashcore::Txid::from_byte_array(*txid.as_bytes());
    let (tx, tip) =
        read_wallet_and_tip(state, &info, move |wallets| collect_merged_tx(wallets, core_txid))?;
    format_gettransaction(&tx, tip, verbose, &info.tx_json, control)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dash_params::{ChainParamsBuilder, Network};
    use dashcore::ephemerealdata::instant_lock::InstantLock;
    use dashcore::{
        Block, BlockHash as CoreBlockHash, CompactTarget, OutPoint, ScriptBuf, Transaction, TxIn,
        TxMerkleNode, TxOut, Txid,
        block::{Header, Version},
    };
    use dashd_node::rpc::key_io_params;
    use dashd_rpc::protocol::RPC_TYPE_ERROR;
    use key_wallet::ChildIndex;
    use key_wallet::wallet::initialization::WalletAccountCreationOptions;
    use key_wallet::wallet::managed_wallet_info::transaction_building::AccountTypePreference;
    use key_wallet_manager::WalletInterface as _;

    use super::*;

    const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
        abandon abandon abandon about";
    const TPUB: &str = "tpubDC5FSnBiZDMmhiuCmWAYsLwgLYrrT9rAqvTySfuCCrgsWz8wxMXUS9Tb9iVMvcRbvFcAHGkMD5Kx8koh4GquNGNTfohfk7pgjhaPCdXpoba";

    struct DummyControl;

    impl NodeControl for DummyControl {
        fn start_shutdown(&self) {}
        fn shutdown_requested(&self) -> bool {
            false
        }
        fn now(&self) -> i64 {
            0
        }
        fn startup_time(&self) -> i64 {
            0
        }
        fn log_ips(&self) -> bool {
            false
        }
        fn log_path(&self) -> String {
            String::new()
        }
        fn enable_log_category(&self, _: &str) -> bool {
            false
        }
        fn disable_log_category(&self, _: &str) -> bool {
            false
        }
        fn log_categories(&self) -> Vec<(&'static str, bool)> {
            Vec::new()
        }
        fn package_name(&self) -> &'static str {
            "rdashd"
        }
        fn full_version(&self) -> &'static str {
            "test"
        }
        fn is_mockable_chain(&self) -> bool {
            true
        }
        fn set_mocktime(&self, _: i64) {}
        fn mock_scheduler(&self, _: Duration) {}
    }

    fn regtest_tx_json() -> TxJsonParams {
        let chain =
            ChainParamsBuilder::new(Network::Regtest, dash_params::Release::V24_0).build().unwrap();
        TxJsonParams {
            key_io: key_io_params(&chain),
            service: false,
        }
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    fn dummy_tip(height: u32) -> ProcessedHeight {
        ProcessedHeight {
            height,
            hash: BlockHash::from([height as u8; 32]),
        }
    }

    fn make_block(height: u32, time: u32, txdata: Vec<Transaction>) -> (Block, CoreBlockHash) {
        let mut prev = [0u8; 32];
        prev[..4].copy_from_slice(&height.saturating_sub(1).to_le_bytes());
        let header = Header {
            version: Version::ONE,
            prev_blockhash: CoreBlockHash::from_byte_array(prev),
            merkle_root: TxMerkleNode::from_byte_array([0u8; 32]),
            time,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: height,
        };
        let block = Block {
            header,
            txdata,
        };
        let hash = block.block_hash();
        (block, hash)
    }

    fn dummy_coinbase(height: u32, value: u64, script_pubkey: ScriptBuf) -> Transaction {
        let mut script_sig = vec![4];
        script_sig.extend_from_slice(&height.to_le_bytes());
        Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(script_sig),
                sequence: 0xffff_ffff,
                witness: Default::default(),
            }],
            output: vec![TxOut {
                value,
                script_pubkey,
            }],
            special_transaction_payload: None,
        }
    }

    fn external_script(seed: u8) -> ScriptBuf {
        let mut b = vec![0x76, 0xa9, 0x14];
        b.extend_from_slice(&[seed; 20]);
        b.extend_from_slice(&[0x88, 0xac]);
        ScriptBuf::from_bytes(b)
    }

    fn field<'a>(v: &'a UniValue, key: &str) -> &'a UniValue {
        member(v, key).unwrap_or_else(|| panic!("missing field {key} in {}", v.write()))
    }

    fn parse_json(s: &str) -> UniValue {
        UniValue::read(s.as_bytes()).unwrap_or_else(|| panic!("bad json: {s}"))
    }

    #[test]
    fn empty_wallet_watch_only_and_mnemonic_shapes() {
        let tx_json = regtest_tx_json();
        let tip = dummy_tip(5);

        // No wallet at all -> -18 with exact Core text.
        let none = Wallets::new(dashcore::Network::Regtest);
        let err = snapshot_wallet_info(&none).err().expect("missing wallet");
        assert_eq!(err.code(), RPC_WALLET_NOT_FOUND);
        assert_eq!(err, RpcError::new(RPC_WALLET_NOT_FOUND, NO_WALLET_LOADED));

        for (watch_only, expected_pke) in [(true, false), (false, true)] {
            let mut wallets = Wallets::new(dashcore::Network::Regtest);
            if watch_only {
                wallets.import_bip44_account_xpub(TPUB, 0).unwrap();
            } else {
                wallets
                    .create_wallet_from_mnemonic(MNEMONIC, 0, WalletAccountCreationOptions::Default)
                    .unwrap();
            }
            let info = format_wallet_info(&snapshot_wallet_info(&wallets).unwrap(), tip);
            assert_eq!(field(&info, "walletname").write(), r#""""#);
            assert_eq!(field(&info, "balance").write(), "0.00000000");
            assert_eq!(field(&info, "coinjoin_balance").write(), "0.00000000");
            assert_eq!(field(&info, "unconfirmed_balance").write(), "0.00000000");
            assert_eq!(field(&info, "immature_balance").write(), "0.00000000");
            assert_eq!(field(&info, "txcount").write(), "0");
            assert_eq!(field(&info, "private_keys_enabled").write(), expected_pke.to_string());
            assert_eq!(field(&info, "avoid_reuse").write(), "false");
            assert_eq!(field(&info, "descriptors").write(), "false");
            assert_eq!(field(field(&info, "lastprocessedblock"), "height").write(), "5");

            let bals = format_balances(wallet_balance_sum(&wallets), tip);
            let mine = field(&bals, "mine");
            assert_eq!(field(mine, "trusted").write(), "0.00000000");
            assert_eq!(field(mine, "untrusted_pending").write(), "0.00000000");
            assert_eq!(field(mine, "immature").write(), "0.00000000");
            assert_eq!(field(mine, "coinjoin").write(), "0.00000000");
            assert!(member(mine, "used").is_none());
            assert!(member(&bals, "watchonly").is_none());

            let filter = parse_listunspent_args(&parse_json("[]"), &tx_json.key_io).unwrap();
            let unspent = format_listunspent(
                &snapshot_unspent(&wallets).unwrap(),
                5,
                &filter,
                &tx_json.key_io,
            );
            assert_eq!(unspent.write(), "[]");

            let args = parse_listtransactions_args(&parse_json("[]")).unwrap();
            let txs = collect_merged_txs(&wallets).unwrap();
            assert_eq!(format_listtransactions(&txs, 5, &args, &tx_json.key_io).write(), "[]");
        }
    }

    #[test]
    fn receive_send_with_change_and_spend_only_shapes() {
        let rt = test_runtime();
        let tx_json = regtest_tx_json();
        let mut wallets = Wallets::new(dashcore::Network::Regtest);
        let id = wallets
            .create_wallet_from_mnemonic(MNEMONIC, 0, WalletAccountCreationOptions::Default)
            .unwrap();
        let mut watch = Wallets::new(dashcore::Network::Regtest);
        let wid = watch.import_bip44_account_xpub(TPUB, 0).unwrap();

        let recv_addr = wallets
            .next_receive_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();
        let change_addr = wallets
            .next_change_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();
        let ext_script = external_script(0x42);

        // Block 10: receive 100 DASH.
        let recv_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: 100_000_000 * 100,
                    script_pubkey: recv_addr.script_pubkey(),
                },
                TxOut {
                    value: 50_000_000,
                    script_pubkey: external_script(0x11),
                },
            ],
            special_transaction_payload: None,
        };
        let (blk10, hash10) = make_block(
            10,
            1_700_000_100,
            vec![dummy_coinbase(10, 500_000_000, external_script(0x99)), recv_tx.clone()],
        );
        rt.block_on(wallets.process_block_for_wallets(&blk10, hash10, 10, &BTreeSet::from([id])));
        rt.block_on(watch.process_block_for_wallets(&blk10, hash10, 10, &BTreeSet::from([wid])));

        // Check receive shape & watch-only vs keys spendable/solvable.
        let filter = parse_listunspent_args(&parse_json("[]"), &tx_json.key_io).unwrap();
        let u_keys =
            format_listunspent(&snapshot_unspent(&wallets).unwrap(), 15, &filter, &tx_json.key_io);
        let u_watch =
            format_listunspent(&snapshot_unspent(&watch).unwrap(), 15, &filter, &tx_json.key_io);
        let arr_k = get_array(&u_keys).unwrap();
        let arr_w = get_array(&u_watch).unwrap();
        assert_eq!(arr_k.len(), 1);
        assert_eq!(arr_w.len(), 1);
        assert_eq!(field(&arr_k[0], "amount").write(), "100.00000000");
        assert_eq!(field(&arr_k[0], "confirmations").write(), "6");
        assert_eq!(field(&arr_k[0], "spendable").write(), "true");
        assert_eq!(field(&arr_k[0], "solvable").write(), "true");
        assert!(field(&arr_k[0], "desc").get_str().unwrap().starts_with("pkh("));
        assert_eq!(field(&arr_w[0], "spendable").write(), "false");
        assert_eq!(field(&arr_w[0], "solvable").write(), "true");

        let recv_gt = format_gettransaction(
            collect_merged_txs(&wallets).unwrap().get(&recv_tx.txid()).unwrap(),
            dummy_tip(15),
            true,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&recv_gt, "amount").write(), "100.00000000");
        assert!(member(&recv_gt, "fee").is_none());
        assert_eq!(field(&recv_gt, "confirmations").write(), "6");
        assert_eq!(field(&recv_gt, "blockheight").write(), "10");
        assert_eq!(field(&recv_gt, "blockindex").write(), "1");
        assert_eq!(field(&recv_gt, "blocktime").write(), "1700000100");
        assert_eq!(
            field(field(&recv_gt, "decoded"), "txid").get_str().unwrap(),
            recv_tx.txid().to_string()
        );

        // Block 11: send 30 DASH with 69.999 DASH change (0.001 DASH fee).
        let send_change_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(recv_tx.txid(), 0),
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: 30 * 100_000_000,
                    script_pubkey: ext_script.clone(),
                },
                TxOut {
                    value: 69 * 100_000_000 + 99_900_000,
                    script_pubkey: change_addr.script_pubkey(),
                },
            ],
            special_transaction_payload: None,
        };
        let (blk11, hash11) = make_block(
            11,
            1_700_000_200,
            vec![dummy_coinbase(11, 500_000_000, external_script(0x98)), send_change_tx.clone()],
        );
        rt.block_on(wallets.process_block_for_wallets(&blk11, hash11, 11, &BTreeSet::from([id])));

        assert_eq!(wallet_balance_sum(&wallets).confirmed(), 6_999_900_000);
        let txs = collect_merged_txs(&wallets).unwrap();
        let sc_gt = format_gettransaction(
            txs.get(&send_change_tx.txid()).unwrap(),
            dummy_tip(15),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&sc_gt, "amount").write(), "-30.00000000");
        assert_eq!(field(&sc_gt, "fee").write(), "-0.00100000");
        let sc_details = get_array(field(&sc_gt, "details")).unwrap();
        assert_eq!(sc_details.len(), 1, "change output must be excluded");
        assert_eq!(field(&sc_details[0], "category").get_str().unwrap(), "send");
        assert_eq!(field(&sc_details[0], "amount").write(), "-30.00000000");
        assert_eq!(field(&sc_details[0], "fee").write(), "-0.00100000");

        // Block 12: spend-only record (69.998 DASH out, 0.001 DASH fee, no wallet output).
        let spend_only_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(send_change_tx.txid(), 1),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: 69 * 100_000_000 + 99_800_000,
                script_pubkey: ext_script,
            }],
            special_transaction_payload: None,
        };
        let (blk12, hash12) = make_block(
            12,
            1_700_000_300,
            vec![dummy_coinbase(12, 500_000_000, external_script(0x97)), spend_only_tx.clone()],
        );
        rt.block_on(wallets.process_block_for_wallets(&blk12, hash12, 12, &BTreeSet::from([id])));

        assert_eq!(wallet_balance_sum(&wallets).confirmed(), 0);
        assert_eq!(
            format_listunspent(&snapshot_unspent(&wallets).unwrap(), 15, &filter, &tx_json.key_io)
                .write(),
            "[]"
        );
        let txs = collect_merged_txs(&wallets).unwrap();
        let list_args = parse_listtransactions_args(&parse_json(r#"["*", 10, 0, true]"#)).unwrap();
        let list = format_listtransactions(&txs, 15, &list_args, &tx_json.key_io);
        let items = get_array(&list).unwrap();
        assert_eq!(items.len(), 3);
        // Oldest first after cut: block 10 receive, block 11 send, block 12 spend-only send.
        assert_eq!(field(&items[0], "category").get_str().unwrap(), "receive");
        assert_eq!(field(&items[1], "category").get_str().unwrap(), "send");
        assert_eq!(field(&items[1], "amount").write(), "-30.00000000");
        assert_eq!(field(&items[2], "category").get_str().unwrap(), "send");
        assert_eq!(field(&items[2], "amount").write(), "-69.99800000");
        assert_eq!(field(&items[2], "fee").write(), "-0.00100000");

        // Pagination (count=1, skip=1) -> middle tx (block 11 send).
        let page_args = parse_listtransactions_args(&parse_json(r#"["*", 1, 1]"#)).unwrap();
        let page = format_listtransactions(&txs, 15, &page_args, &tx_json.key_io);
        let page_items = get_array(&page).unwrap();
        assert_eq!(page_items.len(), 1);
        assert_eq!(
            field(&page_items[0], "txid").get_str().unwrap(),
            send_change_tx.txid().to_string()
        );
    }

    #[test]
    fn immature_coinbase_mempool_instantsend_mixed_inputs_and_missing_blockindex() {
        let rt = test_runtime();
        let tx_json = regtest_tx_json();
        let mut wallets = Wallets::new(dashcore::Network::Regtest);
        let id = wallets
            .create_wallet_from_mnemonic(MNEMONIC, 0, WalletAccountCreationOptions::Default)
            .unwrap();
        let addr0 = wallets
            .next_receive_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();
        let addr1 = wallets
            .next_receive_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();

        // 1. Immature coinbase at height 10 (500 DASH).
        let cb = dummy_coinbase(10, 500 * 100_000_000, addr0.script_pubkey());
        let (blk10, hash10) = make_block(10, 1_700_000_500, vec![cb.clone()]);
        rt.block_on(wallets.process_block_for_wallets(&blk10, hash10, 10, &BTreeSet::from([id])));
        wallets.update_wallet_last_processed_height(&id, 20);

        let bal = wallet_balance_sum(&wallets);
        assert_eq!(bal.confirmed(), 0);
        assert_eq!(bal.immature(), 500 * 100_000_000);
        let default_u = parse_listunspent_args(&parse_json("[]"), &tx_json.key_io).unwrap();
        assert_eq!(
            format_listunspent(
                &snapshot_unspent(&wallets).unwrap(),
                20,
                &default_u,
                &tx_json.key_io
            )
            .write(),
            "[]",
            "immature coinbase must not appear in listunspent"
        );
        let txs = collect_merged_txs(&wallets).unwrap();
        let cb_gt = format_gettransaction(
            txs.get(&cb.txid()).unwrap(),
            dummy_tip(20),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&cb_gt, "amount").write(), "0.00000000");
        assert_eq!(field(&cb_gt, "generated").write(), "true");
        assert_eq!(field(&cb_gt, "confirmations").write(), "11");
        let cb_det = get_array(field(&cb_gt, "details")).unwrap();
        assert_eq!(field(&cb_det[0], "category").get_str().unwrap(), "immature");
        assert_eq!(field(&cb_det[0], "amount").write(), "500.00000000");

        // Mature at height 110 (101 confs): now in listunspent and category "generate".
        wallets.update_wallet_last_processed_height(&id, 110);
        assert_eq!(wallet_balance_sum(&wallets).confirmed(), 500 * 100_000_000);
        let mature_u = format_listunspent(
            &snapshot_unspent(&wallets).unwrap(),
            110,
            &default_u,
            &tx_json.key_io,
        );
        assert_eq!(get_array(&mature_u).unwrap().len(), 1);
        let cb_mature_gt = format_gettransaction(
            collect_merged_txs(&wallets).unwrap().get(&cb.txid()).unwrap(),
            dummy_tip(110),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&cb_mature_gt, "amount").write(), "500.00000000");
        assert_eq!(
            field(&get_array(field(&cb_mature_gt, "details")).unwrap()[0], "category")
                .get_str()
                .unwrap(),
            "generate"
        );

        // 2. Mempool entry (unconfirmed, unsafe).
        let mp_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([2; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: 150_000_000,
                script_pubkey: addr1.script_pubkey(),
            }],
            special_transaction_payload: None,
        };
        rt.block_on(wallets.process_mempool_transaction(&mp_tx, None));
        assert_eq!(wallet_balance_sum(&wallets).unconfirmed(), 150_000_000);

        let f_zero_unsafe =
            parse_listunspent_args(&parse_json("[0, 0, [], true]"), &tx_json.key_io).unwrap();
        let f_zero_safe =
            parse_listunspent_args(&parse_json("[0, 0, [], false]"), &tx_json.key_io).unwrap();
        let snap_u = snapshot_unspent(&wallets).unwrap();
        assert_eq!(
            get_array(&format_listunspent(&snap_u, 110, &f_zero_unsafe, &tx_json.key_io))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            get_array(&format_listunspent(&snap_u, 110, &f_zero_safe, &tx_json.key_io))
                .unwrap()
                .len(),
            0
        );

        let mp_gt = format_gettransaction(
            collect_merged_txs(&wallets).unwrap().get(&mp_tx.txid()).unwrap(),
            dummy_tip(110),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&mp_gt, "confirmations").write(), "0");
        assert_eq!(field(&mp_gt, "instantlock").write(), "false");
        assert_eq!(field(&mp_gt, "trusted").write(), "false");
        assert!(member(&mp_gt, "blockhash").is_none());
        assert!(member(&mp_gt, "time").is_none());

        // 3. InstantSend entry (unconfirmed, safe, confirmations == 0).
        let is_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([3; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: 250_000_000,
                script_pubkey: addr1.script_pubkey(),
            }],
            special_transaction_payload: None,
        };
        let lock = InstantLock {
            txid: is_tx.txid(),
            ..InstantLock::default()
        };
        rt.block_on(wallets.process_mempool_transaction(&is_tx, Some(lock)));
        assert_eq!(wallet_balance_sum(&wallets).confirmed(), 500 * 100_000_000 + 250_000_000);
        let snap_u = snapshot_unspent(&wallets).unwrap();
        let safe_zero = format_listunspent(&snap_u, 110, &f_zero_safe, &tx_json.key_io);
        assert_eq!(get_array(&safe_zero).unwrap().len(), 1);
        assert_eq!(field(&get_array(&safe_zero).unwrap()[0], "confirmations").write(), "0");
        assert_eq!(field(&get_array(&safe_zero).unwrap()[0], "safe").write(), "true");

        let is_gt = format_gettransaction(
            collect_merged_txs(&wallets).unwrap().get(&is_tx.txid()).unwrap(),
            dummy_tip(110),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert_eq!(field(&is_gt, "confirmations").write(), "0");
        assert_eq!(field(&is_gt, "instantlock").write(), "true");
        assert_eq!(field(&is_gt, "instantlock_internal").write(), "true");
        assert_eq!(field(&is_gt, "chainlock").write(), "false");
        assert_eq!(field(&is_gt, "trusted").write(), "true");

        // 4. Mixed-input tx (1 wallet input + 1 external input -> fee omitted).
        let mixed_tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![
                TxIn {
                    previous_output: OutPoint::new(mp_tx.txid(), 0),
                    ..Default::default()
                },
                TxIn {
                    previous_output: OutPoint::new(Txid::from_byte_array([9; 32]), 0),
                    ..Default::default()
                },
            ],
            output: vec![TxOut {
                value: 200_000_000,
                script_pubkey: external_script(0x55),
            }],
            special_transaction_payload: None,
        };
        rt.block_on(wallets.process_mempool_transaction(&mixed_tx, None));
        let mixed_gt = format_gettransaction(
            collect_merged_txs(&wallets).unwrap().get(&mixed_tx.txid()).unwrap(),
            dummy_tip(110),
            false,
            &tx_json,
            &DummyControl,
        )
        .unwrap();
        assert!(member(&mixed_gt, "fee").is_none(), "unknown input -> must omit fee");
        let mixed_det = get_array(field(&mixed_gt, "details")).unwrap();
        assert!(member(&mixed_det[0], "fee").is_none(), "unknown input -> must omit detail fee");

        // 5. Confirmed record lacking blockindex (`position: None`) omits blockindex.
        let mut synthetic = collect_merged_txs(&wallets).unwrap().remove(&cb.txid()).unwrap();
        synthetic.block = Some(BlockInfo::new(10, hash10, 1_700_000_500));
        let no_pos_gt =
            format_gettransaction(&synthetic, dummy_tip(110), false, &tx_json, &DummyControl)
                .unwrap();
        assert_eq!(field(&no_pos_gt, "blockheight").write(), "10");
        assert_eq!(field(&no_pos_gt, "blocktime").write(), "1700000500");
        assert!(member(&no_pos_gt, "blockindex").is_none(), "position: None -> omit blockindex");
    }

    #[test]
    fn refused_arguments_and_query_option_guards() {
        let tx_json = regtest_tx_json();

        // getbalance guards
        assert!(parse_getbalance_args(&parse_json("[]")).is_ok());
        assert!(parse_getbalance_args(&parse_json(r#"["*", 0, false, true, false]"#)).is_ok());
        assert!(parse_getbalance_args(&parse_json(r#"["*", 1]"#)).is_ok());
        assert_eq!(
            parse_getbalance_args(&parse_json(r#"["acct"]"#)).unwrap_err().code(),
            RPC_METHOD_DEPRECATED
        );
        for (params, needle) in [
            (r#"["*", 2]"#, "minconf"),
            (r#"["*", -1]"#, "minconf"),
            (r#"["*", 0, true]"#, "addlocked"),
            (r#"["*", 0, false, false, true]"#, "avoid_reuse"),
        ] {
            let err = parse_getbalance_args(&parse_json(params)).unwrap_err();
            assert_eq!(err.code(), RPC_INVALID_PARAMETER, "{params}: {err:?}");
            assert!(format!("{err:?}").contains(needle), "{params}: {err:?}");
        }

        // listunspent query_options & address guards
        assert!(
            parse_listunspent_args(
                &parse_json(
                    r#"[1, 9999999, [], true, {"minimumAmount": 0.1, "maximumAmount": 10, "maximumCount": 2, "minimumSumAmount": 5}]"#
                ),
                &tx_json.key_io,
            )
            .is_ok()
        );
        for (params, needle) in [
            (r#"[1, 9999999, [], true, {"coinType": 1}]"#, "coinType"),
            (
                r#"[1, 9999999, [], true, {"include_immature_coinbase": true}]"#,
                "include_immature_coinbase",
            ),
        ] {
            let err = parse_listunspent_args(&parse_json(params), &tx_json.key_io)
                .err()
                .expect("must refuse");
            assert_eq!(err.code(), RPC_INVALID_PARAMETER, "{params}: {err:?}");
            assert!(format!("{err:?}").contains(needle), "{params}: {err:?}");
        }
        assert_eq!(
            parse_listunspent_args(&parse_json(r#"[1, 9, ["not-an-addr"]]"#), &tx_json.key_io)
                .err()
                .unwrap()
                .code(),
            RPC_INVALID_ADDRESS_OR_KEY
        );
        for option in [
            r#""bogus": 1"#,
            r#""minimumAmount": null"#,
            r#""maximumAmount": null"#,
            r#""minimumSumAmount": null"#,
        ] {
            let params = parse_json(&format!("[1, 9, [], true, {{{option}}}]"));
            let err = parse_listunspent_args(&params, &tx_json.key_io).err().expect(option);
            assert_eq!(err.code(), RPC_TYPE_ERROR, "{option}");
        }

        // listtransactions guards
        assert_eq!(
            parse_listtransactions_args(&parse_json(r#"[""]"#)).err().unwrap(),
            RpcError::new(
                RPC_INVALID_PARAMETER,
                "Label argument must be a valid label name or \"*\"."
            )
        );
        assert!(parse_listtransactions_args(&parse_json(r#"["alice"]"#)).unwrap().has_label_filter);
        assert_eq!(
            parse_listtransactions_args(&parse_json(r#"["*", -1]"#)).err().unwrap(),
            RpcError::new(RPC_INVALID_PARAMETER, "Negative count")
        );
        assert_eq!(
            parse_listtransactions_args(&parse_json(r#"["*", 10, -1]"#)).err().unwrap(),
            RpcError::new(RPC_INVALID_PARAMETER, "Negative from")
        );
    }

    #[test]
    fn collect_merged_tx_filters_to_one_transaction() {
        let mut wallets = Wallets::new(dashcore::Network::Regtest);
        let id = wallets
            .create_wallet_from_mnemonic(MNEMONIC, 0, WalletAccountCreationOptions::Default)
            .unwrap();
        let addr = wallets
            .next_receive_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();
        let make_tx = |seed: u8, value: u64| Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([seed; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value,
                script_pubkey: addr.script_pubkey(),
            }],
            special_transaction_payload: None,
        };
        let tx_a = make_tx(1, 10_000_000);
        let tx_b = make_tx(2, 20_000_000);
        let rt = test_runtime();
        rt.block_on(wallets.process_mempool_transaction(&tx_a, None));
        rt.block_on(wallets.process_mempool_transaction(&tx_b, None));

        let all = collect_merged_txs(&wallets).unwrap();
        assert_eq!(all.len(), 2);

        let filtered = collect_merged_txs_filtered(&wallets, Some(tx_a.txid())).unwrap();
        assert_eq!(filtered.len(), 1);
        assert!(filtered.contains_key(&tx_a.txid()));

        let tx_json = regtest_tx_json();
        let one = collect_merged_tx(&wallets, tx_b.txid()).unwrap();
        assert_eq!(
            format_gettransaction(&one, dummy_tip(10), true, &tx_json, &DummyControl).unwrap(),
            format_gettransaction(&all[&tx_b.txid()], dummy_tip(10), true, &tx_json, &DummyControl)
                .unwrap()
        );

        let missing = Txid::from_byte_array([99; 32]);
        assert_eq!(collect_merged_tx(&wallets, missing).err().unwrap(), not_in_wallet());
    }

    #[test]
    fn chainlocked_transactions_remain_in_wallet_rpcs() {
        use dashcore::ChainLock;
        use dashcore::bls_sig_utils::BLSSignature;

        let mut wallets = Wallets::new(dashcore::Network::Regtest);
        let id = wallets
            .create_wallet_from_mnemonic(MNEMONIC, 0, WalletAccountCreationOptions::Default)
            .unwrap();
        let addr = wallets
            .next_receive_address(&id, ChildIndex::ZERO, AccountTypePreference::BIP44, false)
            .unwrap();

        let funding = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([1; 32]), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: 100_000_000,
                script_pubkey: addr.script_pubkey(),
            }],
            special_transaction_payload: None,
        };
        let spend = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: OutPoint::new(funding.txid(), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: 99_000_000,
                script_pubkey: external_script(0x55),
            }],
            special_transaction_payload: None,
        };

        let rt = test_runtime();
        let (blk10, hash10) = make_block(10, 1_700_000_100, vec![funding.clone()]);
        let (blk11, hash11) = make_block(11, 1_700_000_110, vec![spend.clone()]);
        let set = BTreeSet::from([id]);
        rt.block_on(wallets.process_block_for_wallets(&blk10, hash10, 10, &set));
        rt.block_on(wallets.process_block_for_wallets(&blk11, hash11, 11, &set));
        wallets.update_wallet_synced_height(&id, 11);
        wallets.apply_chain_lock(ChainLock {
            block_height: 11,
            block_hash: hash11,
            signature: BLSSignature::from([0; 96]),
        });

        let wi = snapshot_wallet_info(&wallets).unwrap();
        assert_eq!(wi.tx_count, 2);

        let tx_json = regtest_tx_json();
        let gt = collect_merged_tx(&wallets, spend.txid()).unwrap();
        assert!(gt.chainlock);
        let gt_val = format_gettransaction(&gt, dummy_tip(11), false, &tx_json, &DummyControl)
            .unwrap()
            .write();
        assert!(gt_val.contains(&spend.txid().to_string()), "{gt_val}");

        let all = collect_merged_txs(&wallets).unwrap();
        assert!(all.contains_key(&funding.txid()));
        assert!(all.contains_key(&spend.txid()));
        let list_args = parse_listtransactions_args(&parse_json(r#"["*", 100, 0, true]"#)).unwrap();
        let list_val = format_listtransactions(&all, 11, &list_args, &tx_json.key_io).write();
        assert!(list_val.contains(&funding.txid().to_string()), "{list_val}");
        assert!(list_val.contains(&spend.txid().to_string()), "{list_val}");
    }
}
