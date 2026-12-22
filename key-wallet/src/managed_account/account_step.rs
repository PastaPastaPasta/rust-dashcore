//! One operation applied to the accounts of a collection, one after the other.

use crate::account::account_collection::DashpayAccountKey;
use crate::managed_account::address_pool::AddressInfo;
use crate::managed_account::managed_account_collection::ManagedAccountCollection;
use crate::managed_account::{ManagedCoreFundsAccount, ManagedCoreKeysAccount};
use crate::transaction_checking::account_checker::CoreAccountTypeMatch;
use crate::ChildIndex;
use dashcore::OutPoint;
use std::collections::BTreeMap;

/// What to do with each account. The step is passed on from one account to the next, and
/// carries what it needs and what it gathers.
pub(crate) trait AccountStep: Sized {
    fn on_funds(self, account: &mut ManagedCoreFundsAccount) -> Self;

    /// Keys-only accounts hold records but no coins.
    fn on_keys(self, _account: &mut ManagedCoreKeysAccount) -> Self {
        self
    }
}

impl ManagedAccountCollection {
    /// Applies `step` to every account, in the order of [`Self::all_accounts`].
    pub(crate) fn step_all<S: AccountStep>(&mut self, step: S) -> S {
        let step = step_funds(&mut self.standard_bip44_accounts, step);
        let step = step_funds(&mut self.standard_bip32_accounts, step);
        let step = step_funds(&mut self.coinjoin_accounts, step);
        let step = step_key_account(&mut self.identity_registration, step);
        let step = step_keys(&mut self.identity_topup, step);
        let step = step_key_account(&mut self.identity_topup_not_bound, step);
        let step = step_key_account(&mut self.identity_invitation, step);
        let step = step_key_account(&mut self.asset_lock_address_topup, step);
        let step = step_key_account(&mut self.asset_lock_shielded_address_topup, step);
        let step = step_key_account(&mut self.provider_voting_keys, step);
        let step = step_key_account(&mut self.provider_owner_keys, step);
        let step = step_key_account(&mut self.provider_operator_keys, step);
        let step = step_key_account(&mut self.provider_platform_keys, step);
        let step = step_funds(&mut self.dashpay_receival_accounts, step);
        step_funds(&mut self.dashpay_external_accounts, step)
    }

    /// Applies `step` to the account `account_match` names, if the collection has it.
    pub(crate) fn step_match<S: AccountStep>(
        &mut self,
        account_match: &CoreAccountTypeMatch,
        step: S,
    ) -> S {
        match account_match {
            CoreAccountTypeMatch::StandardBIP44 {
                account_index,
                ..
            } => step_funds_at(&mut self.standard_bip44_accounts, account_index, step),
            CoreAccountTypeMatch::StandardBIP32 {
                account_index,
                ..
            } => step_funds_at(&mut self.standard_bip32_accounts, account_index, step),
            CoreAccountTypeMatch::CoinJoin {
                account_index,
                ..
            } => step_funds_at(&mut self.coinjoin_accounts, account_index, step),
            CoreAccountTypeMatch::IdentityRegistration {
                ..
            } => step_key_account(&mut self.identity_registration, step),
            CoreAccountTypeMatch::IdentityTopUp {
                account_index,
                ..
            } => step_keys_at(&mut self.identity_topup, account_index, step),
            CoreAccountTypeMatch::IdentityTopUpNotBound {
                ..
            } => step_key_account(&mut self.identity_topup_not_bound, step),
            CoreAccountTypeMatch::IdentityInvitation {
                ..
            } => step_key_account(&mut self.identity_invitation, step),
            CoreAccountTypeMatch::AssetLockAddressTopUp {
                ..
            } => step_key_account(&mut self.asset_lock_address_topup, step),
            CoreAccountTypeMatch::AssetLockShieldedAddressTopUp {
                ..
            } => step_key_account(&mut self.asset_lock_shielded_address_topup, step),
            CoreAccountTypeMatch::ProviderVotingKeys {
                ..
            } => step_key_account(&mut self.provider_voting_keys, step),
            CoreAccountTypeMatch::ProviderOwnerKeys {
                ..
            } => step_key_account(&mut self.provider_owner_keys, step),
            CoreAccountTypeMatch::ProviderOperatorKeys {
                ..
            } => step_key_account(&mut self.provider_operator_keys, step),
            CoreAccountTypeMatch::ProviderPlatformKeys {
                ..
            } => step_key_account(&mut self.provider_platform_keys, step),
            CoreAccountTypeMatch::DashpayReceivingFunds {
                account_index,
                involved_addresses,
            } => step_receiving(
                &mut self.dashpay_receival_accounts,
                account_index,
                involved_addresses,
                step,
            ),
            CoreAccountTypeMatch::DashpayExternalAccount {
                account_index,
                involved_addresses,
            } => step_external(
                &mut self.dashpay_external_accounts,
                account_index,
                involved_addresses,
                step,
            ),
        }
    }

    /// Applies `step` to the accounts of [`Self::all_funding_accounts`], in that order.
    pub(crate) fn step_funding<S: AccountStep>(&mut self, step: S) -> S {
        let step = step_funds(&mut self.standard_bip44_accounts, step);
        let step = step_funds(&mut self.standard_bip32_accounts, step);
        let step = step_funds(&mut self.coinjoin_accounts, step);
        step_funds(&mut self.dashpay_receival_accounts, step)
    }

    /// Whether an account marks `outpoint` spent.
    pub(crate) fn marks_spent(&self, outpoint: &OutPoint) -> bool {
        any_marks_spent(&self.standard_bip44_accounts, outpoint)
            || any_marks_spent(&self.standard_bip32_accounts, outpoint)
            || any_marks_spent(&self.coinjoin_accounts, outpoint)
            || any_marks_spent(&self.dashpay_receival_accounts, outpoint)
            || any_marks_spent(&self.dashpay_external_accounts, outpoint)
    }
}

fn any_marks_spent<K: Ord>(
    accounts: &BTreeMap<K, ManagedCoreFundsAccount>,
    outpoint: &OutPoint,
) -> bool {
    for account in accounts.values() {
        if account.is_outpoint_spent(outpoint) {
            return true;
        }
    }
    false
}

pub(crate) fn keys_of<K: Copy, V>(map: &BTreeMap<K, V>) -> Vec<K> {
    let mut keys = Vec::new();
    for key in map.keys() {
        keys.push(*key);
    }
    keys
}

fn step_funds<K: Ord + Copy, S: AccountStep>(
    accounts: &mut BTreeMap<K, ManagedCoreFundsAccount>,
    mut step: S,
) -> S {
    for key in keys_of(accounts) {
        step = step_funds_at(accounts, &key, step);
    }
    step
}

fn step_funds_at<K: Ord + Copy, S: AccountStep>(
    accounts: &mut BTreeMap<K, ManagedCoreFundsAccount>,
    key: &K,
    step: S,
) -> S {
    match accounts.get_mut(key) {
        Some(account) => step.on_funds(account),
        None => step,
    }
}

fn step_receiving<S: AccountStep>(
    accounts: &mut BTreeMap<DashpayAccountKey, ManagedCoreFundsAccount>,
    index: &ChildIndex,
    involved: &[AddressInfo],
    step: S,
) -> S {
    match receiving_contact(accounts, index, involved) {
        Some(key) => step_funds_at(accounts, &key, step),
        None => step,
    }
}

fn step_external<S: AccountStep>(
    accounts: &mut BTreeMap<DashpayAccountKey, ManagedCoreFundsAccount>,
    index: &ChildIndex,
    involved: &[AddressInfo],
    step: S,
) -> S {
    match external_contact(accounts, index, involved) {
        Some(key) => step_funds_at(accounts, &key, step),
        None => step,
    }
}

/// The key of the first receiving account with `index` that has one of `involved`.
pub(super) fn receiving_contact(
    accounts: &BTreeMap<DashpayAccountKey, ManagedCoreFundsAccount>,
    index: &ChildIndex,
    involved: &[AddressInfo],
) -> Option<DashpayAccountKey> {
    for (key, account) in accounts {
        let account_type = &account.keys().managed_account_type;
        if account_type.is_receiving_contact(index) && account_type.contains_any(involved) {
            return Some(*key);
        }
    }
    None
}

/// The key of the first watch-only contact account with `index` that has one of `involved`.
pub(super) fn external_contact(
    accounts: &BTreeMap<DashpayAccountKey, ManagedCoreFundsAccount>,
    index: &ChildIndex,
    involved: &[AddressInfo],
) -> Option<DashpayAccountKey> {
    for (key, account) in accounts {
        let account_type = &account.keys().managed_account_type;
        if account_type.is_external_contact(index) && account_type.contains_any(involved) {
            return Some(*key);
        }
    }
    None
}

fn step_keys<K: Ord + Copy, S: AccountStep>(
    accounts: &mut BTreeMap<K, ManagedCoreKeysAccount>,
    mut step: S,
) -> S {
    for key in keys_of(accounts) {
        step = step_keys_at(accounts, &key, step);
    }
    step
}

fn step_keys_at<K: Ord + Copy, S: AccountStep>(
    accounts: &mut BTreeMap<K, ManagedCoreKeysAccount>,
    key: &K,
    step: S,
) -> S {
    match accounts.get_mut(key) {
        Some(account) => step.on_keys(account),
        None => step,
    }
}

fn step_key_account<S: AccountStep>(account: &mut Option<ManagedCoreKeysAccount>, step: S) -> S {
    match account {
        Some(account) => step.on_keys(account),
        None => step,
    }
}
