//! Managed core funds account: keys-account state plus balance, UTXOs, and spent outpoints.
//!
//! Composed of an inner [`ManagedCoreKeysAccount`] (which carries the address
//! pools, transactions and network) plus the funds-specific
//! bookkeeping needed for accounts that hold and spend Dash directly
//! (Standard, CoinJoin, DashPay).
//!
//! Shared address-pool / key-derivation behavior is provided by
//! [`ManagedAccountTrait`] default methods; only the funds-specific pieces
//! (balance, UTXO updates, transaction recording, the Standard-account
//! receive/change paths) live here as inherent methods.

#[cfg(feature = "bls")]
use crate::account::BLSAccount;
#[cfg(feature = "eddsa")]
use crate::account::EdDSAAccount;
use crate::account::TransactionRecord;
use crate::error::Error;
use crate::managed_account::address_pool;
use crate::managed_account::managed_account_trait::ManagedAccountTrait;
use crate::managed_account::managed_account_type::ManagedAccountType;
use crate::managed_account::managed_core_keys_account::ManagedCoreKeysAccount;
use crate::managed_account::reservation::{ReservationSet, ReservationToken};
#[cfg(not(feature = "keep-finalized-transactions"))]
use crate::managed_account::transaction_record::TransactionDirection;
use crate::managed_account::transaction_record::{
    add_checked, in_range, output_address, InputDetail, OutputDetail,
};
use crate::transaction_checking::account_checker::{address_set, OwnedAddresses};
use crate::transaction_checking::transaction_router::TransactionType;
use crate::transaction_checking::{AccountMatch, TransactionContext};
use crate::utxo::Utxo;
use crate::wallet::balance::WalletCoreBalance;
use crate::wallet::managed_wallet_info::wallet_info_interface::Truncation;
use crate::{ExtendedPubKey, Network};
use dashcore::blockdata::transaction::OutPoint;
use dashcore::prelude::CoreBlockHeight;
use dashcore::{Address, Transaction, TxIn, TxOut, Txid};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Managed core funds account with mutable state including balance and UTXOs.
///
/// Wraps a [`ManagedCoreKeysAccount`] (the shared address-pool / transaction
/// state) and adds the funds-specific bookkeeping used by accounts that hold
/// and spend Dash directly (Standard, CoinJoin, DashPay).
///
/// Most read/write surface comes from [`ManagedAccountTrait`] default methods
/// — which delegate to the inner keys account via the primitive accessors —
/// so this struct only carries the funds-specific inherent methods (transaction
/// recording, the Standard-account receive/change paths, etc.). The
/// funds-specific state (`balance`, `utxos`) is reachable as a public field
/// directly.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct ManagedCoreFundsAccount {
    /// Shared keys-account state (address pools, transactions, network).
    keys: ManagedCoreKeysAccount,
    /// Account balance information
    pub balance: WalletCoreBalance,
    /// UTXO set for this account
    pub utxos: BTreeMap<OutPoint, Utxo>,
    /// Outpoints spent by recorded transactions.
    /// Rebuilt from `transactions` during deserialization.
    #[cfg_attr(feature = "serde", serde(skip_serializing))]
    spent_outpoints: HashSet<OutPoint>,
    /// Ours, but spent before the funding arrived, so never in `utxos` (#649).
    /// Input matching falls back to these.
    pub(crate) spent_before_funded: BTreeMap<OutPoint, Utxo>,
    /// Ours, but kept out of `utxos` by a wallet-level spent-output claim
    /// alone (`ManagedWalletInfo::spent_claims`). Input matching falls back to
    /// these, so that the spender the claim stands for resolves its input
    /// when it arrives. Not a guard: an entry goes with its claim, and is not
    /// serialized.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) claim_guarded_outputs: BTreeMap<OutPoint, Utxo>,
    /// The UTXOs removed by each spend not yet chainlocked, so a fork that drops
    /// the spend can put them back. Input matching falls back to these, so the
    /// spender still matches this account when it is seen again.
    pub(crate) unsettled_spends: BTreeMap<Txid, Vec<Utxo>>,
    /// Outpoints reserved by in-flight transaction builds so concurrent builds
    /// do not select the same UTXO before the first build's transaction is
    /// processed. Empty after a restart, where chain and mempool sync
    /// re-establish which coins are spent.
    #[cfg_attr(feature = "serde", serde(skip))]
    reservations: ReservationSet,
}

/// Flags the transaction crediting an output sets on its coin.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CreditContext {
    pub confirmed: bool,
    pub instant_locked: bool,
    pub trusted: bool,
}

/// What [`ManagedCoreFundsAccount::apply_abandon`] removed from one account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AbandonRemoval {
    /// UTXOs the abandoned transactions had contributed.
    pub utxos: usize,
    /// Transaction records actually dropped — a txid the account never held
    /// removes nothing.
    pub records: usize,
}

/// What [`ManagedCoreFundsAccount::drop_conflicted_transactions`] removed
/// from one account.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConflictSweep {
    /// Loser txids removed from this account.
    pub txids: Vec<Txid>,
    /// Outpoints released from `spent_outpoints` as a side effect: inputs
    /// the removed losers claimed that no surviving record claims too. See
    /// [`ManagedCoreFundsAccount::release_spent_marks`] — this is exactly
    /// its return value, carried out so a caller mirroring wallet state can
    /// learn which coins actually came free without redoing the
    /// freed-versus-still-spent comparison itself.
    pub released_outpoints: Vec<OutPoint>,
    /// The coins the removed losers had taken out of `utxos`, as they were then. Those released
    /// are unspent again.
    pub taken: Vec<Utxo>,
}

impl ManagedCoreFundsAccount {
    /// Create a new managed funds account
    pub fn new(managed_account_type: ManagedAccountType, network: Network) -> Self {
        Self {
            keys: ManagedCoreKeysAccount::new(managed_account_type, network),
            balance: WalletCoreBalance::default(),
            utxos: BTreeMap::new(),
            spent_outpoints: HashSet::new(),
            spent_before_funded: BTreeMap::new(),
            claim_guarded_outputs: BTreeMap::new(),
            unsettled_spends: BTreeMap::new(),
            reservations: ReservationSet::default(),
        }
    }

    /// Create a `ManagedCoreFundsAccount` from an [`Account`](super::super::Account).
    pub fn from_account(account: &super::super::Account) -> Result<Self, Error> {
        let keys = ManagedCoreKeysAccount::from_account(account)?;
        Ok(Self::wrap(keys))
    }

    /// Create a `ManagedCoreFundsAccount` from a [`BLSAccount`].
    #[cfg(feature = "bls")]
    pub fn from_bls_account(account: &BLSAccount) -> Result<Self, Error> {
        ManagedCoreKeysAccount::from_bls_account(account).map(Self::wrap)
    }

    /// Create a `ManagedCoreFundsAccount` from an [`EdDSAAccount`].
    #[cfg(feature = "eddsa")]
    pub fn from_eddsa_account(account: &EdDSAAccount) -> Result<Self, Error> {
        ManagedCoreKeysAccount::from_eddsa_account(account).map(Self::wrap)
    }

    fn wrap(keys: ManagedCoreKeysAccount) -> Self {
        Self {
            keys,
            balance: WalletCoreBalance::default(),
            utxos: BTreeMap::new(),
            spent_outpoints: HashSet::new(),
            spent_before_funded: BTreeMap::new(),
            claim_guarded_outputs: BTreeMap::new(),
            unsettled_spends: BTreeMap::new(),
            reservations: ReservationSet::default(),
        }
    }

    /// Reservation set tracking outpoints chosen by in-flight transaction
    /// builds, consulted by coin selection so concurrent builds do not pick the
    /// same UTXO.
    ///
    /// The reservation is only effective when each build runs `set_funding`
    /// through `assemble_unsigned` under a single uninterrupted hold of the
    /// wallet lock. If two builds interleave between observing the UTXO set and
    /// reserving their inputs, both can see the same UTXO as free and select it.
    pub(crate) fn reservations(&self) -> &ReservationSet {
        &self.reservations
    }

    /// Release the reservations held for `tx`'s inputs. Call this when a built
    /// transaction will not be broadcast, e.g. the user cancelled, so its inputs
    /// become selectable again immediately instead of waiting out the TTL
    /// backstop. Broadcast transactions release on their own once the spend is
    /// processed back into the wallet, so this is only for abandoned builds.
    pub fn release_reservation(&self, tx: &Transaction) {
        self.reservations.release(tx.input.iter().map(|input| &input.previous_output));
    }

    /// Owner-guarded release of `tx`'s input reservations: releases an input
    /// only if it is *still owned by* `token`, the [`ReservationToken`] returned
    /// when this build reserved its inputs (from
    /// [`build_unsigned_reserved`]/[`build_signed_reserved`]).
    ///
    /// This is the release a caller must use when it abandons a transaction
    /// *after having `.await`ed something* between reserving and releasing —
    /// above all the platform broadcast path — never the unconditional
    /// [`Self::release_reservation`]. See `ReservationSet::release_if_owner` for
    /// the release/re-reserve race this closes and why the owner check must live
    /// inside key-wallet (`dashpay/platform#4185`).
    ///
    /// [`build_unsigned_reserved`]: crate::wallet::managed_wallet_info::transaction_builder::TransactionBuilder::build_unsigned_reserved
    /// [`build_signed_reserved`]: crate::wallet::managed_wallet_info::transaction_builder::TransactionBuilder::build_signed_reserved
    pub fn release_reservation_if_owner(&self, tx: &Transaction, token: ReservationToken) {
        let outpoints: Vec<OutPoint> = tx.input.iter().map(|input| input.previous_output).collect();
        self.reservations.release_if_owner(&outpoints, token);
    }

    /// Get a reference to the inner keys-account state.
    pub fn keys(&self) -> &ManagedCoreKeysAccount {
        &self.keys
    }

    /// Get a mutable reference to the inner keys-account state.
    pub fn keys_mut(&mut self) -> &mut ManagedCoreKeysAccount {
        &mut self.keys
    }

    /// Check if an outpoint was spent by a previously recorded transaction.
    pub(crate) fn is_outpoint_spent(&self, outpoint: &OutPoint) -> bool {
        self.spent_outpoints.contains(outpoint)
    }

    /// Sets the lock flag of the coins among `outpoints` to whether `locked` names them. Returns
    /// whether any flag changed.
    pub(crate) fn set_lock_flags(
        &mut self,
        outpoints: &[OutPoint],
        locked: &BTreeSet<OutPoint>,
    ) -> bool {
        let mut any_changed = false;
        for outpoint in outpoints {
            if let Some(mut coin) = self.utxos.remove(outpoint) {
                let changed = coin.set_locked(locked.contains(outpoint));
                any_changed = any_changed || changed;
                self.utxos.insert(*outpoint, coin);
            }
        }
        any_changed
    }

    /// The coins whose lock flag is not whether `locked` names them.
    pub(crate) fn stale_lock_flags(&self, locked: &BTreeSet<OutPoint>) -> Vec<OutPoint> {
        let mut stale = Vec::new();
        for coin in self.utxos.values() {
            if coin.is_locked != locked.contains(&coin.outpoint) {
                stale.push(coin.outpoint);
            }
        }
        stale
    }

    /// Whether a spend no ChainLock settled yet holds `outpoint`.
    fn keeps_under_spend(&self, outpoint: &OutPoint) -> bool {
        let mut held = self.unsettled_spends.values();
        let mut coins = held.next();
        while misses(coins, outpoint) {
            coins = held.next();
        }
        coins.is_some()
    }

    /// Whether the account holds `outpoint` as a UTXO or keeps it aside as
    /// spent or claimed, to take it back if that spend or claim goes away.
    pub(crate) fn holds_or_keeps_aside(&self, outpoint: &OutPoint) -> bool {
        self.utxos.contains_key(outpoint)
            || self.spent_before_funded.contains_key(outpoint)
            || self.claim_guarded_outputs.contains_key(outpoint)
            || self.keeps_under_spend(outpoint)
    }

    /// Fill `claim_guarded_outputs` for a claim restored after its funding:
    /// the account holds the funding transaction's full record, the output
    /// pays one of its addresses, and the outpoint is neither in `utxos` nor
    /// marked by a record of this account.
    pub(crate) fn keep_recorded_output_for_claim(&mut self, outpoint: &OutPoint) {
        if self.utxos.contains_key(outpoint) || self.spent_outpoints.contains(outpoint) {
            return;
        }
        let Some(record) = self.keys.transactions.get(&outpoint.txid) else {
            return;
        };
        let Some(output) = record.transaction.output.get(outpoint.vout as usize) else {
            return;
        };
        let Ok(address) = Address::from_script(&output.script_pubkey, self.keys.network) else {
            return;
        };
        if !self.keys.managed_account_type.contains_address(&address) {
            return;
        }
        let coin = Utxo::new(
            *outpoint,
            output.clone(),
            address,
            record.context.height_or_zero(),
            record.transaction.is_coin_base(),
        );
        self.claim_guarded_outputs.insert(*outpoint, coin);
    }

    /// The recorded transaction spending `outpoint`, unless a ChainLock made it
    /// final and no fork can drop it.
    fn unsettled_spender_of(&self, outpoint: &OutPoint) -> Option<Txid> {
        let mut records = self.keys.transactions.values();
        let mut record = records.next();
        while passes_over(record, outpoint) {
            record = records.next();
        }
        match record {
            Some(record) if !record.context.is_chain_locked() => Some(record.txid),
            _ => None,
        }
    }

    /// Collect the outpoints among `tx`'s inputs that this account holds as a
    /// final UTXO — confirmed, InstantSend-locked, or trusted.
    ///
    /// Used at the wallet level to assemble the cross-account parent view that
    /// [`Self::record_transaction`] needs: one account cannot tell whether a
    /// pooled transaction's other inputs are ours, but the wallet can ask every
    /// account and union the answers.
    pub(crate) fn collect_final_parents(&self, tx: &Transaction, into: &mut BTreeSet<OutPoint>) {
        for input in &tx.input {
            if self.utxos.get(&input.previous_output).is_some_and(|parent| {
                parent.is_confirmed || parent.is_instantlocked || parent.is_trusted
            }) {
                into.insert(input.previous_output);
            }
        }
    }

    /// Take in `output`, an output paying one of this account's addresses,
    /// the same way whether a processed transaction or
    /// `ManagedWalletInfo::restore_utxos` brings it, and return whether it was
    /// credited to `utxos`.
    ///
    /// An output already known spent is held back instead, as given: under
    /// its spender while this account has an unsettled record spending it,
    /// so a fork dropping the spend gives it back; in `spent_before_funded`
    /// when the spend was observed in an earlier-processed block
    /// (`observed_spent`, dashpay/rust-dashcore#649) or it is already held
    /// there. When `spent_claims` is given, an output it names that this
    /// account does not already hold is kept in `claim_guarded_outputs`.
    ///
    /// A credited output first gets its context flags from `context`, when given.
    /// It then
    /// keeps the InstantSend lock and trust of any copy it replaces, the
    /// account's own or one of `copies` another account held, and takes their
    /// coin lock in place of its own, and it leaves `claim_guarded_outputs`.
    pub(crate) fn take_in_output(
        &mut self,
        mut output: Utxo,
        mut copies: Vec<Utxo>,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: Option<&BTreeMap<OutPoint, Option<Txid>>>,
        context: Option<CreditContext>,
    ) -> bool {
        let outpoint = output.outpoint;
        // Check if this outpoint was already spent by a transaction we've seen.
        // This handles out-of-order block processing during rescan where a
        // spending transaction at a higher height may be processed before
        // the transaction that created the UTXO.
        // TODO: This is mostly needed for wallet rescan from storage with the
        //       there is a timing issue with event processing which might lead to
        //       invalid UTXO set / balances. There might be a way around it.
        if self.is_outpoint_spent(&outpoint) {
            log_skipped_output(&outpoint, "already spent by previously processed transaction");
            // Held under its spend, so a fork dropping the spend
            // gives it back.
            if let Some(spender) = self.unsettled_spender_of(&outpoint) {
                self.hold_under_spend(spender, output);
            }
            return false;
        }

        // #649 spend-first ordering: the spend was observed in an
        // earlier-processed block, so this output is genuinely spent
        // on-chain even though this account has never seen it before —
        // never insert it, so the record built below is born correct.
        if observed_spent.contains_key(&outpoint)
            || self.spent_before_funded.contains_key(&outpoint)
        {
            log_skipped_output(&outpoint, "already observed spent in an earlier-processed block");
            self.spent_before_funded.insert(outpoint, output);
            return false;
        }

        // Held back by a claim alone, so its spender is still to be
        // recorded: keep the output to resolve that input. Checked
        // after the observed spends, whose replay of the spending
        // block depends on `spent_before_funded`. A coin already
        // held is past guarding and goes on following its funding.
        let claimed = match spent_claims {
            Some(claims) => claims.contains_key(&outpoint),
            None => false,
        };
        if claimed && !self.utxos.contains_key(&outpoint) {
            log_skipped_output(&outpoint, "guarded by a spent-output claim");
            self.claim_guarded_outputs.insert(outpoint, output);
            return false;
        }

        if let Some(context) = context {
            output.is_confirmed = context.confirmed;
            output.is_instantlocked = context.instant_locked;
            output.is_trusted = context.trusted;
        }
        // Reprocessing (e.g. mempool→block) rebuilds this UTXO from
        // scratch, so carry forward flags that must not regress. An
        // InstantSend lock is permanent for a txid (DIP-0010) and
        // trust only ever settles, so both latch monotonically. A
        // coin lock follows the wallet's lock set, not chain context,
        // and is kept as-is. `is_confirmed` stays freshly derived so a
        // reorg can still downgrade it.
        if let Some(held) = self.utxos.get(&outpoint).cloned() {
            copies.push(held);
        }
        carry_forward_flags(&mut output, &copies);
        self.claim_guarded_outputs.remove(&outpoint);
        self.utxos.insert(outpoint, output);
        true
    }

    /// Keeps `output` under `spender`, for a fork that drops the spend.
    fn hold_under_spend(&mut self, spender: Txid, output: Utxo) {
        let mut held = self.unsettled_spends.remove(&spender).unwrap_or_default();
        held.push(output);
        self.unsettled_spends.insert(spender, held);
    }

    /// Add new UTXOs for received outputs, remove spent ones.
    ///
    /// Skips any output whose outpoint is already in `observed_spent` — it is
    /// spent on-chain (dashpay/rust-dashcore#649), so the record stays consistent.
    ///
    /// `spent_claims` is the wallet-level `ManagedWalletInfo::spent_claims`
    /// view: an output it names is kept in `claim_guarded_outputs` instead of
    /// being credited, unless the account already holds it as a UTXO.
    ///
    /// `external_final_parents` carries the wallet-level view of the inputs:
    /// outpoints that a *sibling* account of the same wallet holds as final.
    /// See [`Self::record_transaction`] for why a per-account view is not
    /// enough. An empty set degrades this to the account-local check.
    fn update_utxos(
        &mut self,
        tx: &Transaction,
        account_match: &AccountMatch,
        context: TransactionContext,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
        external_final_parents: &BTreeSet<OutPoint>,
    ) {
        // Update UTXOs only for spendable account types
        if !self.keys.tracks_funds() {
            return;
        }

        // Detect a trusted self-send, mirroring Bitcoin Core's
        // `CWalletTx::IsTrusted`: every input must spend one of our own
        // UTXOs that is itself final (confirmed, InstantSend-locked, or
        // trusted). Parent trust already carries the recursion, so one
        // level of lookup is transitive over the whole ancestry. The
        // spent parents are still present in `self.utxos` here because
        // they are only removed after the insert loop below. An unknown
        // or non-final parent denies trust, so funds that the network
        // may still drop never surface as confirmed.
        //
        // "Ours" is a wallet-level question, not an account-level one:
        // pooled funding (asset locks draw from BIP44 + BIP32 + the
        // DashPay contact-receiving accounts) routinely puts inputs
        // from a sibling account into a transaction whose change lands
        // here. Consulting only `self.utxos` would deny trust to our
        // own transfer and file its change under `unconfirmed`, so the
        // caller's wallet-wide view fills in the parents this account
        // cannot see.
        let all_inputs_final_and_ours =
            self.spends_only_final_coins(&tx.input, external_final_parents);

        let txid = tx.txid();

        // A transaction whose input a *block* already spent can never
        // confirm — unless this arrival is that block delivery itself.
        // The conflict sweep below only fires when the arriving
        // transaction is final, so without this the reverse order
        // (winner confirms, loser arrives afterwards as mempool)
        // credits the loser's outputs with nothing left to remove
        // them, and `is_spendable` would hand them to coin selection.
        let doomed_by_a_settled_spend = !context.confirmed()
            && !context.is_instant_send()
            && spends_any_of(&tx.input, observed_spent);
        if doomed_by_a_settled_spend {
            // Deliberately before any mutation: the record built by
            // the caller stands, so history still shows the attempt,
            // but nothing it created enters the UTXO set.
            log_doomed_transaction(&txid);
            return;
        }

        self.credit_outputs(
            tx,
            txid,
            account_match,
            &context,
            all_inputs_final_and_ours,
            observed_spent,
            spent_claims,
        );

        // Remove UTXOs spent by this transaction and track spent outpoints.
        // Processing the spend also hands the inputs off from the
        // ephemeral build reservation to the durable spent set, so the
        // reservation taken when this transaction was built is released.
        self.release_reservation(tx);
        self.spend_inputs(&tx.input, txid);
        if context.is_chain_locked() {
            self.unsettled_spends.remove(&txid);
        }
    }

    fn holds_final_coin(&self, outpoint: &OutPoint) -> bool {
        match self.utxos.get(outpoint) {
            Some(coin) => coin.is_confirmed || coin.is_instantlocked || coin.is_trusted,
            None => false,
        }
    }

    /// Whether every input spends a final coin of this wallet: one this account
    /// holds, or one of `external_final_parents`.
    fn spends_only_final_coins(
        &self,
        inputs: &[TxIn],
        external_final_parents: &BTreeSet<OutPoint>,
    ) -> bool {
        let mut index = 0;
        while index < inputs.len()
            && (self.holds_final_coin(&inputs[index].previous_output)
                || external_final_parents.contains(&inputs[index].previous_output))
        {
            index += 1;
        }
        index == inputs.len()
    }

    /// Takes in each output of `tx` that pays an address `account_match` involves.
    #[expect(clippy::too_many_arguments, reason = "one argument per wallet-level view")]
    fn credit_outputs(
        &mut self,
        tx: &Transaction,
        txid: Txid,
        account_match: &AccountMatch,
        context: &TransactionContext,
        all_inputs_final_and_ours: bool,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) {
        let network = self.keys.network;
        let involved = account_match.account_type_match.all_involved_addresses();
        let involved_addrs = address_set(&involved);
        let change_addrs =
            address_set(account_match.account_type_match.involved_change_addresses());
        let height = context.height_or_zero();
        let is_coinbase = tx.is_coin_base();
        let mut vout = 0;
        while vout < tx.output.len() {
            let output = &tx.output[vout];
            if let Ok(addr) = Address::from_script(&output.script_pubkey, network) {
                if involved_addrs.contains(&addr) {
                    let outpoint = OutPoint {
                        txid,
                        vout: vout as u32,
                    };
                    // Flag outputs from a "trusted" mempool transaction we created —
                    // one whose inputs all spend our own final UTXOs and which pays
                    // this output back to one of our internal (change) addresses.
                    // Such an output is just our previously-tracked funds returning,
                    // so `update_balance` credits it to the confirmed bucket even
                    // before the parent transaction settles.
                    let credit = CreditContext {
                        confirmed: context.confirmed(),
                        instant_locked: context.is_instant_send(),
                        trusted: all_inputs_final_and_ours && change_addrs.contains(&addr),
                    };
                    let received = Utxo::new(outpoint, output.clone(), addr, height, is_coinbase);
                    self.take_in_output(
                        received,
                        Vec::new(),
                        observed_spent,
                        Some(spent_claims),
                        Some(credit),
                    );
                }
            }
            vout += 1;
        }
    }

    /// Marks each input spent and holds the coins it removes under `txid`.
    fn spend_inputs(&mut self, inputs: &[TxIn], txid: Txid) {
        for input in inputs {
            self.spent_outpoints.insert(input.previous_output);
            // An output held as spent before it was funded is spent here
            // too, so a fork dropping this spend gives it back as well.
            if let Some(held) = self.spent_before_funded.remove(&input.previous_output) {
                self.hold_under_spend(txid, held);
            }
            // Not kept under the spend: a fork dropping it must not credit
            // a coin that only a claim kept out of `utxos`.
            self.claim_guarded_outputs.remove(&input.previous_output);

            if let Some(spent) = self.utxos.remove(&input.previous_output) {
                log_removed_utxo(&input.previous_output, &txid);
                self.hold_under_spend(txid, spent);
            }
        }
    }

    /// Drop the spent-marks that `freed` contributed, keeping every mark a
    /// surviving record still claims.
    ///
    /// Deliberately *not* a wholesale rebuild from the live records. Under the
    /// default `keep-finalized-transactions = off` a chainlocked spend's
    /// record is reduced to its txid, so its inputs survive only as marks
    /// already in this set — reassigning from the record map would silently
    /// drop them and let a later backfill re-credit coins that are spent on
    /// chain. Only outpoints the removed records actually contributed are
    /// considered, and a removed record's input stays marked when a survivor
    /// spends it too (a loser spending A+B against a winner spending only A
    /// must leave A marked and free B).
    ///
    /// Returns exactly the outpoints this call released — `freed` minus
    /// whatever `still_spent` shows a survivor still claims. That
    /// distinction is computed nowhere else: once this returns, freed-and-
    /// released and freed-but-retained are indistinguishable in
    /// `spent_outpoints` itself, so a caller that needs to tell a
    /// persistence mirror which coins are genuinely free again has to catch
    /// it here or not at all.
    fn release_spent_marks(&mut self, freed: &[OutPoint]) -> Vec<OutPoint> {
        let mut released = Vec::new();
        if freed.is_empty() {
            return released;
        }
        let still_spent = rebuild_spent_outpoints(&self.keys);
        for outpoint in freed {
            if !still_spent.contains(outpoint) {
                self.spent_outpoints.remove(outpoint);
                released.push(*outpoint);
            }
        }
        released
    }

    /// Remove every trace of `abandoned` from this account.
    ///
    /// Drops the outputs those transactions contributed and their records, and
    /// releases the outpoints they spent from `spent_outpoints` so the coins
    /// become eligible for rediscovery.
    ///
    /// The released parents are deliberately **not** re-inserted into `utxos`.
    /// `update_utxos` discards the `Utxo` when it removes a spent parent, and
    /// `InputDetail` keeps only index/value/address, so the flags that decide
    /// which balance bucket a restored coin belongs in are not retained
    /// anywhere. Inventing them would be a guess. What these coins genuinely
    /// are is unspent on chain — the abandoned transaction never reached the
    /// network — so the correct source of truth is a rescan, which releasing
    /// them from `spent_outpoints` now permits.
    ///
    /// Reservations are deliberately left alone. A recorded transaction has
    /// already handed its inputs from the ephemeral set to `spent_outpoints`
    /// (see `update_utxos`), so there is nothing of this build's left to
    /// release — while an unconditional release here could free a reservation
    /// a *newer* build has since taken over the same outpoints, which
    /// `ReservationSet::release` documents as forbidden for exactly this
    /// caller shape.
    ///
    /// Returns what was actually removed.
    pub(crate) fn apply_abandon(&mut self, abandoned: &BTreeSet<Txid>) -> AbandonRemoval {
        let utxos = forget_outputs_of(&mut self.utxos, abandoned);
        forget_outputs_of(&mut self.spent_before_funded, abandoned);
        forget_outputs_of(&mut self.claim_guarded_outputs, abandoned);

        let mut records = 0;
        let mut freed = Vec::new();
        for txid in abandoned {
            self.unsettled_spends.remove(txid);
            if let Some(record) = self.keys.transactions.remove(txid) {
                records += 1;
                push_spent(&mut freed, &record.transaction.input);
            }
        }
        if records > 0 {
            self.release_spent_marks(&freed);
        }

        AbandonRemoval {
            utxos,
            records,
        }
    }

    /// Drop the transactions recorded in blocks above `height`, like
    /// [`Self::apply_abandon`], and put back the coins they spent from
    /// transactions the fork keeps, along with the ones held in
    /// `spent_before_funded` for a spend in `dropped_spends`, the spends observed
    /// above `height`.
    ///
    /// A transaction in `instant_locked` is final for its txid and is mined
    /// again, so it is kept as unconfirmed instead: its outputs stay, and the
    /// coins it spent stay spent.
    ///
    /// A coin named in `spent_claims`, the wallet-level claims, is not put back
    /// but kept aside for input matching, as at restore.
    pub(crate) fn truncate_above(
        &mut self,
        height: CoreBlockHeight,
        dropped_spends: &BTreeSet<OutPoint>,
        instant_locked: &HashSet<Txid>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) -> Truncation {
        let (unconfirmed, dropped) = self.recorded_above(height, instant_locked);
        for txid in &unconfirmed {
            if let Some(mut record) = self.keys.transactions.remove(txid) {
                record.context = TransactionContext::Mempool;
                self.keys.transactions.insert(*txid, record);
            }
        }
        self.unconfirm_outputs_of(&unconfirmed);

        let mut spent = Vec::new();
        for txid in &dropped {
            if let Some(held) = self.unsettled_spends.remove(txid) {
                spent.extend(held);
            }
        }
        self.apply_abandon(&dropped);
        for outpoint in dropped_spends {
            if let Some(held) = self.spent_before_funded.remove(outpoint) {
                spent.push(held);
            }
        }

        let mut restored = Vec::new();
        for coin in spent {
            let outpoint = coin.outpoint;
            // A fork changes no claim, so a claimed coin is not given back.
            let gone = dropped.contains(&outpoint.txid)
                || self.spent_outpoints.contains(&outpoint)
                || spent_claims.contains_key(&outpoint);
            if !gone {
                let coin = self.after_fork(coin, &unconfirmed);
                self.utxos.insert(outpoint, coin);
                restored.push(outpoint);
            }
        }
        // A claimed coin whose spender the fork dropped is kept aside again,
        // so the spend is still matched when it is mined again.
        for outpoint in spent_claims.keys() {
            self.keep_recorded_output_for_claim(outpoint);
        }
        Truncation {
            txids: to_vec(&dropped),
            unconfirmed_txids: to_vec(&unconfirmed),
            restored_outpoints: restored,
        }
    }

    /// The transactions recorded in blocks above `height`: those in `instant_locked`, and the
    /// others.
    fn recorded_above(
        &self,
        height: CoreBlockHeight,
        instant_locked: &HashSet<Txid>,
    ) -> (BTreeSet<Txid>, BTreeSet<Txid>) {
        let mut locked = BTreeSet::new();
        let mut others = BTreeSet::new();
        for record in self.keys.transactions.values() {
            if record.context.is_above(height) {
                if instant_locked.contains(&record.txid) {
                    locked.insert(record.txid);
                } else {
                    others.insert(record.txid);
                }
            }
        }
        (locked, others)
    }

    /// Turns the coins `txids` created back into outputs of unconfirmed, locked transactions.
    fn unconfirm_outputs_of(&mut self, txids: &BTreeSet<Txid>) {
        for outpoint in outputs_of(&self.utxos, txids) {
            if let Some(mut coin) = self.utxos.remove(&outpoint) {
                coin.mark_unconfirmed_instant_locked();
                self.utxos.insert(outpoint, coin);
            }
        }
    }

    /// A spent coin as it is once a fork dropped its spend. `unconfirmed` are the transactions
    /// the fork moved back to unconfirmed.
    fn after_fork(&self, mut coin: Utxo, unconfirmed: &BTreeSet<Txid>) -> Utxo {
        if unconfirmed.contains(&coin.outpoint.txid) {
            coin.mark_unconfirmed_instant_locked();
            return coin;
        }
        // Spent in a block, so funded in one the fork keeps.
        coin.is_confirmed = true;
        coin.height = match self.keys.transactions.get(&coin.outpoint.txid) {
            Some(parent) => parent.context.height_or(coin.height),
            None => coin.height,
        };
        coin
    }

    /// Drop the outputs of any recorded unconfirmed transaction that `tx`
    /// provably beat to one of its inputs.
    ///
    /// When `tx` arrives with a final context — in a block, or InstantSend
    /// locked — every input it spends is settled under Dash consensus. Any
    /// *other* transaction we recorded that spends the same outpoint can
    /// therefore never confirm, and the UTXOs it contributed (its change) are
    /// money that does not exist. Nothing else removes them: the loser is not
    /// in a block, so no block processing revisits it, and mempool expiry in
    /// dash-spv only drops its own tracking without telling the wallet. Left
    /// alone they are counted permanently — and as *confirmed*, not merely
    /// unconfirmed, whenever the trusted-self-send rule applies to them,
    /// which also makes them selectable by coin selection.
    ///
    /// This is deliberately narrow. It fires only on proof — a conflicting
    /// spend that is itself final — never on a timeout: the p2p network has no
    /// negative signal (modern Dash Core removed BIP61 `reject`), so a
    /// transaction that merely went quiet may still be alive in a miner's
    /// mempool, and un-applying it would re-expose its inputs to coin
    /// selection and invite a double-spend.
    ///
    /// Only the loser's *outputs* are reverted. Where the winner spends every
    /// input the loser did — the ordinary resend — that is complete: those
    /// inputs are correctly accounted for by `tx`, the transaction that
    /// actually spent them.
    ///
    /// A loser may also spend inputs the winner does not. Those coins are freed from
    /// `spent_outpoints` below and returned in `taken`, as the loser took them, for the wallet
    /// to credit again.
    ///
    /// Scope: account-local. A loser recorded here has its outputs dropped
    /// here; a loser whose change landed in a *different* account is not
    /// reached, because both the transaction records and the UTXO set are
    /// per-account. That covers the ordinary shape — a resend keeps the same
    /// funding account and so the same change account — but not every one.
    ///
    /// Returns the txids it removed and the coins they had taken, together with the outpoints that
    /// removal released from `spent_outpoints` (see
    /// [`Self::release_spent_marks`]). The latter is not derivable by a
    /// caller from the txids alone: the winner that triggers this sweep does
    /// not have to be wallet-relevant, so it may hold none of the loser's
    /// inputs anywhere the caller can see, and the loser's own record is
    /// already gone by the time this returns.
    pub(crate) fn drop_conflicted_transactions(
        &mut self,
        tx: &Transaction,
        context: &TransactionContext,
    ) -> ConflictSweep {
        if !(context.confirmed() || matches!(context, TransactionContext::InstantSend(_))) {
            return ConflictSweep::default();
        }

        let winner = tx.txid();
        let spent = spent_set(&tx.input);

        // A finalized transaction keeps only its txid, so a chainlocked record
        // can never be a loser here — and must not be, since it is settled.
        let mut losers = self.beaten_by(&winner, &spent, context.is_chain_locked());

        if losers.is_empty() {
            return ConflictSweep::default();
        }

        self.add_descendants(&winner, &mut losers);

        let mut freed = Vec::new();
        let mut taken = Vec::new();
        forget_outputs_of(&mut self.utxos, &losers);
        forget_outputs_of(&mut self.spent_before_funded, &losers);
        forget_outputs_of(&mut self.claim_guarded_outputs, &losers);
        for loser in &losers {
            if let Some(held) = self.unsettled_spends.remove(loser) {
                taken.extend(held);
            }
            if let Some(record) = self.keys.transactions.remove(loser) {
                push_spent(&mut freed, &record.transaction.input);
            }
            log_dropped_conflict(loser, &winner);
        }
        // Never free an outpoint the winner itself spends. `freed` collects
        // every input of every removed loser, and the shared one is exactly
        // what the winner consumed — releasing it would let a later rescan
        // re-insert a coin that is spent on chain, and coin selection would
        // then build a guaranteed double spend. `release_spent_marks` cannot
        // catch this on its own: on the checker path the sweep runs before
        // the winner is recorded, so no live record claims the outpoint yet.
        // Only the loser's *extra* inputs are genuinely released.
        let freed = outpoints_not_in(&freed, &spent);
        let released = self.release_spent_marks(&freed);

        // Report only coins that outlive this sweep. The descendant closure
        // above removes transactions that spent a loser's *own* change, so
        // `freed` holds outpoints belonging to the losers themselves — and
        // those are not coins becoming spendable, they are outputs of
        // transactions being deleted for never being able to confirm.
        // Telling a mirror to mark one spendable re-credits money that does
        // not exist, which is the class of bug this sweep exists to remove.
        //
        // Filtered here rather than out of `freed`, so the internal release
        // is unchanged: an outpoint of a dead transaction is dead weight in
        // `spent_outpoints` either way, and this stays a reporting change.
        let mut released_outpoints = outpoints_not_of(&released, &losers);
        released_outpoints.sort_unstable();
        released_outpoints.dedup();
        ConflictSweep {
            txids: to_vec(&losers),
            released_outpoints,
            taken,
        }
    }

    /// The recorded unconfirmed transactions that lose one of `spent` to `winner`.
    ///
    /// Precedence, per DIP-10: a chainlock is final over
    /// everything, an InstantSend lock is final against a double
    /// spend, and a plain block is provisional until its own
    /// chainlock lands. So an IS-locked record may only be evicted
    /// by a chainlocked arrival — a plain `InBlock` winner cannot
    /// overrule a lock the network already signed, and the block
    /// it arrived in can still reorg away.
    fn beaten_by(
        &self,
        winner: &Txid,
        spent: &BTreeSet<OutPoint>,
        chain_locked: bool,
    ) -> BTreeSet<Txid> {
        let mut losers = BTreeSet::new();
        for (txid, record) in &self.keys.transactions {
            let loses = *txid != *winner
                && !record.context.confirmed()
                && (!record.context.is_instant_send() || chain_locked)
                && spends_one_of(&record.transaction.input, spent);
            if loses {
                losers.insert(*txid);
            }
        }
        losers
    }

    /// Adds every unconfirmed record that spends from one of `losers`, directly or not.
    ///
    /// A loser's change may already have funded further unconfirmed
    /// transactions. Those can never exist either — their parent cannot —
    /// so leaving their outputs credited would preserve the very
    /// phantom-balance class this sweep exists to remove. Walk the
    /// unconfirmed descendant closure; confirmed records are never
    /// followed, since a transaction in a block spent something real,
    /// and neither are InstantSend-locked ones, whose lock the network
    /// already signed.
    ///
    /// The walk builds a parent→children index in one pass and then
    /// follows a queue, so each record is looked at once. Rescanning the
    /// whole history per generation instead is O(depth × history): a peer
    /// that feeds the wallet a deep chain of unconfirmed wallet-relevant
    /// transactions and then finalizes a replacement for the root's input
    /// would make the sweep quadratic in everything the wallet retained,
    /// while the account is held mutably and before the sweep can reach
    /// persistence.
    fn add_descendants(&self, winner: &Txid, losers: &mut BTreeSet<Txid>) {
        let children = self.unconfirmed_children(winner);
        let mut queue = Vec::new();
        for loser in losers.iter() {
            queue.push(*loser);
        }
        let mut next = 0;
        while next < queue.len() {
            let parent = queue[next];
            next += 1;
            if let Some(found) = children.get(&parent) {
                enqueue_new(found, losers, &mut queue);
            }
        }
    }

    /// For each transaction, the unconfirmed records that spend from it.
    fn unconfirmed_children(&self, winner: &Txid) -> HashMap<Txid, Vec<Txid>> {
        let mut children = HashMap::new();
        for (txid, record) in &self.keys.transactions {
            note_descendant_walk_visit();
            let follow = !record.context.confirmed()
                && !record.context.is_instant_send()
                && *txid != *winner;
            if follow {
                add_child(&mut children, &record.transaction.input, *txid);
            }
        }
        children
    }

    /// Re-process an existing transaction with updated context (e.g.,
    /// mempool→block confirmation) and potentially new address matches
    /// from gap limit rescans.
    ///
    /// The returned record is the one the caller should surface: the record
    /// was newly inserted, its context was updated, or it was corrected: it
    /// owns outputs whose addresses were derived since it was recorded.
    /// The record is cloned BEFORE any chainlock-driven pruning, so the
    /// caller can always include it in an event even when the
    /// `keep-finalized-transactions` Cargo feature is off and the record
    /// is dropped from `transactions` immediately after.
    ///
    /// There is no record when:
    /// - the tx is already finalized in a chainlocked block and owns no new
    ///   output (see [`Self::adopt_finalized_outputs`]), or
    /// - the existing record's context already matches, confirmation status
    ///   didn't change, and it owns no new output.
    #[expect(clippy::too_many_arguments, reason = "one argument per wallet-level view")]
    pub(crate) fn confirm_transaction(
        &mut self,
        tx: &Transaction,
        account_match: &AccountMatch,
        context: TransactionContext,
        transaction_type: TransactionType,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
        external_final_parents: &BTreeSet<OutPoint>,
    ) -> Option<TransactionRecord> {
        let txid = tx.txid();

        // Already finalized via a chainlock: no context update and no
        // refresh of the coins it already credited. Only outputs paying
        // addresses derived since it was recorded are taken in.
        if self.keys.is_finalized(&txid) {
            return self.adopt_finalized_outputs(
                tx,
                account_match,
                &context,
                transaction_type,
                observed_spent,
                spent_claims,
            );
        }

        if !self.keys.knows_transaction(&txid) {
            // Genuinely new sighting — delegate to record_transaction
            // (which handles finalize-on-record itself).
            let record = self.record_transaction(
                tx,
                account_match,
                context,
                transaction_type,
                observed_spent,
                spent_claims,
                external_final_parents,
            );
            return Some(record);
        }

        let record_after = self.update_record(&txid, account_match, &context, transaction_type);

        // The chainlock is the trigger for dropping the full record under
        // the default feature configuration; an IS-lock alone is *not*
        // enough — we keep the record so the surrounding block
        // confirmation can still write its height / block hash before the
        // chainlock catches up.
        #[cfg(not(feature = "keep-finalized-transactions"))]
        let drop_now = context.is_chain_locked();
        self.update_utxos(
            tx,
            account_match,
            context,
            observed_spent,
            spent_claims,
            external_final_parents,
        );
        #[cfg(not(feature = "keep-finalized-transactions"))]
        if drop_now {
            self.keys.drop_finalized_transaction(&txid);
        }
        record_after
    }

    /// Brings the record of `txid` to `context` and to the outputs `account_match` finds, and
    /// returns a copy when the caller should surface it.
    fn update_record(
        &mut self,
        txid: &Txid,
        account_match: &AccountMatch,
        context: &TransactionContext,
        transaction_type: TransactionType,
    ) -> Option<TransactionRecord> {
        let network = self.keys.network;
        check_same_type(self.keys.transactions.get(txid)?, transaction_type);
        let mut record = self.keys.transactions.remove(txid)?;
        let mut changed = false;
        if record.context != *context {
            // Confirm-time upgrades within the confirmed state (e.g.
            // InBlock → InChainLockedBlock) are not signaled here.
            // Chainlock-driven promotions go through the dedicated
            // `apply_chain_lock` path which emits a single batched
            // ChainLockProcessed event.
            changed = !record.context.confirmed();
            record.context = context.clone();
        }
        // A re-applied transaction can own outputs its first recording
        // could not see: their addresses were derived since, by a later
        // transaction's gap-window extension whose filter rescan
        // re-delivers this block. `update_utxos`
        // credits them, so the record must own them too
        // (dashpay/rust-dashcore#714).
        let adopted = adopt_owned_outputs(&mut record, account_match, network);
        // Captured before any pruning so the caller can still emit it in an event.
        let surfaced = if changed || adopted {
            Some(record.clone())
        } else {
            None
        };
        self.keys.transactions.insert(*txid, record);
        surfaced
    }

    /// Credit the outputs of the finalized `tx` that pay addresses derived
    /// since it was recorded, and return its record corrected to own them.
    ///
    /// An output is new when the record, or the summary kept of it once
    /// pruned, does not own it: every output a record owns had its coin
    /// passed through `take_in_output`. A txid finalized without a summary,
    /// by a version that kept none, has no record to correct; its outputs
    /// count as new while their address is unused, since recording marks every address it owns as
    /// used.
    ///
    /// The inputs are marked spent again too. A reload rebuilds the spent
    /// marks from the records it holds and finality prunes observed spends,
    /// so without this a coin credited here for a re-delivered parent would
    /// survive the re-delivery of its finalized spender.
    fn adopt_finalized_outputs(
        &mut self,
        tx: &Transaction,
        account_match: &AccountMatch,
        context: &TransactionContext,
        transaction_type: TransactionType,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) -> Option<TransactionRecord> {
        let txid = tx.txid();
        let network = self.keys.network;
        for input in &tx.input {
            self.spent_outpoints.insert(input.previous_output);
            self.utxos.remove(&input.previous_output);
        }

        let (kept, kept_outputs) = self.correct_kept_record(&txid, account_match, network);
        let (rebuilt, rebuilt_outputs) =
            self.correct_pruned_record(tx, &txid, account_match, context, transaction_type);
        let owned_outputs = TransactionRecord::output_details_for(
            tx,
            network,
            false,
            &account_match.owned_addresses(),
        );
        let new_outputs = match last_known(kept_outputs, rebuilt_outputs) {
            Some(indices) => with_indices(&owned_outputs, &indices),
            None => with_addresses(&owned_outputs, &unused_addresses(account_match)),
        };
        self.take_in_mined_outputs(tx, context, &new_outputs, observed_spent, spent_claims);
        last_known(kept, rebuilt)
    }

    /// Gives the kept record of `txid` the outputs `account_match` finds. Returns it when that
    /// changed it, and the outputs it did not own before.
    fn correct_kept_record(
        &mut self,
        txid: &Txid,
        account_match: &AccountMatch,
        network: Network,
    ) -> (Option<TransactionRecord>, Option<BTreeSet<u32>>) {
        let Some(mut held) = self.keys.transactions.remove(txid) else {
            return (None, None);
        };
        let before = TransactionRecord::owned_indices(&held.output_details);
        let changed = adopt_owned_outputs(&mut held, account_match, network);
        let now = TransactionRecord::owned_indices(&held.output_details);
        let surfaced = if changed {
            Some(held.clone())
        } else {
            None
        };
        self.keys.transactions.insert(*txid, held);
        (surfaced, Some(indices_not_in(&now, &before)))
    }

    /// Rebuilds the pruned record of `tx` from its summary when the account owns more of its
    /// outputs now. Returns it, and the outputs the summary does not own.
    #[cfg(not(feature = "keep-finalized-transactions"))]
    fn correct_pruned_record(
        &mut self,
        tx: &Transaction,
        txid: &Txid,
        account_match: &AccountMatch,
        context: &TransactionContext,
        transaction_type: TransactionType,
    ) -> (Option<TransactionRecord>, Option<BTreeSet<u32>>) {
        let Some(summary) = self.keys.take_summary(txid) else {
            return (None, None);
        };
        let output_details = TransactionRecord::output_details_for(
            tx,
            self.keys.network,
            !summary.input_details.is_empty(),
            &account_match.owned_addresses(),
        );
        let now = TransactionRecord::owned_indices(&output_details);
        let adopted = indices_not_in(&now, &summary.owned_set());
        if adopted.is_empty() {
            self.keys.put_summary(*txid, summary);
            return (None, Some(adopted));
        }
        let input_details = summary.input_details.to_vec();
        self.keys.put_summary(*txid, summary.owning(&now));
        // A block delivery below another wallet's ChainLock comes
        // as `InBlock`, but this transaction is chainlocked.
        let mut rebuilt = TransactionRecord::new(
            tx.clone(),
            self.keys.managed_account_type.to_account_type(),
            context.chain_locked(),
            transaction_type,
            TransactionDirection::Incoming,
            input_details,
            output_details,
            0,
        );
        rebuilt.recompute_net_and_direction();
        (Some(rebuilt), Some(adopted))
    }

    /// Finalized records are never pruned with the feature on.
    #[cfg(feature = "keep-finalized-transactions")]
    fn correct_pruned_record(
        &mut self,
        _tx: &Transaction,
        _txid: &Txid,
        _account_match: &AccountMatch,
        _context: &TransactionContext,
        _transaction_type: TransactionType,
    ) -> (Option<TransactionRecord>, Option<BTreeSet<u32>>) {
        (None, None)
    }

    /// Take in the coins of the mined `tx`'s `outputs`, owned outputs not
    /// yet in `utxos`. A coin a recorded
    /// transaction already spends is held under that spend while it is
    /// unsettled, so a fork dropping the spend gives it back.
    pub(crate) fn take_in_mined_outputs(
        &mut self,
        tx: &Transaction,
        context: &TransactionContext,
        outputs: &[OutputDetail],
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) {
        let txid = tx.txid();
        let height = context.height_or_zero();
        let is_coinbase = tx.is_coin_base();
        for detail in outputs {
            let outpoint = OutPoint {
                txid,
                vout: detail.index,
            };
            if let Some(address) = detail.address.clone() {
                if !self.utxos.contains_key(&outpoint) {
                    let output = tx.output[detail.index as usize].clone();
                    let coin = Utxo::new(outpoint, output, address, height, is_coinbase);
                    let mined = CreditContext {
                        confirmed: true,
                        instant_locked: false,
                        trusted: false,
                    };
                    self.take_in_output(
                        coin,
                        Vec::new(),
                        observed_spent,
                        Some(spent_claims),
                        Some(mined),
                    );
                }
            }
        }
    }

    /// Record a new transaction and update UTXOs for spendable account types.
    ///
    /// `observed_spent` is the wallet-level `observed_spent_outpoints` view
    /// (dashpay/rust-dashcore#649), read-only from `check_core_transaction`.
    /// It is threaded into [`Self::update_utxos`], which skips inserting a UTXO
    /// for any output whose outpoint is already observed spent on-chain, so a
    /// coin whose spend was seen in an earlier-processed block is never
    /// (re-)tracked as spendable.
    ///
    /// `external_final_parents` is the wallet-level answer to "are these
    /// inputs ours and final" for parents this account does not hold. A
    /// transaction funded from several accounts — the normal shape for asset
    /// locks — is still our own self-send, and its change must not be filed
    /// under `unconfirmed` merely because the sibling account's UTXOs are
    /// invisible from here. Callers driving a single account directly pass an
    /// empty set and get the account-local behavior.
    #[expect(clippy::too_many_arguments, reason = "one argument per wallet-level view")]
    pub(crate) fn record_transaction(
        &mut self,
        tx: &Transaction,
        account_match: &AccountMatch,
        context: TransactionContext,
        transaction_type: TransactionType,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
        external_final_parents: &BTreeSet<OutPoint>,
    ) -> TransactionRecord {
        let net_amount = account_match.received as i64 - account_match.sent as i64;

        // Input details must be built before `update_utxos` removes spent UTXOs
        // and drops the `spent_before_funded` or `claim_guarded_outputs` entry for that outpoint.
        let input_details = self.input_details_of(tx);

        // Marks a transaction that spends our coins. `input_details` (built
        // above) and `account_match.sent` (built in `check_transaction_for_match`)
        // both resolve each input against `self.utxos`, `self.spent_before_funded`
        // and then `self.claim_guarded_outputs` on this account, with no mutation
        // between the two lookups, so they populate together; keeping both keeps
        // this robust should the two call sites ever compute over different
        // snapshots. `sent` also falls back to the coins `self.unsettled_spends`
        // holds for this txid, which exist only once this account has recorded
        // the transaction, so a new record never needs them.
        let has_inputs = !input_details.is_empty() || account_match.sent > 0;

        let output_details = TransactionRecord::output_details_for(
            tx,
            self.keys.network,
            has_inputs,
            &account_match.owned_addresses(),
        );

        let direction =
            TransactionRecord::direction_for(transaction_type, has_inputs, &output_details);

        let tx_record = TransactionRecord::new(
            tx.clone(),
            self.keys.managed_account_type.to_account_type(),
            context.clone(),
            transaction_type,
            direction,
            input_details,
            output_details,
            net_amount,
        );

        let record = tx_record.clone();
        let txid = tx.txid();
        self.keys.transactions.insert(txid, tx_record);

        // If the very first sighting is already chainlocked (e.g.
        // a wallet rescan from storage), drop the full record now and
        // keep only the txid in `finalized_txids`. No-op when the
        // feature is on (we want to keep the full record).
        #[cfg(not(feature = "keep-finalized-transactions"))]
        let drop_now = context.is_chain_locked();
        self.update_utxos(
            tx,
            account_match,
            context,
            observed_spent,
            spent_claims,
            external_final_parents,
        );
        #[cfg(not(feature = "keep-finalized-transactions"))]
        if drop_now {
            self.keys.drop_finalized_transaction(&txid);
        }

        record
    }

    /// The inputs of `tx` that spend a coin this account holds or keeps aside.
    fn input_details_of(&self, tx: &Transaction) -> Vec<InputDetail> {
        let mut input_details = Vec::new();
        if tx.is_coin_base() {
            return input_details;
        }
        let mut index = 0;
        while index < tx.input.len() {
            let coin = self.coin_or_kept_aside(&tx.input[index].previous_output).cloned();
            if let Some(coin) = coin {
                input_details.push(InputDetail {
                    index: index as u32,
                    value: coin.txout.value,
                    address: coin.address,
                });
            }
            index += 1;
        }
        input_details
    }

    /// The coin at `outpoint`, or the one kept aside because its spend came first or a claim
    /// guards it.
    pub(crate) fn coin_or_kept_aside(&self, outpoint: &OutPoint) -> Option<&Utxo> {
        match self.utxos.get(outpoint) {
            Some(coin) => Some(coin),
            None => match self.spent_before_funded.get(outpoint) {
                Some(coin) => Some(coin),
                None => self.claim_guarded_outputs.get(outpoint),
            },
        }
    }

    /// The coin at `outpoint` that `txid` spends or would spend, from anywhere the account keeps
    /// coins.
    pub(crate) fn coin_spent_by(&self, txid: &Txid, outpoint: &OutPoint) -> Option<&Utxo> {
        match self.coin_or_kept_aside(outpoint) {
            Some(coin) => Some(coin),
            None => match self.unsettled_spends.get(txid) {
                Some(spent) => coin_at(spent, outpoint),
                None => None,
            },
        }
    }

    /// Corrects the records that spend `outpoint`, paid by `output` of a transaction shown only
    /// now, and takes in the coins they turn out to own. Returns the corrected records.
    pub(crate) fn attribute_late_input(
        &mut self,
        outpoint: &OutPoint,
        output: &TxOut,
        network: Network,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) -> Vec<TransactionRecord> {
        let mut corrected = Vec::new();
        if !self.is_outpoint_spent(outpoint) {
            return corrected;
        }
        let address = match output_address(output, network) {
            Some(address) => address,
            None => return corrected,
        };
        if !self.keys.managed_account_type.contains_address(&address) {
            return corrected;
        }
        for spender in self.unattributed_spenders(outpoint, network) {
            let input = InputDetail {
                index: spender.input,
                value: output.value,
                address: address.clone(),
            };
            let record = self.attribute_input(&spender, input, observed_spent, spent_claims);
            if let Some(record) = record {
                corrected.push(record);
            }
        }
        corrected
    }

    /// The records that spend `outpoint` without an input detail for it.
    fn unattributed_spenders(&self, outpoint: &OutPoint, network: Network) -> Vec<LateSpender> {
        let mut spenders = Vec::new();
        for record in self.keys.transactions.values() {
            if let Some(input) = unattributed_input(record, outpoint) {
                // Classified the way recording it would now, so a
                // re-delivery finds the same roles.
                let owned = match self.check_transaction_for_match(&record.transaction, None) {
                    Some(account_match) => account_match.owned_addresses(),
                    None => OwnedAddresses::default(),
                };
                let outputs = TransactionRecord::output_details_for(
                    &record.transaction,
                    network,
                    true,
                    &owned,
                );
                spenders.push(LateSpender {
                    txid: record.txid,
                    input,
                    outputs,
                });
            }
        }
        spenders
    }

    /// Adds `input` to the record of `spender`, whose outputs are now `spender.outputs`.
    /// `None` when there is no such record or its inputs would exceed `MAX_MONEY`.
    fn attribute_input(
        &mut self,
        spender: &LateSpender,
        input: InputDetail,
        observed_spent: &BTreeMap<OutPoint, CoreBlockHeight>,
        spent_claims: &BTreeMap<OutPoint, Option<Txid>>,
    ) -> Option<TransactionRecord> {
        let mut record = self.keys.transactions.remove(&spender.txid)?;
        if !inputs_in_range(&record.input_details, input.value) {
            log_inputs_out_of_range(&spender.txid);
            self.keys.transactions.insert(spender.txid, record);
            return None;
        }
        // Address pools may have expanded since this spender was recorded.
        let before = TransactionRecord::owned_indices(&record.output_details);
        record.input_details = with_input(&record.input_details, input);
        record.replace_output_details(spender.outputs.clone());
        record.recompute_net_and_direction();
        let now = TransactionRecord::owned_indices(&record.output_details);
        let corrected = record.clone();
        self.keys.transactions.insert(spender.txid, record);
        // A mined record owns only outputs whose coins were taken
        // in: a finalized re-delivery credits just the outputs it
        // does not own yet, and so does one after finality pruned
        // the record to its summary.
        if corrected.context.confirmed() {
            self.take_in_mined_outputs(
                &corrected.transaction,
                &corrected.context,
                &with_indices(&spender.outputs, &indices_not_in(&now, &before)),
                observed_spent,
                spent_claims,
            );
        }
        Some(corrected)
    }

    /// Mark all UTXOs belonging to a transaction as InstantSend-locked.
    /// Returns `true` if any UTXO was newly marked.
    pub(crate) fn mark_utxos_instant_send(&mut self, txid: &Txid) -> bool {
        let mut txids = BTreeSet::new();
        txids.insert(*txid);
        let mut any_changed = false;
        for outpoint in outputs_of(&self.utxos, &txids) {
            if let Some(mut coin) = self.utxos.remove(&outpoint) {
                let newly_marked = coin.mark_instant_locked();
                any_changed = any_changed || newly_marked;
                self.utxos.insert(outpoint, coin);
            }
        }
        any_changed
    }

    /// Return the UTXOs of this account for which
    /// [`Utxo::is_spendable`] holds at `last_processed_height`. See that method
    /// for the exact policy. Call this per-account rather than
    /// aggregating across the wallet, since spendability is
    /// account-type specific.
    pub fn spendable_utxos(&self, last_processed_height: u32) -> BTreeSet<&Utxo> {
        self.utxos.values().filter(|utxo| utxo.is_spendable(last_processed_height)).collect()
    }

    /// Forget the UTXOs `txid` spent: a chainlocked spend is final, so no fork
    /// gives them back.
    pub(crate) fn settle_spend(&mut self, txid: &Txid) {
        self.unsettled_spends.remove(txid);
    }

    #[cfg(test)]
    pub(crate) fn unsettled_spends(&self) -> &BTreeMap<Txid, Vec<Utxo>> {
        &self.unsettled_spends
    }

    /// Promote any `InBlock` records at height `<= cl_height` to
    /// [`TransactionContext::InChainLockedBlock`] and return the
    /// promoted txids.
    ///
    /// Delegates the per-record promotion to
    /// [`ManagedCoreKeysAccount::apply_chain_lock`] (which under the
    /// default `keep-finalized-transactions=OFF` feature drops the
    /// full records and retains only txids). UTXO state and account
    /// balance are unaffected: a chainlock does not change a UTXO's
    /// spentness or maturity, only the certainty of its parent
    /// transaction.
    pub(crate) fn apply_chain_lock(&mut self, cl_height: CoreBlockHeight) -> Vec<Txid> {
        let promoted = self.keys.apply_chain_lock(cl_height);
        for txid in &promoted {
            self.unsettled_spends.remove(txid);
        }
        promoted
    }

    /// Update the account balance.
    ///
    /// Mature, non-locked UTXOs land in either the `confirmed` bucket
    /// (in a block, InstantSend-locked, or trusted mempool change) or
    /// the `unconfirmed` bucket (untrusted mempool only). Trusted
    /// mempool change is surfaced as confirmed because it is just our
    /// previously-tracked funds returning, see [`Utxo::is_trusted`].
    /// Both buckets are spendable per [`Utxo::is_spendable`]. The split
    /// is only for display.
    pub fn update_balance(&mut self, last_processed_height: u32) {
        let mut confirmed = 0;
        let mut unconfirmed = 0;
        let mut immature = 0;
        let mut locked = 0;
        for coin in self.utxos.values() {
            let value = coin.txout.value;
            if coin.is_locked {
                locked += value;
            } else if !coin.is_mature(last_processed_height) {
                immature += value;
            } else if coin.is_confirmed || coin.is_instantlocked || coin.is_trusted {
                confirmed += value;
            } else {
                unconfirmed += value;
            }
        }
        self.balance = WalletCoreBalance::new(confirmed, unconfirmed, immature, locked);
    }

    /// Generate the next receive address using the optionally provided extended public key
    /// If no key is provided, can only return pre-generated unused addresses.
    /// Only valid for Standard accounts.
    pub fn next_receive_address(
        &mut self,
        account_xpub: Option<&ExtendedPubKey>,
    ) -> Result<Address, &'static str> {
        receive_address_or_text(self.unused_receive_address(&optional_source(account_xpub)))
    }

    /// The next unused receive address, derived if the pool has none. `None` for an account of
    /// another type than Standard.
    pub(crate) fn unused_receive_address(
        &mut self,
        key_source: &address_pool::KeySource,
    ) -> Option<crate::error::Result<Address>> {
        match &mut self.keys.managed_account_type {
            ManagedAccountType::Standard {
                external_addresses,
                ..
            } => Some(external_addresses.next_unused(key_source)),
            _ => None,
        }
    }

    /// Generate the next change address using the optionally provided extended public key.
    /// Only valid for Standard accounts.
    pub fn next_change_address(
        &mut self,
        account_xpub: Option<&ExtendedPubKey>,
    ) -> Result<Address, &'static str> {
        match self.unused_change_address(&optional_source(account_xpub)) {
            Some(Ok(address)) => Ok(address),
            Some(Err(crate::error::Error::NoKeySource)) => {
                Err("No unused addresses available and no key source provided")
            }
            Some(Err(_)) => Err("Failed to generate change address"),
            None => Err("Cannot generate change address for non-standard account type"),
        }
    }

    /// The next unused change address, derived if the pool has none. `None` for an account that
    /// takes no change.
    pub(crate) fn unused_change_address(
        &mut self,
        key_source: &address_pool::KeySource,
    ) -> Option<crate::error::Result<Address>> {
        match &mut self.keys.managed_account_type {
            ManagedAccountType::Standard {
                internal_addresses,
                ..
            } => Some(internal_addresses.next_unused(key_source)),
            _ => None,
        }
    }

    /// Generate and reserve the next receive address.
    ///
    /// Like [`Self::next_receive_address`] but atomically reserves the returned
    /// address so a concurrent hand-out cannot return the same one. The
    /// reservation persists until funds arrive (promoting it to used),
    /// [`Self::release_receive_reservation`] is called, or it is reclaimed by a
    /// TTL sweep. `now` is a caller-supplied timestamp (seconds) stamping the
    /// reservation. Only valid for Standard accounts.
    ///
    /// Derivation of fresh addresses on this path is unbounded, so callers are
    /// assumed trusted.
    pub fn next_receive_address_and_reserve(
        &mut self,
        account_xpub: Option<&ExtendedPubKey>,
        now: u64,
    ) -> Result<Address, &'static str> {
        receive_address_or_text(self.reserve_receive_address(&optional_source(account_xpub), now))
    }

    /// [`Self::unused_receive_address`], with the address reserved at `now`.
    pub(crate) fn reserve_receive_address(
        &mut self,
        key_source: &address_pool::KeySource,
        now: u64,
    ) -> Option<crate::error::Result<Address>> {
        match &mut self.keys.managed_account_type {
            ManagedAccountType::Standard {
                external_addresses,
                ..
            } => Some(external_addresses.next_unused_and_reserve(key_source, now)),
            _ => None,
        }
    }

    /// Release a previously reserved receive address back to the available pool.
    ///
    /// Idempotent: returns `false` if the address is unknown to the external
    /// pool or is not currently reserved.
    pub fn release_receive_reservation(&mut self, address: &Address) -> bool {
        if let ManagedAccountType::Standard {
            external_addresses,
            ..
        } = &mut self.keys.managed_account_type
        {
            if let Some(index) = external_addresses.address_index(address) {
                return external_addresses.release_reservation(index);
            }
        }
        false
    }

    /// Reclaim receive reservations older than `ttl`, returning their addresses
    /// to the available pool.
    ///
    /// Backstop for reservations handed out but never funded and never
    /// explicitly released, which would otherwise pin gap-limit headroom
    /// forever. `now` and `ttl` are caller-supplied (seconds); the wallet keeps
    /// no clock. Returns the number of reservations reclaimed.
    pub fn sweep_expired_receive_reservations(&mut self, now: u64, ttl: u64) -> usize {
        if let ManagedAccountType::Standard {
            external_addresses,
            ..
        } = &mut self.keys.managed_account_type
        {
            external_addresses.sweep_expired_reservations(now, ttl)
        } else {
            0
        }
    }

    /// Get the external gap limit for standard accounts
    pub fn external_gap_limit(&self) -> Option<u32> {
        match self.keys.managed_account_type() {
            ManagedAccountType::Standard {
                external_addresses,
                ..
            } => Some(external_addresses.gap_limit()),
            _ => None,
        }
    }

    /// Get the internal gap limit for standard accounts
    pub fn internal_gap_limit(&self) -> Option<u32> {
        match self.keys.managed_account_type() {
            ManagedAccountType::Standard {
                internal_addresses,
                ..
            } => Some(internal_addresses.gap_limit()),
            _ => None,
        }
    }
}

fn optional_source(account_xpub: Option<&ExtendedPubKey>) -> address_pool::KeySource {
    match account_xpub {
        Some(xpub) => address_pool::KeySource::Public(*xpub),
        None => address_pool::KeySource::NoKeySource,
    }
}

fn receive_address_or_text(
    address: Option<crate::error::Result<Address>>,
) -> Result<Address, &'static str> {
    match address {
        Some(Ok(address)) => Ok(address),
        Some(Err(Error::NoKeySource)) => {
            Err("No unused addresses available and no key source provided")
        }
        Some(Err(_)) => Err("Failed to generate receive address"),
        None => Err("Cannot generate receive address for non-standard account type"),
    }
}

impl ManagedAccountTrait for ManagedCoreFundsAccount {
    fn managed_account_type(&self) -> &ManagedAccountType {
        self.keys.managed_account_type()
    }

    fn managed_account_type_mut(&mut self) -> &mut ManagedAccountType {
        self.keys.managed_account_type_mut()
    }

    fn network(&self) -> Network {
        self.keys.network()
    }

    fn transactions(&self) -> &BTreeMap<Txid, TransactionRecord> {
        self.keys.transactions()
    }

    fn transactions_mut(&mut self) -> &mut BTreeMap<Txid, TransactionRecord> {
        self.keys.transactions_mut()
    }

    fn has_transaction(&self, txid: &Txid) -> bool {
        self.keys.has_transaction(txid)
    }

    fn tx_count(&self) -> usize {
        self.keys.tx_count()
    }

    fn transaction_is_finalized(&self, txid: &Txid) -> bool {
        self.keys.transaction_is_finalized(txid)
    }
}

/// Keeps the InstantSend lock and trust of any of `copies`, and takes their coin
/// lock in place of `output`'s own.
fn carry_forward_flags(output: &mut Utxo, copies: &[Utxo]) {
    if copies.is_empty() {
        return;
    }
    let mut is_locked = false;
    for copy in copies {
        output.is_instantlocked |= copy.is_instantlocked;
        output.is_trusted |= copy.is_trusted;
        is_locked |= copy.is_locked;
    }
    output.is_locked = is_locked;
}

/// Whether a search for the spender of `outpoint` goes on past `record`.
fn passes_over(record: Option<&TransactionRecord>, outpoint: &OutPoint) -> bool {
    match record {
        Some(record) => !spends_outpoint(&record.transaction.input, outpoint),
        None => false,
    }
}

/// Whether any of `inputs` spends `outpoint`.
fn spends_outpoint(inputs: &[TxIn], outpoint: &OutPoint) -> bool {
    let mut index = 0;
    while index < inputs.len() && inputs[index].previous_output != *outpoint {
        index += 1;
    }
    index < inputs.len()
}

/// Whether any of `inputs` spends an outpoint in `spent`.
fn spends_any_of(inputs: &[TxIn], spent: &BTreeMap<OutPoint, CoreBlockHeight>) -> bool {
    let mut index = 0;
    while index < inputs.len() && !spent.contains_key(&inputs[index].previous_output) {
        index += 1;
    }
    index < inputs.len()
}

/// A record that spends a coin whose funding is shown only now.
struct LateSpender {
    txid: Txid,
    /// The input that spends the coin.
    input: u32,
    outputs: Vec<OutputDetail>,
}

/// The input of `record` that spends `outpoint`, unless the record accounts for it already.
fn unattributed_input(record: &TransactionRecord, outpoint: &OutPoint) -> Option<u32> {
    let inputs = &record.transaction.input;
    let mut index = 0;
    while index < inputs.len() && inputs[index].previous_output != *outpoint {
        index += 1;
    }
    if index == inputs.len() || has_input(&record.input_details, index as u32) {
        return None;
    }
    Some(index as u32)
}

fn has_input(details: &[InputDetail], input: u32) -> bool {
    let mut index = 0;
    while index < details.len() && details[index].index != input {
        index += 1;
    }
    index < details.len()
}

/// Whether the values of `details` and `value` add up to at most `MAX_MONEY`.
fn inputs_in_range(details: &[InputDetail], value: u64) -> bool {
    let mut sum = Some(0);
    for detail in details {
        sum = add_checked(sum, detail.value);
    }
    in_range(add_checked(sum, value))
}

/// `details`, which are in input order, with `input` in its place.
fn with_input(details: &[InputDetail], input: InputDetail) -> Vec<InputDetail> {
    let mut before = Vec::new();
    let mut after = Vec::new();
    for detail in details {
        if detail.index <= input.index {
            before.push(detail.clone());
        } else {
            after.push(detail.clone());
        }
    }
    before.push(input);
    before.extend(after);
    before
}

/// The addresses `account_match` involves that were never used.
fn unused_addresses(account_match: &AccountMatch) -> BTreeSet<Address> {
    let mut unused = BTreeSet::new();
    for info in &account_match.account_type_match.all_involved_addresses() {
        if !info.is_used() {
            unused.insert(info.address.clone());
        }
    }
    unused
}

fn with_addresses(outputs: &[OutputDetail], addresses: &BTreeSet<Address>) -> Vec<OutputDetail> {
    let mut kept = Vec::new();
    for detail in outputs {
        let wanted = match &detail.address {
            Some(address) => addresses.contains(address),
            None => false,
        };
        if wanted {
            kept.push(detail.clone());
        }
    }
    kept
}

fn with_indices(outputs: &[OutputDetail], indices: &BTreeSet<u32>) -> Vec<OutputDetail> {
    let mut kept = Vec::new();
    for detail in outputs {
        if indices.contains(&detail.index) {
            kept.push(detail.clone());
        }
    }
    kept
}

fn indices_not_in(indices: &BTreeSet<u32>, excluded: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut kept = BTreeSet::new();
    for index in indices {
        if !excluded.contains(index) {
            kept.insert(*index);
        }
    }
    kept
}

/// Whether `coins` is a list without `outpoint`.
fn misses(coins: Option<&Vec<Utxo>>, outpoint: &OutPoint) -> bool {
    match coins {
        Some(coins) => coin_at(coins, outpoint).is_none(),
        None => false,
    }
}

fn coin_at<'a>(coins: &'a [Utxo], outpoint: &OutPoint) -> Option<&'a Utxo> {
    let mut index = 0;
    while index < coins.len() && coins[index].outpoint != *outpoint {
        index += 1;
    }
    coins.get(index)
}

fn last_known<T>(first: Option<T>, second: Option<T>) -> Option<T> {
    match second {
        Some(second) => Some(second),
        None => first,
    }
}

pub(super) fn check_same_type(record: &TransactionRecord, transaction_type: TransactionType) {
    debug_assert_eq!(
        record.transaction_type, transaction_type,
        "transaction_type changed between recordings for {}",
        record.txid
    );
}

fn log_inputs_out_of_range(txid: &Txid) {
    tracing::warn!(%txid, "Ignoring transaction amounts beyond MAX_MONEY");
}

fn log_skipped_output(outpoint: &OutPoint, reason: &str) {
    tracing::debug!(outpoint = %outpoint, reason, "Skipping UTXO");
}

fn log_removed_utxo(outpoint: &OutPoint, txid: &Txid) {
    tracing::debug!(outpoint = %outpoint, txid = %txid, "Removed spent UTXO");
}

fn log_doomed_transaction(txid: &Txid) {
    tracing::info!(%txid, "Not crediting a transaction whose input a block already spent");
}

fn spent_set(inputs: &[TxIn]) -> BTreeSet<OutPoint> {
    let mut spent = BTreeSet::new();
    for input in inputs {
        spent.insert(input.previous_output);
    }
    spent
}

/// Whether any of `inputs` spends an outpoint in `spent`.
fn spends_one_of(inputs: &[TxIn], spent: &BTreeSet<OutPoint>) -> bool {
    let mut index = 0;
    while index < inputs.len() && !spent.contains(&inputs[index].previous_output) {
        index += 1;
    }
    index < inputs.len()
}

fn outpoints_not_in(outpoints: &[OutPoint], excluded: &BTreeSet<OutPoint>) -> Vec<OutPoint> {
    let mut kept = Vec::new();
    for outpoint in outpoints {
        if !excluded.contains(outpoint) {
            kept.push(*outpoint);
        }
    }
    kept
}

/// The `outpoints` that none of `txids` created.
fn outpoints_not_of(outpoints: &[OutPoint], txids: &BTreeSet<Txid>) -> Vec<OutPoint> {
    let mut kept = Vec::new();
    for outpoint in outpoints {
        if !txids.contains(&outpoint.txid) {
            kept.push(*outpoint);
        }
    }
    kept
}

/// Records `child` under the transaction each of its `inputs` spends from.
fn add_child(children: &mut HashMap<Txid, Vec<Txid>>, inputs: &[TxIn], child: Txid) {
    for input in inputs {
        let mut siblings = children.remove(&input.previous_output.txid).unwrap_or_default();
        siblings.push(child);
        children.insert(input.previous_output.txid, siblings);
    }
}

/// Adds each of `found` that is not in `seen` to `seen` and `queue`.
fn enqueue_new(found: &[Txid], seen: &mut BTreeSet<Txid>, queue: &mut Vec<Txid>) {
    for txid in found {
        note_descendant_walk_visit();
        if seen.insert(*txid) {
            queue.push(*txid);
        }
    }
}

fn log_dropped_conflict(loser: &Txid, winner: &Txid) {
    tracing::info!(
        conflicted_txid = %loser,
        winning_txid = %winner,
        "Dropped a conflicted transaction: its input was spent by a final transaction"
    );
}

fn to_vec(txids: &BTreeSet<Txid>) -> Vec<Txid> {
    let mut listed = Vec::new();
    for txid in txids {
        listed.push(*txid);
    }
    listed
}

fn outputs_of(outputs: &BTreeMap<OutPoint, Utxo>, txids: &BTreeSet<Txid>) -> Vec<OutPoint> {
    let mut found = Vec::new();
    for outpoint in outputs.keys() {
        if txids.contains(&outpoint.txid) {
            found.push(*outpoint);
        }
    }
    found
}

/// Drops the outputs of `txids` from `outputs` and returns how many there were.
fn forget_outputs_of(outputs: &mut BTreeMap<OutPoint, Utxo>, txids: &BTreeSet<Txid>) -> usize {
    let doomed = outputs_of(outputs, txids);
    for outpoint in &doomed {
        outputs.remove(outpoint);
    }
    doomed.len()
}

/// Appends the outpoints `inputs` spend to `spent`.
fn push_spent(spent: &mut Vec<OutPoint>, inputs: &[TxIn]) {
    for input in inputs {
        spent.push(input.previous_output);
    }
}

/// Rebuild the account-local `spent_outpoints` set from recorded transactions.
///
/// Every input of every recorded transaction is a spend this account has seen,
/// so its `previous_output` belongs in the derived set. The field is not
/// serialized (`#[serde(skip_serializing)]`), so [`Deserialize`] and the test
/// reload simulation reconstruct it through here to stay in lockstep.
///
/// **Derives only from live records.** Under the default
/// `keep-finalized-transactions = off`, a chainlocked record is dropped to
/// just its txid, so its inputs survive only as entries already in the set —
/// which a wholesale rebuild would discard. Callers pruning a subset of
/// records must retain the rest rather than reassigning from this.
fn rebuild_spent_outpoints(keys: &ManagedCoreKeysAccount) -> HashSet<OutPoint> {
    let mut spent = HashSet::new();
    for record in keys.transactions.values() {
        for input in &record.transaction.input {
            spent.insert(input.previous_output);
        }
    }
    spent
}

#[cfg(feature = "serde")]
impl ManagedCoreFundsAccount {
    /// The account these stored parts are of. The spent marks are rebuilt from the records. Claims
    /// and reservations are not stored and start empty.
    pub(crate) fn from_stored(
        keys: ManagedCoreKeysAccount,
        balance: WalletCoreBalance,
        utxos: BTreeMap<OutPoint, Utxo>,
        spent_before_funded: BTreeMap<OutPoint, Utxo>,
        unsettled_spends: BTreeMap<Txid, Vec<Utxo>>,
    ) -> Self {
        let spent_outpoints = rebuild_spent_outpoints(&keys);
        Self {
            keys,
            balance,
            utxos,
            spent_outpoints,
            spent_before_funded,
            claim_guarded_outputs: BTreeMap::new(),
            unsettled_spends,
            reservations: ReservationSet::default(),
        }
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for ManagedCoreFundsAccount {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Helper {
            keys: ManagedCoreKeysAccount,
            balance: WalletCoreBalance,
            utxos: BTreeMap<OutPoint, Utxo>,
            #[serde(default)]
            spent_before_funded: BTreeMap<OutPoint, Utxo>,
            #[serde(default)]
            unsettled_spends: BTreeMap<Txid, Vec<Utxo>>,
        }

        let helper = Helper::deserialize(deserializer)?;

        Ok(ManagedCoreFundsAccount::from_stored(
            helper.keys,
            helper.balance,
            helper.utxos,
            helper.spent_before_funded,
            helper.unsettled_spends,
        ))
    }
}

/// Re-derive `record`'s output roles from `account_match`, against its
/// stored inputs, and its flow when a role changed. Returns whether one did.
fn adopt_owned_outputs(
    record: &mut TransactionRecord,
    account_match: &AccountMatch,
    network: Network,
) -> bool {
    let output_details = TransactionRecord::output_details_for(
        &record.transaction,
        network,
        !record.input_details.is_empty(),
        &account_match.owned_addresses(),
    );
    let adopted = record.replace_output_details(output_details);
    if adopted {
        record.recompute_net_and_direction();
    }
    adopted
}

/// Test-only visit counter for the descendant walk in
/// [`ManagedCoreFundsAccount::drop_conflicted_transactions`].
///
/// Exists so a regression test can pin the walk to a linear number of record
/// visits deterministically, instead of betting on wall-clock time. Compiled
/// out of non-test builds; the production call is an empty inline function.
#[cfg(test)]
pub(crate) mod descendant_walk_instrumentation {
    use std::cell::Cell;

    thread_local! {
        /// Records and index entries examined by the walk on this thread.
        pub static VISITS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn reset() {
        VISITS.with(|visits| visits.set(0));
    }

    pub fn count() -> usize {
        VISITS.with(Cell::get)
    }
}

#[inline]
fn note_descendant_walk_visit() {
    #[cfg(test)]
    descendant_walk_instrumentation::VISITS.with(|visits| visits.set(visits.get() + 1));
}

#[cfg(test)]
mod conflict_sweep_walk_tests {
    use super::*;
    use crate::account::AccountType;
    use crate::account::StandardAccountType;
    use crate::managed_account::transaction_record::TransactionDirection;
    use crate::test_utils::in_block;
    use crate::ChildIndex;
    use dashcore::ephemerealdata::instant_lock::InstantLock;
    use dashcore::ScriptBuf;
    use dashcore::Witness;

    fn outpoint(seed: u32, vout: u32) -> OutPoint {
        let mut raw = [0u8; 32];
        raw[..4].copy_from_slice(&seed.to_le_bytes());
        raw[31] = 0xaa;
        OutPoint {
            txid: Txid::from_byte_array(raw),
            vout,
        }
    }

    /// A transaction spending `inputs`, with two outputs so descendants and
    /// branches have distinct vouts to claim.
    fn spend(inputs: Vec<OutPoint>) -> Transaction {
        Transaction {
            version: 2,
            lock_time: 0,
            input: inputs
                .into_iter()
                .map(|previous_output| TxIn {
                    previous_output,
                    script_sig: ScriptBuf::new(),
                    sequence: 0xffffffff,
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![
                TxOut {
                    value: 10_000,
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: 20_000,
                    script_pubkey: ScriptBuf::new(),
                },
            ],
            special_transaction_payload: None,
        }
    }

    fn insert(
        account: &mut ManagedCoreFundsAccount,
        tx: &Transaction,
        context: TransactionContext,
    ) {
        let record = TransactionRecord::new(
            tx.clone(),
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            context,
            TransactionType::Standard,
            TransactionDirection::Outgoing,
            Vec::new(),
            Vec::new(),
            0,
        );
        account.keys.transactions_mut().insert(record.txid, record);
    }

    /// The descendant closure sweeps a loser's whole unconfirmed chain —
    /// including a diamond join reached through two swept parents, exactly
    /// once — while the carve-outs hold: a confirmed record is never
    /// followed, an InstantSend-locked record is never followed, and
    /// everything reachable only through either of them survives, as does an
    /// unrelated record.
    #[test]
    fn the_walk_sweeps_the_closure_and_respects_the_carve_outs() {
        let mut account = ManagedCoreFundsAccount::dummy_bip44();
        let contested = outpoint(0, 0);

        // A chain of six unconfirmed spends rooted on the contested coin.
        let mut chain = vec![spend(vec![contested])];
        for depth in 1..6 {
            let parent = chain[depth - 1].txid();
            chain.push(spend(vec![OutPoint {
                txid: parent,
                vout: 0,
            }]));
        }
        for tx in &chain {
            insert(&mut account, tx, TransactionContext::Mempool);
        }

        // A diamond: one record claiming outputs of two swept ancestors.
        let diamond = spend(vec![
            OutPoint {
                txid: chain[3].txid(),
                vout: 1,
            },
            OutPoint {
                txid: chain[4].txid(),
                vout: 1,
            },
        ]);
        insert(&mut account, &diamond, TransactionContext::Mempool);

        // Carve-outs branching off the chain: a confirmed record and an
        // IS-locked record, each with an unconfirmed child of its own.
        let confirmed_branch = spend(vec![OutPoint {
            txid: chain[2].txid(),
            vout: 1,
        }]);
        insert(&mut account, &confirmed_branch, in_block(90));
        let confirmed_child = spend(vec![OutPoint {
            txid: confirmed_branch.txid(),
            vout: 0,
        }]);
        insert(&mut account, &confirmed_child, TransactionContext::Mempool);

        let locked_branch = spend(vec![OutPoint {
            txid: chain[1].txid(),
            vout: 1,
        }]);
        insert(
            &mut account,
            &locked_branch,
            TransactionContext::InstantSend(InstantLock::default()),
        );
        let locked_child = spend(vec![OutPoint {
            txid: locked_branch.txid(),
            vout: 0,
        }]);
        insert(&mut account, &locked_child, TransactionContext::Mempool);

        // A record with no connection to the chain at all.
        let unrelated = spend(vec![outpoint(999, 0)]);
        insert(&mut account, &unrelated, TransactionContext::Mempool);

        // The winner takes the contested coin in a block.
        let winner = spend(vec![contested, outpoint(1, 0)]);
        let sweep = account.drop_conflicted_transactions(&winner, &in_block(100));

        let mut expected: Vec<Txid> = chain.iter().map(Transaction::txid).collect();
        expected.push(diamond.txid());
        expected.sort_unstable();
        let mut swept = sweep.txids.clone();
        swept.sort_unstable();
        assert_eq!(
            swept, expected,
            "the whole rooted chain and the diamond are swept, each exactly once, \
             and nothing else"
        );

        for survivor in
            [&confirmed_branch, &confirmed_child, &locked_branch, &locked_child, &unrelated]
        {
            assert!(
                account.transactions().contains_key(&survivor.txid()),
                "a record behind a carve-out must survive the sweep"
            );
        }
        for loser in &expected {
            assert!(!account.transactions().contains_key(loser), "a swept record must be gone");
        }
    }

    /// A deep unconfirmed chain — the shape a peer controls — is swept with a
    /// linear number of record visits.
    ///
    /// The bound is deterministic, counted by test-only instrumentation
    /// rather than wall-clock time: one visit per retained record to build
    /// the parent→children index, plus one per edge followed. The previous
    /// per-generation rescan of the whole history would count roughly
    /// depth × history visits here — about five million against a bound of
    /// seventy-five hundred — so a regression to that shape fails loudly.
    #[test]
    fn a_deep_chain_is_swept_with_linearly_many_visits() {
        const DEPTH: usize = 2_000;
        const UNRELATED: u32 = 500;

        let mut account = ManagedCoreFundsAccount::dummy_bip44();
        let contested = outpoint(0, 0);

        let mut chain = vec![spend(vec![contested])];
        for depth in 1..DEPTH {
            let parent = chain[depth - 1].txid();
            chain.push(spend(vec![OutPoint {
                txid: parent,
                vout: 0,
            }]));
        }
        for tx in &chain {
            insert(&mut account, tx, TransactionContext::Mempool);
        }
        for seed in 0..UNRELATED {
            let tx = spend(vec![outpoint(10_000 + seed, 0)]);
            insert(&mut account, &tx, TransactionContext::Mempool);
        }
        let records = DEPTH + UNRELATED as usize;

        let winner = spend(vec![contested, outpoint(1, 0)]);
        descendant_walk_instrumentation::reset();
        let sweep = account.drop_conflicted_transactions(&winner, &in_block(100));

        assert_eq!(sweep.txids.len(), DEPTH, "every link of the chain is swept");
        let visits = descendant_walk_instrumentation::count();
        assert!(
            visits <= 3 * records,
            "the walk must stay linear in records plus edges: {visits} visits \
             against {records} records"
        );
    }
}
