//! Helper methods for ManagedWalletInfo

use super::chain_events::listed;
use super::ManagedWalletInfo;
use crate::account::account_collection::PlatformPaymentAccountKey;
use crate::account::ManagedCoreFundsAccount;
use crate::account::TransactionRecord;
use crate::managed_account::account_step::AccountStep;
use crate::managed_account::managed_platform_account::ManagedPlatformAccount;
use crate::managed_account::ManagedCoreKeysAccount;
use crate::transaction_checking::TransactionContext;
use crate::ChildIndex;
use crate::Utxo;
use dashcore::{OutPoint, Transaction, TxIn, Txid};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// What [`ManagedWalletInfo::abandon_transaction`] removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonOutcome {
    /// Every transaction dropped: the root and its recorded descendants.
    pub abandoned: BTreeSet<Txid>,
    /// How many UTXOs those transactions had contributed.
    pub utxos_removed: usize,
    /// How many transaction records were actually dropped. Distinct from
    /// `abandoned.len()`, which counts what was *asked* for.
    pub records_removed: usize,
}

impl AbandonOutcome {
    /// Whether no record and no UTXO was removed.
    ///
    /// `abandoned` always contains the root, whether or not the wallet held
    /// anything for it, so it cannot answer this on its own — a root the
    /// wallet never recorded removes nothing.
    ///
    /// A spent-output claim naming an abandoned transaction is released even
    /// when this is `true`, changing no balance and nothing in a snapshot.
    pub fn is_empty(&self) -> bool {
        self.records_removed == 0 && self.utxos_removed == 0
    }
}

/// Whether `record` can be abandoned: nothing settled it. An InstantSend lock settles a
/// transaction against a double spend just as a block does.
fn is_unsettled(record: &TransactionRecord) -> bool {
    !record.context.confirmed() && !record.context.is_instant_send()
}

/// Whether one of `inputs` spends an output of a transaction in `txids`.
fn spends_outputs_of(inputs: &[TxIn], txids: &BTreeSet<Txid>) -> bool {
    let mut index = 0;
    while index < inputs.len() && !txids.contains(&inputs[index].previous_output.txid) {
        index += 1;
    }
    index < inputs.len()
}

/// Txids in `records` that spend an output of anything in `abandoned`.
///
/// Settled records are never followed — what they spent was real.
fn collect_spenders_of_records(
    records: &BTreeMap<Txid, TransactionRecord>,
    abandoned: &BTreeSet<Txid>,
    into: &mut BTreeSet<Txid>,
) {
    for (txid, record) in records {
        let follows = is_unsettled(record)
            && !abandoned.contains(txid)
            && spends_outputs_of(&record.transaction.input, abandoned);
        if follows {
            into.insert(*txid);
        }
    }
}

/// Removes from every funds account what a final `tx` beat.
struct DropLosers<'a> {
    tx: &'a Transaction,
    context: &'a TransactionContext,
    txids: Vec<Txid>,
    released: Vec<OutPoint>,
    /// The coins the removed transactions had spent, one list per funds account.
    taken: Vec<Vec<Utxo>>,
}

impl AccountStep for DropLosers<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let swept = account.drop_conflicted_transactions(self.tx, self.context);
        self.txids.extend(swept.txids);
        self.released.extend(swept.released_outpoints);
        self.taken.push(swept.taken);
        self
    }
}

/// Removes records from keys-only accounts. An asset lock is recorded in its funding account
/// and in the identity account it pays.
struct ForgetKeyRecords<'a> {
    txids: &'a BTreeSet<Txid>,
}

impl AccountStep for ForgetKeyRecords<'_> {
    fn on_funds(self, _account: &mut ManagedCoreFundsAccount) -> Self {
        self
    }

    fn on_keys(self, account: &mut ManagedCoreKeysAccount) -> Self {
        account.forget_records(self.txids);
        self
    }
}

/// Abandons `txids` in every account.
struct Abandon<'a> {
    txids: &'a BTreeSet<Txid>,
    utxos_removed: usize,
    records_removed: usize,
}

impl AccountStep for Abandon<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let removed = account.apply_abandon(self.txids);
        self.utxos_removed += removed.utxos;
        self.records_removed += removed.records;
        self
    }

    // A record left in a keys-only account makes `is_new` false on a later
    // re-sighting, so the funds account never re-records the transaction and
    // never re-marks its input spent.
    fn on_keys(mut self, account: &mut ManagedCoreKeysAccount) -> Self {
        self.records_removed += account.forget_records(self.txids);
        self
    }
}

/// Drops the outputs kept aside for claims on `outpoints`.
struct DropGuarded<'a> {
    outpoints: &'a [OutPoint],
}

impl AccountStep for DropGuarded<'_> {
    fn on_funds(self, account: &mut ManagedCoreFundsAccount) -> Self {
        for outpoint in self.outpoints {
            account.claim_guarded_outputs.remove(outpoint);
        }
        self
    }
}

/// Whether a transaction holding a coin's funding is confirmed, and its height when known.
#[derive(Clone, Copy)]
struct FundingState {
    confirmed: bool,
    height: Option<u32>,
}

/// How `records` has `txid`.
fn recorded_state(
    records: &BTreeMap<Txid, TransactionRecord>,
    txid: &Txid,
) -> Option<FundingState> {
    let context = &records.get(txid)?.context;
    Some(FundingState {
        confirmed: context.confirmed(),
        height: Some(context.height_or_zero()),
    })
}

/// Credits coins again in the accounts they were taken from.
struct GiveBack<'a> {
    taken: &'a [Vec<Utxo>],
    /// The list in `taken` of the next funds account.
    next: usize,
    released: &'a BTreeSet<OutPoint>,
    funding: &'a BTreeMap<Txid, FundingState>,
    instant_send_locks: &'a HashSet<Txid>,
    observed_spent: &'a BTreeMap<OutPoint, u32>,
    spent_claims: &'a BTreeMap<OutPoint, Option<Txid>>,
    credited: bool,
}

impl GiveBack<'_> {
    /// `coin` as it is credited again, `None` when it stays out.
    fn restored(&self, mut coin: Utxo) -> Option<Utxo> {
        if !self.released.contains(&coin.outpoint) {
            return None;
        }
        let funding = *self.funding.get(&coin.outpoint.txid)?;
        coin.is_confirmed = funding.confirmed;
        if let Some(height) = funding.height {
            coin.height = height;
        }
        coin.is_instantlocked =
            coin.is_instantlocked || self.instant_send_locks.contains(&coin.outpoint.txid);
        Some(coin)
    }
}

impl AccountStep for GiveBack<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        if self.next < self.taken.len() {
            // A funding processed again after its coin was taken left a newer copy under one of
            // the coin's spenders. The highest copy goes in last, so it is the one kept.
            for coin in by_height(&self.taken[self.next]) {
                if let Some(coin) = self.restored(coin) {
                    let credited = account.take_in_output(
                        coin,
                        Vec::new(),
                        self.observed_spent,
                        Some(self.spent_claims),
                        None,
                    );
                    self.credited = self.credited || credited;
                }
            }
            self.next += 1;
        }
        self
    }
}

/// `coins` from the lowest height to the highest, in the same order within a height.
fn by_height(coins: &[Utxo]) -> Vec<Utxo> {
    let mut heights: BTreeMap<u32, Vec<Utxo>> = BTreeMap::new();
    for coin in coins {
        let mut same_height = heights.remove(&coin.height).unwrap_or_default();
        same_height.push(coin.clone());
        heights.insert(coin.height, same_height);
    }
    let mut sorted = Vec::new();
    for same_height in heights.values() {
        for coin in same_height {
            sorted.push(coin.clone());
        }
    }
    sorted
}

fn txid_set(txids: &[Txid]) -> BTreeSet<Txid> {
    let mut set = BTreeSet::new();
    for txid in txids {
        set.insert(*txid);
    }
    set
}

fn outpoint_set(outpoints: &[OutPoint]) -> BTreeSet<OutPoint> {
    let mut set = BTreeSet::new();
    for outpoint in outpoints {
        set.insert(*outpoint);
    }
    set
}

fn names_one_of(claimant: &Option<Txid>, txids: &BTreeSet<Txid>) -> bool {
    match claimant {
        Some(txid) => txids.contains(txid),
        None => false,
    }
}

fn log_refused_abandon(txid: &Txid) {
    tracing::warn!(
        txid = %txid,
        "refusing to abandon a transaction the wallet holds as settled"
    );
}

/// What [`ManagedWalletInfo::sweep_conflicts`] removed from the wallet: the
/// union, across every account swept, of the per-account `ConflictSweep`s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalletConflictSweep {
    /// Loser txids removed, deduplicated — one transaction can be recorded
    /// in several accounts, so the per-account results overlap.
    pub txids: Vec<Txid>,
    /// Outpoints the sweep left with nothing in the wallet guarding them,
    /// deduplicated: inputs of the removed losers that no surviving record
    /// spends, and outpoints whose spent-output claim named a removed loser.
    /// One still guarded — by a mark an account that holds funds keeps from
    /// its own records, ChainLocked ones included, or by a claim — is
    /// withheld.
    /// Wallet-scoped rather than attributed per loser: a
    /// caller mirroring wallet state only needs to know which coins came free, not which
    /// loser freed which.
    pub released_outpoints: Vec<OutPoint>,
}

impl WalletConflictSweep {
    /// Whether the sweep removed no transaction and released no outpoint.
    ///
    /// Spent-output claims on the inputs of a final transaction turn permanent
    /// even when this is `true`, changing no balance and nothing in a snapshot.
    ///
    /// Both fields are checked even though only a removal can free an
    /// outpoint today, so the second can never be non-empty on its own.
    /// Callers use this to decide whether wallet state was modified, and a
    /// release that stopped riding along with a removal would otherwise stop
    /// marking the wallet dirty — silently, and only visible later as a coin
    /// still marked spent after a restart.
    pub fn is_empty(&self) -> bool {
        self.txids.is_empty() && self.released_outpoints.is_empty()
    }
}

impl ManagedWalletInfo {
    /// Drop the outputs of every recorded transaction that `tx` provably beat
    /// to one of its inputs, across the whole wallet.
    ///
    /// Wallet-wide on purpose, and deliberately not gated on relevance. Two
    /// separate gaps make an account-local, relevance-gated sweep miss the
    /// cases that matter:
    ///
    /// * Pooled funding puts a loser's change in an account the winner never
    ///   touches, so sweeping only the winner's accounts leaves it credited —
    ///   and as *trusted* change it is counted confirmed and is spendable.
    /// * Relevance is computed from matching outputs and from inputs still
    ///   present in `utxos`, but the loser already removed the shared input.
    ///   A winner that spends our coin and pays only external addresses is
    ///   therefore classified irrelevant, and no account is visited at all.
    ///
    /// Returns the txids removed, so a caller mirroring wallet state can
    /// learn those rows are gone — nothing else in the event surface reports
    /// a removal, and a mirror that misses it replays the dead transaction.
    /// Also returns the outpoints released as a side effect, for the same
    /// reason: the winner is not guaranteed to appear anywhere the caller can
    /// see, so the set cannot be re-derived from the txids.
    ///
    /// Spent-output claims (see [`Self::restore_spent_outpoints`]) are
    /// settled as well. One on an input of `tx` becomes a permanent guard
    /// whoever its claimant is, record or not, since `tx` is final. One
    /// naming a removed loser is released; what is then reported released is
    /// on [`WalletConflictSweep::released_outpoints`].
    pub fn sweep_conflicts(
        &mut self,
        tx: &Transaction,
        context: &TransactionContext,
    ) -> WalletConflictSweep {
        if context.confirmed() || context.is_instant_send() {
            self.settle_claims(tx);
        }
        let DropLosers {
            txids,
            mut released,
            taken,
            ..
        } = self.accounts.step_all(DropLosers {
            tx,
            context,
            txids: Vec::new(),
            released: Vec::new(),
            taken: Vec::new(),
        });
        if txids.is_empty() {
            return WalletConflictSweep {
                txids,
                released_outpoints: released,
            };
        }
        // One transaction can be recorded in several accounts, so the
        // per-account results overlap.
        let removed = txid_set(&txids);
        // Left behind, a record in a keys-only account keeps claiming the
        // loser's inputs in `unclaimed` below.
        self.accounts.step_all(ForgetKeyRecords {
            txids: &removed,
        });
        self.recompute_balance();
        released.extend(self.release_spent_claims(&removed));
        released.sort_unstable();
        released.dedup();
        let released = self.unclaimed(released, &removed);
        self.give_back(&taken, &released);
        WalletConflictSweep {
            txids: listed(&removed),
            released_outpoints: released,
        }
    }

    /// Makes the spent-output claims on the inputs of the final `tx` permanent.
    fn settle_claims(&mut self, tx: &Transaction) {
        for input in &tx.input {
            if self.spent_claims.contains_key(&input.previous_output) {
                self.spent_claims.insert(input.previous_output, None);
            }
        }
    }

    /// The outpoints among `released` that nothing in the wallet guards or spends any more.
    /// `removed` are the transactions a sweep removed: their outputs are no coins.
    ///
    /// Each account decides what it released from its own records alone. Pooled funding puts
    /// the spender of a coin in other accounts than the coin, so only every account's records,
    /// marks and the claims together can tell that a coin came free. The winner that triggered
    /// the sweep needs no check: `drop_conflicted_transactions` already withholds its inputs.
    ///
    /// The surviving inputs are collected once and probed by hash. A peer can hand the wallet a
    /// transaction with as many inputs as it likes, so scanning the records per candidate would
    /// cost `O(released × retained history)`.
    fn unclaimed(&self, released: Vec<OutPoint>, removed: &BTreeSet<Txid>) -> Vec<OutPoint> {
        if released.is_empty() {
            return released;
        }
        let spent = self.recorded_spends();
        let mut unclaimed = Vec::new();
        for outpoint in released {
            let taken = spent.contains(&outpoint)
                || removed.contains(&outpoint.txid)
                || self.is_guarded(&outpoint);
            if !taken {
                unclaimed.push(outpoint);
            }
        }
        unclaimed
    }

    /// What the records of every account spend.
    fn recorded_spends(&self) -> HashSet<OutPoint> {
        let mut spent = HashSet::new();
        for account in self.accounts.all_accounts() {
            for record in account.transactions().values() {
                for input in &record.transaction.input {
                    spent.insert(input.previous_output);
                }
            }
        }
        spent
    }

    /// Whether a claim or an account's spent mark keeps `outpoint` from being a coin.
    fn is_guarded(&self, outpoint: &OutPoint) -> bool {
        let mut guarded = self.spent_claims.contains_key(outpoint);
        for account in self.accounts.all_accounts() {
            guarded = guarded || account.is_outpoint_spent(outpoint);
        }
        guarded
    }

    /// Credits again each coin in `taken`, one list per funds account in order, that `released`
    /// names, while an account holds its funding as confirmed, InstantSend-locked or finalized.
    /// Its confirmation and lock come from that funding as it is now.
    fn give_back(&mut self, taken: &[Vec<Utxo>], released: &[OutPoint]) {
        let funding = self.funding_states(taken);
        let released = outpoint_set(released);
        let given = self.accounts.step_all(GiveBack {
            taken,
            next: 0,
            released: &released,
            funding: &funding,
            instant_send_locks: &self.instant_send_locks,
            observed_spent: &self.observed_spent_outpoints,
            spent_claims: &self.spent_claims,
            credited: false,
        });
        if given.credited {
            self.recompute_balance();
        }
    }

    /// The state of the transactions that funded the coins in `taken`.
    fn funding_states(&self, taken: &[Vec<Utxo>]) -> BTreeMap<Txid, FundingState> {
        let mut txids = BTreeSet::new();
        for coins in taken {
            for coin in coins {
                txids.insert(coin.outpoint.txid);
            }
        }
        let mut states = BTreeMap::new();
        for txid in &txids {
            if let Some(state) = self.funding_state(txid) {
                states.insert(*txid, state);
            }
        }
        states
    }

    /// How `txid` stands, if an account holds it confirmed,
    /// InstantSend-locked or finalized. A finalized transaction keeps no height. A coin of an
    /// unconfirmed, unlocked funding is credited when that funding is mined, if it ever is.
    fn funding_state(&self, txid: &Txid) -> Option<FundingState> {
        let mut recorded = None;
        let mut known = false;
        for account in self.accounts.all_accounts() {
            if recorded.is_none() {
                recorded = recorded_state(account.transactions(), txid);
            }
            known = known || account.has_transaction(txid);
        }
        match recorded {
            Some(state) if state.confirmed || self.instant_send_locks.contains(txid) => Some(state),
            Some(_) => None,
            None if known => Some(FundingState {
                confirmed: true,
                height: None,
            }),
            None => None,
        }
    }

    /// Release every spent-output claim whose claimant is in `removed`, with
    /// the output an account kept for it, whether or not the claimant has a
    /// record. Returns the outpoints released, except outputs of a removed
    /// transaction: those are not coins coming free, they never existed.
    fn release_spent_claims(&mut self, removed: &BTreeSet<Txid>) -> Vec<OutPoint> {
        let mut claimed = Vec::new();
        for (outpoint, claimant) in &self.spent_claims {
            if names_one_of(claimant, removed) {
                claimed.push(*outpoint);
            }
        }
        for outpoint in &claimed {
            self.spent_claims.remove(outpoint);
        }
        self.accounts.step_all(DropGuarded {
            outpoints: &claimed,
        });
        let mut released = Vec::new();
        for outpoint in claimed {
            if !removed.contains(&outpoint.txid) {
                released.push(outpoint);
            }
        }
        released
    }

    /// Whether any account holds `txid` as settled by the network.
    ///
    /// Settled means chainlock-finalized, in a block, **or InstantSend-locked**
    /// — an IS lock is final against a double spend under DIP-10, so the coins
    /// it moved are as irreversibly gone as a block's. `is_confirmed()` covers
    /// only the first two, which is why the lock is checked explicitly.
    ///
    /// A finalized transaction may keep only its txid, so both the retained
    /// set and the live record have to be consulted. Keys-only accounts are
    /// included: they hold records too, and a settled record there is just as
    /// authoritative.
    pub fn transaction_is_settled(&self, txid: &Txid) -> bool {
        let mut settled = false;
        for account in self.accounts.all_accounts() {
            settled = settled || account.holds_settled(txid);
        }
        settled
    }

    /// Abandon `root` and every recorded transaction descending from it.
    ///
    /// A transaction the network never accepted still mutated this wallet:
    /// its outputs were credited and its inputs marked spent. Nothing reverses
    /// that on its own — the transaction is in no block, so no block
    /// processing revisits it — and further transactions can be built on its
    /// change, each inheriting the same fiction. Left alone the whole chain
    /// sits in the `unconfirmed` bucket permanently, as money the wallet
    /// displays and does not have.
    ///
    /// The walk is transitive and wallet-wide — every account that holds
    /// records, funds-bearing or keys-only. Pooled funding spreads a
    /// transaction's inputs across account families, so a descendant's change
    /// can land in an account holding none of the root; and an asset-lock
    /// funding transaction is recorded in both its funding account and the
    /// identity account it pays. Confirmed and
    /// finalized transactions are never followed — they are settled on chain,
    /// so whatever they spent was real.
    ///
    /// **This call asserts that the root is dead; it does not establish it.**
    /// The p2p network has no negative signal — modern Dash Core removed BIP61
    /// `reject` — so silence is not proof, and a transaction that merely went
    /// quiet may still be live in a miner's mempool. Abandoning such a
    /// transaction re-exposes its inputs to coin selection and invites a
    /// double-spend. Only call this where the death is known: a build that
    /// provably never reached the network, or an explicit user decision. The
    /// judgement belongs to the layer that owns broadcast policy.
    ///
    /// The coins the abandoned transactions consumed are released from the
    /// spent set so a rescan can rediscover them, rather than being
    /// re-credited directly: the `Utxo` removed for a spent parent is
    /// discarded by `update_utxos` and `InputDetail` keeps only
    /// index/value/address, so the flags that decide a restored coin's
    /// balance bucket are not retained anywhere.
    ///
    /// Does not recompute the balance — callers batching several abandons
    /// should run `update_balance`
    /// (from [`WalletInfoInterface`])
    /// once at the end.
    pub fn abandon_transaction(&mut self, root: Txid) -> AbandonOutcome {
        self.abandon_transaction_with_spends(root, &BTreeMap::new())
    }

    /// [`abandon_transaction`](Self::abandon_transaction), with an external
    /// view of who spent what.
    ///
    /// The descendant walk normally reads recorded transactions, but a caller
    /// restoring a wallet may hold UTXOs whose creating transactions were
    /// never put back into the in-memory map — leaving the walk unable to see
    /// that one abandoned output funded the next transaction along. Callers
    /// with a persistence mirror can supply `external_spends`, mapping an
    /// outpoint to the transaction that spent it, and the walk follows both.
    ///
    /// An external spender the wallet holds as confirmed or finalized is
    /// **not** followed: the mirror carries no confirmation state of its own,
    /// so without this check a stale row could name a settled transaction and
    /// have its record and UTXOs deleted. The same guard rejects a confirmed
    /// root outright — a transaction in a block spent something real, and
    /// nothing built on it is fiction.
    ///
    /// Spent-output claims naming an abandoned transaction are released as
    /// well, whether or not the wallet holds a record of it (see
    /// [`Self::restore_spent_outpoints`]).
    pub fn abandon_transaction_with_spends(
        &mut self,
        root: Txid,
        external_spends: &BTreeMap<OutPoint, Txid>,
    ) -> AbandonOutcome {
        if self.transaction_is_settled(&root) {
            log_refused_abandon(&root);
            return AbandonOutcome {
                abandoned: BTreeSet::new(),
                utxos_removed: 0,
                records_removed: 0,
            };
        }
        let mut abandoned = BTreeSet::new();
        abandoned.insert(root);
        // Each pass that goes on adds a recorded or external spender, so this
        // terminates.
        while self.abandon_spenders(&mut abandoned, external_spends) {}

        let removed = self.accounts.step_all(Abandon {
            txids: &abandoned,
            utxos_removed: 0,
            records_removed: 0,
        });
        let (utxos_removed, records_removed) = (removed.utxos_removed, removed.records_removed);
        self.release_spent_claims(&abandoned);

        AbandonOutcome {
            abandoned,
            utxos_removed,
            records_removed,
        }
    }

    /// Adds to `abandoned` every unsettled transaction, recorded or named by `external_spends`,
    /// that spends an output of one in it. Returns whether that added any.
    fn abandon_spenders(
        &self,
        abandoned: &mut BTreeSet<Txid>,
        external_spends: &BTreeMap<OutPoint, Txid>,
    ) -> bool {
        let mut found = BTreeSet::new();
        for account in self.accounts.all_accounts() {
            collect_spenders_of_records(account.transactions(), abandoned, &mut found);
        }
        for (outpoint, spender) in external_spends {
            if abandoned.contains(&outpoint.txid) && !self.transaction_is_settled(spender) {
                found.insert(*spender);
            }
        }
        let mut grew = false;
        for txid in &found {
            let added = abandoned.insert(*txid);
            grew = grew || added;
        }
        grew
    }

    // BIP44 Account Helpers

    /// Get the first BIP44 managed account
    pub fn first_bip44_managed_account(&self) -> Option<&ManagedCoreFundsAccount> {
        self.bip44_managed_account_at_index(ChildIndex::ZERO)
    }

    /// Get the first BIP44 managed account (mutable)
    pub fn first_bip44_managed_account_mut(&mut self) -> Option<&mut ManagedCoreFundsAccount> {
        self.bip44_managed_account_at_index_mut(ChildIndex::ZERO)
    }

    /// Get a BIP44 managed account at a specific index
    pub fn bip44_managed_account_at_index(
        &self,
        index: ChildIndex,
    ) -> Option<&ManagedCoreFundsAccount> {
        self.accounts.standard_bip44_accounts.get(&index)
    }

    /// Get a BIP44 managed account at a specific index (mutable)
    pub fn bip44_managed_account_at_index_mut(
        &mut self,
        index: ChildIndex,
    ) -> Option<&mut ManagedCoreFundsAccount> {
        self.accounts.standard_bip44_accounts.get_mut(&index)
    }

    // BIP32 Account Helpers

    /// Get the first BIP32 managed account
    pub fn first_bip32_managed_account(&self) -> Option<&ManagedCoreFundsAccount> {
        self.bip32_managed_account_at_index(ChildIndex::ZERO)
    }

    /// Get the first BIP32 managed account (mutable)
    pub fn first_bip32_managed_account_mut(&mut self) -> Option<&mut ManagedCoreFundsAccount> {
        self.bip32_managed_account_at_index_mut(ChildIndex::ZERO)
    }

    /// Get a BIP32 managed account at a specific index
    pub fn bip32_managed_account_at_index(
        &self,
        index: ChildIndex,
    ) -> Option<&ManagedCoreFundsAccount> {
        self.accounts.standard_bip32_accounts.get(&index)
    }

    /// Get a BIP32 managed account at a specific index (mutable)
    pub fn bip32_managed_account_at_index_mut(
        &mut self,
        index: ChildIndex,
    ) -> Option<&mut ManagedCoreFundsAccount> {
        self.accounts.standard_bip32_accounts.get_mut(&index)
    }

    // CoinJoin Account Helpers

    /// Get the first CoinJoin managed account
    pub fn first_coinjoin_managed_account(&self) -> Option<&ManagedCoreFundsAccount> {
        self.coinjoin_managed_account_at_index(ChildIndex::ZERO)
    }

    /// Get the first CoinJoin managed account (mutable)
    pub fn first_coinjoin_managed_account_mut(&mut self) -> Option<&mut ManagedCoreFundsAccount> {
        self.coinjoin_managed_account_at_index_mut(ChildIndex::ZERO)
    }

    /// Get a CoinJoin managed account at a specific index
    pub fn coinjoin_managed_account_at_index(
        &self,
        index: ChildIndex,
    ) -> Option<&ManagedCoreFundsAccount> {
        self.accounts.coinjoin_accounts.get(&index)
    }

    /// Get a CoinJoin managed account at a specific index (mutable)
    pub fn coinjoin_managed_account_at_index_mut(
        &mut self,
        index: ChildIndex,
    ) -> Option<&mut ManagedCoreFundsAccount> {
        self.accounts.coinjoin_accounts.get_mut(&index)
    }

    // TopUp Account Helpers

    /// Get the first TopUp managed account
    pub fn first_topup_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.identity_topup.values().next()
    }

    /// Get the first TopUp managed account (mutable)
    pub fn first_topup_managed_account_mut(&mut self) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.identity_topup.values_mut().next()
    }

    /// Get a TopUp managed account at a specific registration index
    pub fn topup_managed_account_at_registration_index(
        &self,
        registration_index: ChildIndex,
    ) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.identity_topup.get(&registration_index)
    }

    /// Get a TopUp managed account at a specific registration index (mutable)
    pub fn topup_managed_account_at_registration_index_mut(
        &mut self,
        registration_index: ChildIndex,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.identity_topup.get_mut(&registration_index)
    }

    // Identity Registration Account Helper

    /// Get the identity registration managed account
    pub fn identity_registration_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.identity_registration.as_ref()
    }

    /// Get the identity registration managed account (mutable)
    pub fn identity_registration_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.identity_registration.as_mut()
    }

    // Identity TopUp Not Bound Account Helper

    /// Get the identity top-up not bound managed account
    pub fn identity_topup_not_bound_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.identity_topup_not_bound.as_ref()
    }

    /// Get the identity top-up not bound managed account (mutable)
    pub fn identity_topup_not_bound_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.identity_topup_not_bound.as_mut()
    }

    // Identity Invitation Account Helper

    /// Get the identity invitation managed account
    pub fn identity_invitation_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.identity_invitation.as_ref()
    }

    /// Get the identity invitation managed account (mutable)
    pub fn identity_invitation_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.identity_invitation.as_mut()
    }

    // Provider Voting Keys Account Helper

    /// Get the provider voting keys managed account
    pub fn provider_voting_keys_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.provider_voting_keys.as_ref()
    }

    /// Get the provider voting keys managed account (mutable)
    pub fn provider_voting_keys_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.provider_voting_keys.as_mut()
    }

    // Provider Owner Keys Account Helper

    /// Get the provider owner keys managed account
    pub fn provider_owner_keys_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.provider_owner_keys.as_ref()
    }

    /// Get the provider owner keys managed account (mutable)
    pub fn provider_owner_keys_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.provider_owner_keys.as_mut()
    }

    // Provider Operator Keys Account Helper

    /// Get the provider operator keys managed account
    pub fn provider_operator_keys_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.provider_operator_keys.as_ref()
    }

    /// Get the provider operator keys managed account (mutable)
    pub fn provider_operator_keys_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.provider_operator_keys.as_mut()
    }

    // Provider Platform Keys Account Helper

    /// Get the provider platform keys managed account
    pub fn provider_platform_keys_managed_account(&self) -> Option<&ManagedCoreKeysAccount> {
        self.accounts.provider_platform_keys.as_ref()
    }

    /// Get the provider platform keys managed account (mutable)
    pub fn provider_platform_keys_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedCoreKeysAccount> {
        self.accounts.provider_platform_keys.as_mut()
    }

    // Platform Payment Account Helpers (DIP-17)

    /// Get the first platform payment managed account
    ///
    /// Returns the platform payment account with the lowest account index and key_class 0.
    pub fn first_platform_payment_managed_account(&self) -> Option<&ManagedPlatformAccount> {
        self.platform_payment_managed_account(ChildIndex::ZERO, ChildIndex::ZERO)
    }

    /// Get the first platform payment managed account (mutable)
    ///
    /// Returns the platform payment account with account index 0 and key_class 0.
    pub fn first_platform_payment_managed_account_mut(
        &mut self,
    ) -> Option<&mut ManagedPlatformAccount> {
        self.platform_payment_managed_account_mut(ChildIndex::ZERO, ChildIndex::ZERO)
    }

    /// Get a platform payment managed account by account index (with default key_class 0)
    pub fn platform_payment_managed_account_at_index(
        &self,
        account_index: ChildIndex,
    ) -> Option<&ManagedPlatformAccount> {
        self.platform_payment_managed_account(account_index, ChildIndex::ZERO)
    }

    /// Get a platform payment managed account by account index (mutable, with default key_class 0)
    pub fn platform_payment_managed_account_at_index_mut(
        &mut self,
        account_index: ChildIndex,
    ) -> Option<&mut ManagedPlatformAccount> {
        self.platform_payment_managed_account_mut(account_index, ChildIndex::ZERO)
    }

    /// Get a platform payment managed account by account index and key class
    pub fn platform_payment_managed_account(
        &self,
        account_index: ChildIndex,
        key_class: ChildIndex,
    ) -> Option<&ManagedPlatformAccount> {
        let key = PlatformPaymentAccountKey {
            account: account_index,
            key_class,
        };
        self.accounts.platform_payment_accounts.get(&key)
    }

    /// Get a platform payment managed account by account index and key class (mutable)
    pub fn platform_payment_managed_account_mut(
        &mut self,
        account_index: ChildIndex,
        key_class: ChildIndex,
    ) -> Option<&mut ManagedPlatformAccount> {
        let key = PlatformPaymentAccountKey {
            account: account_index,
            key_class,
        };
        self.accounts.platform_payment_accounts.get_mut(&key)
    }

    /// Get all platform payment managed accounts
    pub fn all_platform_payment_managed_accounts(&self) -> Vec<&ManagedPlatformAccount> {
        self.accounts.platform_payment_accounts.values().collect()
    }

    /// Get all platform payment managed accounts (mutable)
    pub fn all_platform_payment_managed_accounts_mut(
        &mut self,
    ) -> Vec<&mut ManagedPlatformAccount> {
        self.accounts.platform_payment_accounts.values_mut().collect()
    }

    /// Get the number of platform payment accounts
    pub fn platform_payment_account_count(&self) -> usize {
        self.accounts.platform_payment_accounts.len()
    }

    /// Check if a platform payment account exists
    pub fn has_platform_payment_account(
        &self,
        account_index: ChildIndex,
        key_class: ChildIndex,
    ) -> bool {
        let key = PlatformPaymentAccountKey {
            account: account_index,
            key_class,
        };
        self.accounts.platform_payment_accounts.contains_key(&key)
    }

    // General Helpers

    /// Check if the wallet has any accounts
    pub fn has_accounts(&self) -> bool {
        !self.accounts.is_empty()
    }

    /// Get the total number of accounts across all types
    pub fn account_count(&self) -> usize {
        self.accounts.all_accounts().len()
    }

    /// Get all accounts (mixed funds and keys variants).
    pub fn all_managed_accounts(&self) -> Vec<crate::managed_account::ManagedAccountRef<'_>> {
        self.accounts.all_accounts()
    }
}

#[cfg(test)]
mod unclaimed_tests {
    use super::*;
    use crate::account::{AccountType, StandardAccountType};
    use crate::managed_account::managed_account_trait::ManagedAccountTrait;
    use crate::managed_account::transaction_record::{TransactionDirection, TransactionRecord};
    use crate::managed_account::ManagedCoreFundsAccount;
    use crate::transaction_checking::transaction_router::TransactionType;
    use crate::transaction_checking::TransactionContext;
    use crate::Network;
    use dashcore::{OutPoint, ScriptBuf, Transaction, TxIn, Txid, Witness};

    fn outpoint(seed: u32) -> OutPoint {
        let mut raw = [0u8; 32];
        raw[..4].copy_from_slice(&seed.to_le_bytes());
        OutPoint {
            txid: Txid::from_byte_array(raw),
            vout: 0,
        }
    }

    /// A surviving record spending `input`, identified by `seed`.
    fn record_spending(seed: u32, input: OutPoint) -> TransactionRecord {
        let tx = Transaction {
            version: 2,
            lock_time: 0,
            input: vec![TxIn {
                previous_output: input,
                script_sig: ScriptBuf::new(),
                sequence: 0xffffffff,
                witness: Witness::new(),
            }],
            output: vec![],
            special_transaction_payload: None,
        };
        let mut record = TransactionRecord::new(
            tx,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            TransactionContext::Mempool,
            TransactionType::Standard,
            TransactionDirection::Outgoing,
            Vec::new(),
            Vec::new(),
            0,
        );
        let mut raw = [0u8; 32];
        raw[..4].copy_from_slice(&seed.to_le_bytes());
        raw[31] = 0xff;
        record.txid = Txid::from_byte_array(raw);
        record
    }

    /// A large release set against a large surviving history.
    ///
    /// Neither side is bounded by anything the wallet controls: a peer can
    /// hand it a transaction with as many inputs as it likes that pays an
    /// address the wallet owns, and the history is simply whatever the
    /// wallet has retained. Probing the records per candidate is
    /// `O(released × history)` — at these sizes that is 16 million input
    /// comparisons, which is what this pins against; collecting the claimed
    /// inputs once makes it one pass plus hashed lookups.
    ///
    /// The assertion is ordinary correctness: half the candidates are
    /// claimed by a surviving record and must be withheld, half are not and
    /// must survive. The size is the point.
    #[test]
    fn a_large_release_set_against_a_large_history_is_partitioned_correctly() {
        const HISTORY: u32 = 4_000;
        const RELEASED: u32 = 4_000;

        let mut account = ManagedCoreFundsAccount::dummy_bip44();
        // The first HISTORY outpoints are each claimed by a surviving record.
        for seed in 0..HISTORY {
            let record = record_spending(seed, outpoint(seed));
            account.transactions_mut().insert(record.txid, record);
        }
        let mut wallet = ManagedWalletInfo::new(Network::Testnet, [0; 32]);
        wallet.accounts.standard_bip44_accounts.insert(ChildIndex::ZERO, account);

        // Candidates: the claimed half, plus an equal number nothing spends.
        let released = (0..RELEASED * 2).map(outpoint).collect();
        let unclaimed = wallet.unclaimed(released, &BTreeSet::new());

        assert_eq!(
            unclaimed.len(),
            RELEASED as usize,
            "every claimed candidate is withheld and every unclaimed one survives"
        );
        assert!(unclaimed.iter().all(|o| {
            u32::from_le_bytes(o.txid.as_byte_array()[..4].try_into().expect("4 bytes")) >= HISTORY
        }));
    }
}
