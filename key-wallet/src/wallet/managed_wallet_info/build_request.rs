//! What a transaction build asks for, and the transaction it gets.

use super::coin_selection::{
    total_value, CoinSelector, SelectionStrategy, CHANGE_OUTPUT_SIZE, TX_INPUT_SIZE, TX_OUTPUT_SIZE,
};
use super::fee::FeeRate;
use super::transaction_builder::{
    BuilderError, MAX_STANDARD_ASSET_LOCK_INPUTS, MAX_STANDARD_ASSET_LOCK_SIZE,
};
use crate::managed_account::ManagedCoreFundsAccount;
use crate::{Address, KeySource, Network, Utxo};
use dashcore::blockdata::script::ScriptBuf;
use dashcore::blockdata::transaction::special_transaction::TransactionPayload;
use dashcore::blockdata::transaction::{OutPoint, Transaction};
use dashcore::blockdata::witness::Witness;
use dashcore::{TxIn, TxOut};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

/// A transaction with more inputs would exceed the relay standard-size cap (~100 KB at ~148
/// bytes/signed input) and be rejected by the network
pub(super) const MAX_STANDARD_TX_INPUTS: usize = 500;
/// Most OP_RETURN outputs Dash Core relays in one transaction (`multi-op-return`).
pub(super) const MAX_STANDARD_OP_RETURN_OUTPUTS: usize = 1;

/// The data a transaction is built from.
#[derive(Clone)]
pub(super) struct BuildRequest {
    pub(super) inputs: Vec<Utxo>,
    pub(super) change_addr: Option<Address>,
    pub(super) outputs: Vec<TxOut>,
    pub(super) fee_rate: FeeRate,
    pub(super) current_height: u32,
    pub(super) selection_strategy: SelectionStrategy,
    pub(super) require_final_inputs: bool,
    pub(super) preserve_output_order: bool,
    pub(super) change_to_first_input: bool,
    /// Special transaction payload for Dash-specific transactions
    pub(super) special_payload: Option<TransactionPayload>,
    /// Outpoints a funding account holds locked, such as masternode
    /// collateral, captured by `add_funding`. Coin selection never sees them,
    /// whether the account offered them or `add_inputs` seeded them, before
    /// the funding call or after it: see [`Self::build`].
    pub(super) locked: HashSet<OutPoint>,
}

impl BuildRequest {
    pub(super) fn new() -> Self {
        Self {
            inputs: Vec::new(),
            change_addr: None,
            outputs: Vec::new(),
            fee_rate: FeeRate::normal(),
            current_height: 0,
            selection_strategy: SelectionStrategy::BranchAndBound,
            require_final_inputs: false,
            preserve_output_order: false,
            change_to_first_input: false,
            special_payload: None,
            locked: HashSet::new(),
        }
    }

    /// This request with non-final coins as candidates too.
    pub(super) fn with_waiting_coins(&self) -> Self {
        let mut request = self.clone();
        request.require_final_inputs = false;
        request
    }

    /// Takes in what the funding `account` brings: candidates, locked coins, and a change address if
    /// there is none yet. `reserved` are the coins other builds have reserved in it. Returns the
    /// coins this build has to reserve there if it selects them.
    pub(super) fn take_funding(
        &mut self,
        account: &mut ManagedCoreFundsAccount,
        key_source: &KeySource,
        reserved: &HashSet<OutPoint>,
        wanted: &Wanted,
    ) -> HashSet<OutPoint> {
        let present = outpoints_of(&self.inputs);
        let funding = funding_from(&account.utxos, reserved, &present, wanted);
        for outpoint in funding.locked {
            self.locked.insert(outpoint);
        }
        self.inputs.extend(funding.candidates);
        if self.change_addr.is_none() {
            if let Some(Ok(address)) = account.unused_change_address(key_source) {
                self.change_addr = Some(address);
            }
        }
        funding.owned
    }

    /// Refuses a request without outputs or with more data carriers than are relayed.
    pub(super) fn check(&self) -> Result<(), BuilderError> {
        let op_return_outputs = count_op_returns(&self.outputs);
        if let Some(TransactionPayload::AssetLockPayloadType(p)) = &self.special_payload {
            if p.credit_outputs.is_empty() {
                return Err(BuilderError::NoOutputs);
            }
            // The burn output replaces the caller's outputs, so a memo would be dropped.
            if op_return_outputs > 0 {
                return Err(BuilderError::OpReturnOnAssetLock);
            }
        } else if self.outputs.is_empty() && self.special_payload.is_none() {
            return Err(BuilderError::NoOutputs);
        }
        if op_return_outputs > MAX_STANDARD_OP_RETURN_OUTPUTS {
            return Err(BuilderError::TooManyOpReturnOutputs {
                count: op_return_outputs,
                max: MAX_STANDARD_OP_RETURN_OUTPUTS,
            });
        }
        Ok(())
    }

    /// [`Self::build`] without the coins that other builds hold, as each funding account reports
    /// them.
    pub(super) fn build_around(
        self,
        held: Vec<HashSet<OutPoint>>,
    ) -> Result<(Transaction, Vec<Utxo>), BuilderError> {
        self.build(&all_held(held))
    }

    /// Selects inputs and builds the unsigned transaction, without reserving them. `reserved`
    /// holds the outpoints other builds have reserved in the funding accounts.
    pub(super) fn build(
        mut self,
        reserved: &HashSet<OutPoint>,
    ) -> Result<(Transaction, Vec<Utxo>), BuilderError> {
        // A drain (`All`) never emits change; drop the change address before sizing so the fee
        // estimate doesn't include a phantom (~34-byte) change output.
        let drains = matches!(self.selection_strategy, SelectionStrategy::All);
        if drains {
            self.change_addr = None;
            self.change_to_first_input = false;
        }
        let total_output = self.requested();
        self.inputs = self.offered(reserved);

        // Must match `calculate_base_size`, including the conservative VIN0 routing-script size.
        let change_output_size = self.estimated_change_output_size();
        let base_size = self.calculate_base_size();
        let selection = match CoinSelector::new(self.selection_strategy).select_from(
            spendable(&self.inputs, self.current_height),
            total_output,
            self.fee_rate,
            base_size,
            change_output_size,
        ) {
            Ok(selection) => selection,
            Err(e) => return Err(BuilderError::CoinSelection(e)),
        };
        self.check_size(selection.selected.len(), base_size)?;

        let total_input = total_value(&selection.selected);
        let fee = selection.estimated_fee;
        if total_input < total_output + fee {
            return Err(BuilderError::InsufficientFunds {
                available: total_input,
                required: total_output + fee,
            });
        }

        let selected = sorted_inputs(selection.selected);
        if drains {
            // Drain: the single VALUE-CARRYING output takes the whole balance minus fee (the
            // caller's amount is ignored); no change.
            let drained = total_input.saturating_sub(fee);
            if drained == 0 {
                return Err(BuilderError::InsufficientFunds {
                    available: total_input,
                    required: fee,
                });
            }
            self.drain_to_output(drained)?;
        } else {
            let change = total_input.saturating_sub(total_output).saturating_sub(fee);
            self.settle_outputs(total_output);
            if change > dust_threshold(change_output_size) {
                let script_pubkey = self.change_script(&selected)?;
                self.outputs.push(TxOut {
                    value: change,
                    script_pubkey,
                });
            }
        }
        Ok((self.into_transaction(&selected), selected))
    }

    /// What the transaction pays out. For AssetLock the on-chain spend equals the OP_RETURN burn,
    /// which mirrors the sum of the credit_outputs carried in the payload. For every other tx
    /// type, it's just the sum of user-provided outputs.
    fn requested(&self) -> u64 {
        match &self.special_payload {
            Some(TransactionPayload::AssetLockPayloadType(p)) => total_output(&p.credit_outputs),
            _ => total_output(&self.outputs),
        }
    }

    fn is_asset_lock(&self) -> bool {
        matches!(self.special_payload, Some(TransactionPayload::AssetLockPayloadType(_)))
    }

    /// The inputs a selection may use. Every UTXO a funding account offers is unreserved, but a
    /// seeded one need not be: `add_inputs` consults neither the reservation sets nor the
    /// accounts' locks, and may run after the funding call. Drop those here, just before
    /// selection, so no path into the builder can spend an outpoint another in-flight build holds
    /// or one the wallet has locked, such as masternode collateral.
    fn offered(&self, reserved: &HashSet<OutPoint>) -> Vec<Utxo> {
        let mut offered = Vec::new();
        for coin in &self.inputs {
            if self.may_spend(coin, reserved) {
                offered.push(coin.clone());
            }
        }
        offered
    }

    fn may_spend(&self, coin: &Utxo, reserved: &HashSet<OutPoint>) -> bool {
        (!self.require_final_inputs || coin.is_confirmed || coin.is_instantlocked)
            && !reserved.contains(&coin.outpoint)
            && !self.locked.contains(&coin.outpoint)
    }

    /// Refuses a transaction of `count` inputs that would not be relayed.
    fn check_size(&self, count: usize, base_size: usize) -> Result<(), BuilderError> {
        let is_asset_lock = self.is_asset_lock();
        let max = if is_asset_lock {
            MAX_STANDARD_ASSET_LOCK_INPUTS
        } else {
            MAX_STANDARD_TX_INPUTS
        };
        if count > max {
            return Err(BuilderError::TooManyInputs {
                count,
                max,
            });
        }
        if is_asset_lock {
            // `TX_INPUT_SIZE` bounds a signed P2PKH input, so this bounds the signed size.
            let size = base_size + count * TX_INPUT_SIZE;
            if size > MAX_STANDARD_ASSET_LOCK_SIZE {
                return Err(BuilderError::TransactionTooLarge {
                    size,
                    max: MAX_STANDARD_ASSET_LOCK_SIZE,
                });
            }
        }
        Ok(())
    }

    /// Replaces the caller's outputs with the burn if this is an asset lock.
    fn settle_outputs(&mut self, burned: u64) {
        if self.is_asset_lock() {
            self.outputs = vec![burn_output(burned)];
        }
    }

    /// Pays `drained` to the only output that carries value.
    ///
    /// Zero-value data carriers ride along with a drain. A MAYAChain deposit is the
    /// motivating case: the memo MUST be on-chain as an OP_RETURN beside the vault
    /// output, so refusing every second output made "swap my whole balance" impossible
    /// to express — callers had to guess the fee, subtract it themselves and send an
    /// explicit amount, which under-pays the destination whenever the guess is low.
    /// Data outputs claim none of the drained balance, and `effective_outputs_size`
    /// already prices their bytes into the fee, so the drain arithmetic is unchanged.
    ///
    /// An asset lock is the exception: ITS single output IS an OP_RETURN (the burn
    /// mirroring the payload credits), so it stays the value carrier. Its payload's credit
    /// output takes the drained amount too: a burn that differs from the credit sum is
    /// consensus-invalid.
    fn drain_to_output(&mut self, drained: u64) -> Result<(), BuilderError> {
        if self.is_asset_lock() {
            self.outputs = vec![burn_output(drained)];
            self.special_payload = drain_to_credit(self.special_payload.take(), drained)?;
            return Ok(());
        }
        if has_valued_op_return(&self.outputs) {
            return Err(invalid(
                "SelectionStrategy::All requires OP_RETURN outputs to be zero-value: a data \
                 carrier with a value would claim part of the drained balance",
            ));
        }
        match only_carrier(&self.outputs) {
            Some(index) => {
                self.outputs[index].value = drained;
                Ok(())
            }
            None => Err(invalid(
                "SelectionStrategy::All requires exactly one spendable output (the \
                 destination); only zero-value OP_RETURN data outputs may accompany it",
            )),
        }
    }

    /// The script change goes to when `selected`, in transaction order, is spent.
    fn change_script(&self, selected: &[Utxo]) -> Result<ScriptBuf, BuilderError> {
        if !self.change_to_first_input {
            return match &self.change_addr {
                Some(address) => Ok(address.script_pubkey()),
                None => Err(BuilderError::NoChangeAddress),
            };
        }
        if selected.is_empty() {
            return Err(BuilderError::NoInputs);
        }
        let first = &selected[0].address;
        let foreign = match &self.change_addr {
            Some(address) => !addresses_share_network(first, address),
            None => false,
        };
        if foreign {
            return Err(invalid(
                "Input-derived change address network does not match configured change address",
            ));
        }
        Ok(first.script_pubkey())
    }

    /// The unsigned transaction spending `selected` into this request's outputs.
    fn into_transaction(self, selected: &[Utxo]) -> Transaction {
        let output = if self.preserve_output_order || self.is_asset_lock() {
            self.outputs
        } else {
            sorted_outputs(self.outputs)
        };
        Transaction {
            version: 3,
            lock_time: 0,
            input: spending(selected),
            output,
            special_transaction_payload: self.special_payload,
        }
    }

    /// Effective `tx.output` count: for AssetLock the only on-chain output is
    /// the OP_RETURN burn (credit outputs live in the payload), otherwise it's
    /// the user-provided outputs.
    fn effective_outputs_count(&self) -> usize {
        if self.is_asset_lock() {
            1
        } else {
            self.outputs.len()
        }
    }

    fn should_estimate_change_output(&self) -> bool {
        self.change_addr.is_some() || self.change_to_first_input
    }

    pub(super) fn estimated_change_output_size(&self) -> usize {
        if self.change_to_first_input {
            // Coin selection may choose any spendable input, then BIP-69 determines VIN0.
            // Reserve the largest eligible routing script so every possible winner is covered.
            largest_output_size(&self.inputs, self.current_height)
        } else {
            match &self.change_addr {
                Some(address) => serialized_script_output_size(&address.script_pubkey()),
                None => 0,
            }
        }
    }

    fn effective_outputs_size(&self) -> usize {
        if self.is_asset_lock() {
            // The asset-lock burn output is sized at the flat TX_OUTPUT_SIZE rather than its
            // real ~11 serialized bytes. The real size is smaller, so this over-estimates and
            // over-pays slightly — deliberately kept identical to the pre-OP_RETURN behaviour
            // so identity funding fees do not move as a side effect of Maya support.
            TX_OUTPUT_SIZE
        } else {
            serialized_outputs_size(&self.outputs)
        }
    }

    /// Calculate the base transaction size excluding inputs
    /// Based on dashsync/DashSync/shared/Models/Transactions/Base/DSTransaction.m
    pub(super) fn calculate_base_size(&self) -> usize {
        // Base: version (2) + type (2) + locktime (4) = 8 bytes
        let mut size = 8;

        // Add varint for input count (will be added later, typically 1 byte)
        size += 1;

        // Add varint for output count
        let mut outputs_count = self.effective_outputs_count();
        if self.should_estimate_change_output() {
            outputs_count += 1;
        }
        size += varint_size(outputs_count);

        // Add serialized output sizes. A P2PKH output still measures TX_OUTPUT_SIZE;
        // non-standard outputs such as OP_RETURN are sized from their real script.
        size += self.effective_outputs_size();

        // Add change using the actual configured script size, or the largest eligible input
        // script when change will be routed to VIN0.
        if self.should_estimate_change_output() {
            size += self.estimated_change_output_size();
        }

        // Add special payload size if present. The fee is fixed here from the placeholder's
        // signed-size bound, which a `set_payload_finalizer` payload may not exceed.
        if let Some(payload) = &self.special_payload {
            let payload_size = payload.max_signed_size();

            // Add varint for payload length
            size += varint_size(payload_size) + payload_size;
        }

        size
    }
}

/// What a funding account brings to a build.
struct Funding {
    /// Coins that become candidates.
    candidates: Vec<Utxo>,
    /// Every unreserved UTXO this account owns that ends up in the candidate
    /// pool — including one pre-seeded by `add_inputs` — so that if selection
    /// picks it, THIS account reserves it. Recording only the UTXOs added
    /// here would leave a pre-seeded input unreserved and free for a
    /// concurrent build to select.
    owned: HashSet<OutPoint>,
    /// The account's locked coins. [`BuildRequest::build`] drops every outpoint
    /// recorded here, so a locked coin is not spent through a copy seeded by
    /// `add_inputs` either: such a copy carries whatever lock flag it was
    /// cloned with.
    locked: Vec<OutPoint>,
}

/// Sorts the `coins` of a funding account. Coins `reserved` by another build bring nothing; of the
/// others, those in `wanted` that the build does not hold already (`present`) become candidates.
///
/// An outpoint the builder already holds — seeded by `add_inputs`, or
/// offered by an earlier `add_funding` of an overlapping account — must
/// not become a second candidate for the SAME outpoint. Coin selection
/// does not deduplicate (and `SelectionStrategy::All` takes every
/// candidate), so a duplicate would be spent twice in one transaction and
/// Core rejects duplicate prevouts.
fn funding_from(
    coins: &BTreeMap<OutPoint, Utxo>,
    reserved: &HashSet<OutPoint>,
    present: &HashSet<OutPoint>,
    wanted: &Wanted,
) -> Funding {
    let mut funding = Funding {
        candidates: Vec::new(),
        owned: HashSet::new(),
        locked: Vec::new(),
    };
    for coin in coins.values() {
        if coin.is_locked {
            funding.locked.push(coin.outpoint);
        }
        if !reserved.contains(&coin.outpoint) {
            funding.owned.insert(coin.outpoint);
            if !present.contains(&coin.outpoint) && wanted.contains(&coin.outpoint) {
                funding.candidates.push(coin.clone());
            }
        }
    }
    funding
}

/// Which coins of a funding account a build asks for.
pub(super) enum Wanted {
    All,
    None,
    Only(HashSet<OutPoint>),
}

impl Wanted {
    fn contains(&self, outpoint: &OutPoint) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Only(outpoints) => outpoints.contains(outpoint),
        }
    }
}

fn outpoints_of(coins: &[Utxo]) -> HashSet<OutPoint> {
    let mut outpoints = HashSet::new();
    for coin in coins {
        outpoints.insert(coin.outpoint);
    }
    outpoints
}

/// The outpoints of `selected` that `owned` holds, in order.
pub(super) fn owned_among(selected: &[Utxo], owned: &HashSet<OutPoint>) -> Vec<OutPoint> {
    let mut outpoints = Vec::new();
    for coin in selected {
        if owned.contains(&coin.outpoint) {
            outpoints.push(coin.outpoint);
        }
    }
    outpoints
}

/// What `outputs` leave of `total_input`.
pub(super) fn left_over(total_input: u64, outputs: &[TxOut]) -> u64 {
    total_input.saturating_sub(total_output(outputs))
}

fn all_held(held: Vec<HashSet<OutPoint>>) -> HashSet<OutPoint> {
    let mut all = HashSet::new();
    for account in held {
        all = both(all, account);
    }
    all
}

fn both(mut left: HashSet<OutPoint>, right: HashSet<OutPoint>) -> HashSet<OutPoint> {
    left.extend(right);
    left
}

/// Puts each script at the input of its position.
pub(super) fn put_signatures(mut tx: Transaction, script_sigs: Vec<ScriptBuf>) -> Transaction {
    for (index, script_sig) in script_sigs.into_iter().enumerate() {
        tx.input[index].script_sig = script_sig;
    }
    tx
}

/// What `tx` pays to the network when it spends `inputs`.
pub(super) fn fee_paid(inputs: &[Utxo], outputs: &[TxOut]) -> u64 {
    total_value(inputs).saturating_sub(total_output(outputs))
}

/// The value of the coins that are neither confirmed nor InstantSend-locked.
pub(super) fn waiting_value(coins: &[Utxo]) -> u64 {
    let mut waiting = 0;
    for coin in coins {
        if !coin.is_confirmed && !coin.is_instantlocked {
            waiting += coin.value();
        }
    }
    waiting
}

fn spendable(coins: &[Utxo], current_height: u32) -> Vec<Utxo> {
    let mut spendable = Vec::new();
    for coin in coins {
        if coin.is_spendable(current_height) {
            spendable.push(coin.clone());
        }
    }
    spendable
}

fn spending(coins: &[Utxo]) -> Vec<TxIn> {
    let mut inputs = Vec::new();
    for coin in coins {
        inputs.push(unsigned_input(coin.outpoint));
    }
    inputs
}

fn unsigned_input(previous_output: OutPoint) -> TxIn {
    TxIn {
        previous_output,
        script_sig: ScriptBuf::new(),
        sequence: 0xffffffff, // Dash doesn't use RBF, so we use the standard sequence number
        witness: Witness::new(),
    }
}

fn burn_output(value: u64) -> TxOut {
    TxOut {
        value,
        script_pubkey: ScriptBuf::new_op_return(&[]),
    }
}

fn total_output(outputs: &[TxOut]) -> u64 {
    let mut total = 0;
    for output in outputs {
        total += output.value;
    }
    total
}

fn count_op_returns(outputs: &[TxOut]) -> usize {
    let mut count = 0;
    for output in outputs {
        if is_op_return(output) {
            count += 1;
        }
    }
    count
}

fn has_valued_op_return(outputs: &[TxOut]) -> bool {
    let mut found = false;
    for output in outputs {
        if is_op_return(output) && output.value != 0 {
            found = true;
        }
    }
    found
}

/// The index of the output that is not a data carrier, if there is exactly one.
fn only_carrier(outputs: &[TxOut]) -> Option<usize> {
    let mut carrier = None;
    let mut count = 0;
    let mut index = 0;
    while index < outputs.len() {
        if !is_op_return(&outputs[index]) {
            carrier = Some(index);
            count += 1;
        }
        index += 1;
    }
    if count == 1 {
        carrier
    } else {
        None
    }
}

fn is_op_return(output: &TxOut) -> bool {
    output.script_pubkey.is_op_return()
}

/// `payload` with its only credit output worth `drained`, if it is an asset lock's.
fn drain_to_credit(
    payload: Option<TransactionPayload>,
    drained: u64,
) -> Result<Option<TransactionPayload>, BuilderError> {
    match payload {
        Some(TransactionPayload::AssetLockPayloadType(mut asset_lock)) => {
            if asset_lock.credit_outputs.len() != 1 {
                return Err(invalid(
                    "SelectionStrategy::All with an asset-lock payload requires exactly one \
                     credit output",
                ));
            }
            asset_lock.credit_outputs[0].value = drained;
            Ok(Some(TransactionPayload::AssetLockPayloadType(asset_lock)))
        }
        payload => Ok(payload),
    }
}

fn invalid(message: &str) -> BuilderError {
    BuilderError::InvalidData(message.into())
}

/// BIP-69: Sort inputs by transaction hash and then by output index.
fn sorted_inputs(mut coins: Vec<Utxo>) -> Vec<Utxo> {
    coins.sort_by(|a, b| {
        let tx_hash_a = a.outpoint.txid.to_byte_array();
        let tx_hash_b = b.outpoint.txid.to_byte_array();

        match tx_hash_a.cmp(&tx_hash_b) {
            Ordering::Equal => a.outpoint.vout.cmp(&b.outpoint.vout),
            other => other,
        }
    });
    coins
}

/// BIP-69: Sort outputs by amount first, then by scriptPubKey
/// lexicographically.
fn sorted_outputs(mut outputs: Vec<TxOut>) -> Vec<TxOut> {
    outputs.sort_by(|a, b| match a.value.cmp(&b.value) {
        Ordering::Equal => a.script_pubkey.as_bytes().cmp(b.script_pubkey.as_bytes()),
        other => other,
    });
    outputs
}

fn addresses_share_network(left: &Address, right: &Address) -> bool {
    // Checked addresses retain their encoded network prefix, not a unique Network value:
    // legacy testnet/devnet/regtest addresses intentionally share one prefix. Treat two
    // addresses as compatible when at least one supported network accepts both encodings.
    [Network::Mainnet, Network::Testnet, Network::Devnet, Network::Regtest].into_iter().any(
        |network| {
            left.as_unchecked().is_valid_for_network(network)
                && right.as_unchecked().is_valid_for_network(network)
        },
    )
}

/// Dust threshold for an output of `output_size` serialized bytes, mirroring Dash Core's
/// `GetDustThreshold`: the output is dust when spending it would cost more than a third of
/// its value at the dust relay fee, i.e. `3 * (output_size + 148)` duffs for the 148-byte
/// P2PKH input that would spend it.
///
/// The flat 546 this replaces is exactly this formula for a 34-byte P2PKH output, so nothing
/// moves for the ordinary path. It matters for `change_to_first_input`, where change is
/// routed to whatever script VIN0 uses, such as a 32-byte P2SH output with a 540-duff
/// threshold.
pub(super) fn dust_threshold(output_size: usize) -> u64 {
    3 * (output_size as u64 + 148)
}

/// Calculate varint size for a given number
pub(super) fn varint_size(n: usize) -> usize {
    if n <= 0xFC {
        1
    } else if n <= 0xFFFF {
        3
    } else if n <= 0xFFFFFFFF {
        5
    } else {
        9
    }
}

fn serialized_outputs_size(outputs: &[TxOut]) -> usize {
    let mut size = 0;
    for output in outputs {
        size += serialized_script_output_size(&output.script_pubkey);
    }
    size
}

/// The largest output an unspent coin's own script makes, or a P2PKH output without any.
fn largest_output_size(coins: &[Utxo], current_height: u32) -> usize {
    let mut largest = 0;
    for coin in coins {
        if coin.is_spendable(current_height) {
            let size = serialized_script_output_size(&coin.address.script_pubkey());
            if size > largest {
                largest = size;
            }
        }
    }
    if largest == 0 {
        CHANGE_OUTPUT_SIZE
    } else {
        largest
    }
}

pub(super) fn serialized_script_output_size(script_pubkey: &ScriptBuf) -> usize {
    let script_len = script_pubkey.as_bytes().len();
    8 + varint_size(script_len) + script_len
}
