//! What forks, ChainLocks and InstantSend locks do to the wallet, and its balance.
//! [`WalletInfoInterface`](super::wallet_info_interface::WalletInfoInterface) forwards here.

use super::wallet_info_interface::Truncation;
use super::ManagedWalletInfo;
use crate::account::AccountType;
use crate::managed_account::account_step::AccountStep;
use crate::managed_account::{ManagedCoreFundsAccount, ManagedCoreKeysAccount};
use crate::transaction_checking::TransactionContext;
use crate::WalletCoreBalance;
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::ephemerealdata::instant_lock::InstantLock;
use dashcore::prelude::CoreBlockHeight;
use dashcore::{OutPoint, Transaction, Txid};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Brings lock flags and balances up to date and adds the balances up.
struct RefreshBalance<'a> {
    locked: &'a BTreeSet<OutPoint>,
    height: CoreBlockHeight,
    total: WalletCoreBalance,
}

impl AccountStep for RefreshBalance<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let stale = account.stale_lock_flags(self.locked);
        account.set_lock_flags(&stale, self.locked);
        account.update_balance(self.height);
        self.total += account.balance;
        self
    }
}

/// Promotes the records a ChainLock at `height` makes final.
struct Finalize {
    height: CoreBlockHeight,
    promoted: Vec<(AccountType, Vec<Txid>)>,
}

impl Finalize {
    fn note(mut self, account_type: AccountType, promoted: Vec<Txid>) -> Self {
        if !promoted.is_empty() {
            self.promoted.push((account_type, promoted));
        }
        self
    }
}

impl AccountStep for Finalize {
    fn on_funds(self, account: &mut ManagedCoreFundsAccount) -> Self {
        let promoted = account.apply_chain_lock(self.height);
        self.note(account.keys().managed_account_type.to_account_type(), promoted)
    }

    fn on_keys(self, account: &mut ManagedCoreKeysAccount) -> Self {
        let promoted = account.apply_chain_lock(self.height);
        self.note(account.managed_account_type.to_account_type(), promoted)
    }
}

/// Drops what was recorded above `height`.
struct Truncate<'a> {
    height: CoreBlockHeight,
    dropped_spends: &'a BTreeSet<OutPoint>,
    instant_send_locks: &'a HashSet<Txid>,
    spent_claims: &'a BTreeMap<OutPoint, Option<Txid>>,
    txids: BTreeSet<Txid>,
    unconfirmed_txids: BTreeSet<Txid>,
    restored_outpoints: Vec<OutPoint>,
}

impl AccountStep for Truncate<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let truncation = account.truncate_above(
            self.height,
            self.dropped_spends,
            self.instant_send_locks,
            self.spent_claims,
        );
        for txid in truncation.txids {
            self.txids.insert(txid);
        }
        for txid in truncation.unconfirmed_txids {
            self.unconfirmed_txids.insert(txid);
        }
        self.restored_outpoints.extend(truncation.restored_outpoints);
        self
    }

    fn on_keys(mut self, account: &mut ManagedCoreKeysAccount) -> Self {
        for txid in account.recorded_above(self.height) {
            if self.instant_send_locks.contains(&txid) {
                account.unconfirm_record(&txid);
                self.unconfirmed_txids.insert(txid);
            } else {
                account.transactions.remove(&txid);
                self.txids.insert(txid);
            }
        }
        self
    }
}

/// Marks the coins and records of `txid` InstantSend-locked.
struct LockTransaction<'a> {
    txid: &'a Txid,
    lock: &'a InstantLock,
    any_changed: bool,
    transaction: Option<Transaction>,
}

impl AccountStep for LockTransaction<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let marked = account.mark_utxos_instant_send(self.txid);
        self.any_changed = self.any_changed || marked;
        self.on_keys(account.keys_mut())
    }

    fn on_keys(mut self, account: &mut ManagedCoreKeysAccount) -> Self {
        let changed = account.lock_record(self.txid, self.lock);
        self.any_changed = self.any_changed || changed;
        self.transaction = match self.transaction {
            Some(transaction) => Some(transaction),
            None => account.transaction(self.txid),
        };
        self
    }
}

impl ManagedWalletInfo {
    /// Recomputes every balance. Only accounts whose funds are this wallet's count.
    pub(crate) fn recompute_balance(&mut self) {
        // The locked bucket is read from each coin's lock flag, which follows
        // the wallet's lock set, so every flag is brought up to date first.
        let refreshed = self.accounts.step_funding(RefreshBalance {
            locked: &self.locked_outpoints,
            height: self.metadata.last_processed_height,
            total: WalletCoreBalance::default(),
        });
        self.balance = refreshed.total;
    }

    /// Makes final what is in blocks at or below `chain_lock`. Returns the promoted
    /// transactions of each account that has any, and whether this is the highest ChainLock.
    pub(super) fn finalize_up_to(
        &mut self,
        chain_lock: ChainLock,
    ) -> (Vec<(AccountType, Vec<Txid>)>, bool) {
        // Keys-only accounts take part: they hold transactions such as identity
        // registrations and asset locks, whose records are dropped once
        // chainlocked too.
        let finalized = self.accounts.step_all(Finalize {
            height: chain_lock.block_height,
            promoted: Vec::new(),
        });
        let advance = match &self.metadata.last_applied_chain_lock {
            Some(existing) => chain_lock.block_height > existing.block_height,
            None => true,
        };
        if advance {
            self.metadata.last_applied_chain_lock = Some(chain_lock);
        }
        // Must run after both the per-account promotion and the metadata
        // advance, so the finality boundary reflects this chainlock.
        self.prune_finalized_observed_spends();
        (finalized.promoted, advance)
    }

    pub(super) fn note_final_height(&mut self, height: CoreBlockHeight) {
        let advance = match self.noted_chain_lock_height {
            Some(noted) => height > noted,
            None => true,
        };
        if advance {
            self.noted_chain_lock_height = Some(height);
            self.prune_finalized_observed_spends();
        }
    }

    /// Drops what the wallet saw in blocks above `height`. Fails with the height of the last
    /// ChainLock when that is above `height`.
    pub(super) fn drop_blocks_above(
        &mut self,
        height: CoreBlockHeight,
    ) -> Result<Truncation, CoreBlockHeight> {
        if let Some(chain_lock) = &self.metadata.last_applied_chain_lock {
            if height < chain_lock.block_height {
                return Err(chain_lock.block_height);
            }
        }

        let dropped_spends = observed_above(&self.observed_spent_outpoints, height);
        for outpoint in &dropped_spends {
            self.observed_spent_outpoints.remove(outpoint);
        }
        let Truncate {
            txids,
            unconfirmed_txids,
            mut restored_outpoints,
            ..
        } = self.accounts.step_all(Truncate {
            height,
            dropped_spends: &dropped_spends,
            instant_send_locks: &self.instant_send_locks,
            spent_claims: &self.spent_claims,
            txids: BTreeSet::new(),
            unconfirmed_txids: BTreeSet::new(),
            restored_outpoints: Vec::new(),
        });

        if height < self.metadata.synced_height {
            self.account_generation += 1;
            self.metadata.synced_height = height;
        }
        if height < self.metadata.last_processed_height {
            self.metadata.last_processed_height = height;
        }
        self.recompute_balance();

        restored_outpoints.sort_unstable();
        Ok(Truncation {
            txids: listed(&txids),
            unconfirmed_txids: listed(&unconfirmed_txids),
            restored_outpoints,
        })
    }

    /// Notes an InstantSend lock on `txid` and removes what it beat. Returns whether that
    /// changed anything.
    pub(super) fn lock_transaction(&mut self, txid: &Txid, lock: &InstantLock) -> bool {
        if !self.instant_send_locks.insert(*txid) {
            return false;
        }
        let locked = self.accounts.step_all(LockTransaction {
            txid,
            lock,
            any_changed: false,
            transaction: None,
        });
        // Lock-only callers still settle conflicts when full transaction checking
        // cannot attribute the transaction, including spends with no owned outputs.
        let swept = match &locked.transaction {
            Some(transaction) => {
                let context = TransactionContext::InstantSend(lock.clone());
                !self.sweep_conflicts(transaction, &context).is_empty()
            }
            None => false,
        };
        if locked.any_changed && !swept {
            // `sweep_conflicts` recomputes on its own when it removes
            // something, so this only covers the marking-only case.
            self.recompute_balance();
        }
        locked.any_changed || swept
    }

    pub(super) fn set_last_processed_height(&mut self, height: CoreBlockHeight) {
        self.metadata.last_processed_height = height;
        self.recompute_balance();
    }

    pub(super) fn set_synced_height(&mut self, height: CoreBlockHeight) {
        if height < self.metadata.synced_height {
            self.account_generation += 1;
        }
        self.metadata.synced_height = height;
        // A newly committed checkpoint can lift the finality boundary when the
        // chainlock was already ahead of the old synced_height.
        self.prune_finalized_observed_spends();
    }

    /// Up to where nothing the wallet saw can change any more: `synced_height`, capped by the
    /// highest ChainLock applied or noted. `None` before the first ChainLock.
    fn finality_boundary(&self) -> Option<CoreBlockHeight> {
        let applied = self.metadata.last_applied_chain_lock.as_ref().map(|lock| lock.block_height);
        let final_height = higher(applied, self.noted_chain_lock_height)?;
        if final_height < self.metadata.synced_height {
            Some(final_height)
        } else {
            Some(self.metadata.synced_height)
        }
    }

    /// Record every outpoint `tx` spends into `Self::observed_spent_outpoints`
    /// at `height`. Insert-only bookkeeping — it never touches account UTXO sets,
    /// so it is safe to call before `record_transaction` builds a spend's
    /// `input_details` from the still-present funding UTXO.
    ///
    /// A coinbase spends nothing real (its single input is the null prevout), so
    /// it is skipped. Call this only for block-context transactions
    /// (`InBlock` / `InChainLockedBlock`); mempool spends must never be recorded
    /// (see the field doc — an unconfirmed spend may never be mined).
    pub(crate) fn record_observed_spends(&mut self, tx: &Transaction, height: CoreBlockHeight) {
        if tx.is_coin_base() {
            return;
        }
        for input in &tx.input {
            self.observed_spent_outpoints.insert(input.previous_output, height);
        }
    }

    /// Evict `Self::observed_spent_outpoints` entries at or below the finality
    /// boundary: `synced_height`, capped by the highest chainlock applied or noted.
    ///
    /// An entry `(outpoint, height)` with `height <= boundary` is safe to
    /// forget: the spend at that height is chain-locked (never reorged out) and
    /// any funding transaction for the outpoint has been delivered, so no
    /// redelivery path can re-insert the coin for good
    /// (dashpay/rust-dashcore#649). A finalized funding transaction can still
    /// be credited with an output paying an address derived since; the
    /// re-delivery of its finalized spender marks it spent again.
    /// No-op until a chainlock has been applied or noted — without a finality
    /// boundary nothing can be proven final.
    ///
    /// Called on chainlock application or noting and on sync-checkpoint commit;
    /// not age- or recency-based.
    pub(crate) fn prune_finalized_observed_spends(&mut self) {
        if let Some(boundary) = self.finality_boundary() {
            for outpoint in &observed_up_to(&self.observed_spent_outpoints, boundary) {
                self.observed_spent_outpoints.remove(outpoint);
            }
        }
    }
}

fn higher(a: Option<CoreBlockHeight>, b: Option<CoreBlockHeight>) -> Option<CoreBlockHeight> {
    match (a, b) {
        (Some(a), Some(b)) => {
            if a < b {
                Some(b)
            } else {
                Some(a)
            }
        }
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// The outpoints observed spent above `height`.
fn observed_above(
    observed: &BTreeMap<OutPoint, CoreBlockHeight>,
    height: CoreBlockHeight,
) -> BTreeSet<OutPoint> {
    let mut above = BTreeSet::new();
    for (outpoint, spent_at) in observed {
        if *spent_at > height {
            above.insert(*outpoint);
        }
    }
    above
}

/// The outpoints observed spent at or below `height`.
fn observed_up_to(
    observed: &BTreeMap<OutPoint, CoreBlockHeight>,
    height: CoreBlockHeight,
) -> Vec<OutPoint> {
    let mut up_to = Vec::new();
    for (outpoint, spent_at) in observed {
        if *spent_at <= height {
            up_to.push(*outpoint);
        }
    }
    up_to
}

pub(super) fn listed(txids: &BTreeSet<Txid>) -> Vec<Txid> {
    let mut list = Vec::new();
    for txid in txids {
        list.push(*txid);
    }
    list
}
