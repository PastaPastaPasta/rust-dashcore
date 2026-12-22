//! What restoring coins and spent outpoints the host stored does to the wallet.

use super::ManagedWalletInfo;
use crate::error::{Error, Result};
use crate::managed_account::account_step::AccountStep;
use crate::managed_account::ManagedCoreFundsAccount;
use crate::{Utxo, Wallet};
use dashcore::prelude::CoreBlockHeight;
use dashcore::{Address, Network, OutPoint, Txid};
use std::collections::{BTreeMap, BTreeSet};

/// Notes which of `claims` name a coin an account still holds, and has each account keep the
/// outputs it recorded for the others.
struct KeepForClaims<'a> {
    claims: &'a [(OutPoint, Option<Txid>)],
    still_held: BTreeSet<OutPoint>,
}

impl AccountStep for KeepForClaims<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        for (outpoint, _) in self.claims {
            if account.utxos.contains_key(outpoint) {
                self.still_held.insert(*outpoint);
            }
            account.keep_recorded_output_for_claim(outpoint);
        }
        self
    }
}

/// Marks the addresses of `coins` used wherever an account watches them, and notes for each coin
/// the first funds account that does, by its position among them.
struct FindOwners<'a> {
    coins: &'a [Utxo],
    network: Network,
    position: usize,
    owners: Vec<Option<usize>>,
}

impl AccountStep for FindOwners<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        let mut index = 0;
        while index < self.coins.len() {
            if mark_paid(account, &self.coins[index], self.network) && self.owners[index].is_none()
            {
                self.owners[index] = Some(self.position);
            }
            index += 1;
        }
        self.position += 1;
        self
    }
}

/// Extends every pool of the funds accounts to its gap limit, up to the first failure.
struct ExtendPools<'a> {
    identity: &'a Wallet,
    grew: bool,
    failure: Option<Error>,
}

impl AccountStep for ExtendPools<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        if self.failure.is_some() {
            return self;
        }
        let account_type = &mut account.keys_mut().managed_account_type;
        let key_source = self.identity.key_source_for_account(account_type.to_account_type());
        if !key_source.can_derive() {
            return self;
        }
        match account_type.extend_pools(&key_source) {
            Ok(grew) => self.grew = self.grew || grew,
            Err(error) => self.failure = Some(error),
        }
        self
    }
}

/// Takes the copies of `outpoint` out of every funds account but the one at `owner`.
struct TakeCopies<'a> {
    outpoint: &'a OutPoint,
    owner: usize,
    position: usize,
    copies: Vec<Utxo>,
}

impl AccountStep for TakeCopies<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        if self.position != self.owner {
            if let Some(copy) = account.utxos.remove(self.outpoint) {
                self.copies.push(copy);
            }
        }
        self.position += 1;
        self
    }
}

/// Gives `coin` to the funds account at `owner`.
struct GiveCoin<'a> {
    coin: &'a Utxo,
    copies: &'a [Utxo],
    owner: usize,
    position: usize,
    observed_spent: &'a BTreeMap<OutPoint, CoreBlockHeight>,
}

impl AccountStep for GiveCoin<'_> {
    fn on_funds(mut self, account: &mut ManagedCoreFundsAccount) -> Self {
        if self.position == self.owner {
            account.take_in_output(
                self.coin.clone(),
                self.copies.to_vec(),
                self.observed_spent,
                None,
                None,
            );
        }
        self.position += 1;
        self
    }
}

impl ManagedWalletInfo {
    /// Adds `claims` to the spent-output claims. Returns the claimed outpoints an account still
    /// holds as coins, sorted.
    pub(super) fn restore_claims(&mut self, claims: &[(OutPoint, Option<Txid>)]) -> Vec<OutPoint> {
        for (outpoint, claimant) in claims {
            let claim = merged_claim(self.spent_claims.get(outpoint), claimant);
            self.spent_claims.insert(*outpoint, claim);
        }
        let kept = self.accounts.step_all(KeepForClaims {
            claims,
            still_held: BTreeSet::new(),
        });
        let mut still_held = Vec::new();
        for outpoint in &kept.still_held {
            still_held.push(*outpoint);
        }
        still_held
    }

    /// Gives each of `coins` to the first funds account whose pools reach its script. Returns the
    /// others.
    pub(super) fn restore_coins(&mut self, identity: &Wallet, coins: &[Utxo]) -> Result<Vec<Utxo>> {
        // Every pass matches all coins again after the pools grew, so an account tried earlier
        // claims a coin once its pool reaches it.
        let mut owners = self.find_owners(coins);
        while self.extend_pools(identity)? {
            owners = self.find_owners(coins);
        }
        let mut unmatched = Vec::new();
        let mut matched = Vec::new();
        let mut index = 0;
        while index < coins.len() {
            let coin = &coins[index];
            match owners[index] {
                Some(owner) => {
                    matched.push(coin.outpoint);
                    self.give_coin(coin, owner);
                }
                None => unmatched.push(coin.clone()),
            }
            index += 1;
        }
        self.refresh_lock_flags(&matched);
        Ok(unmatched)
    }

    fn find_owners(&mut self, coins: &[Utxo]) -> Vec<Option<usize>> {
        let found = self.accounts.step_all(FindOwners {
            coins,
            network: self.network,
            position: 0,
            owners: no_owners(coins.len()),
        });
        found.owners
    }

    /// Whether extending the pools of the funds accounts to their gap limits derived anything.
    fn extend_pools(&mut self, identity: &Wallet) -> Result<bool> {
        let extended = self.accounts.step_all(ExtendPools {
            identity,
            grew: false,
            failure: None,
        });
        match extended.failure {
            Some(error) => Err(error),
            None => Ok(extended.grew),
        }
    }

    fn give_coin(&mut self, coin: &Utxo, owner: usize) {
        let taken = self.accounts.step_all(TakeCopies {
            outpoint: &coin.outpoint,
            owner,
            position: 0,
            copies: Vec::new(),
        });
        self.accounts.step_all(GiveCoin {
            coin,
            copies: &taken.copies,
            owner,
            position: 0,
            observed_spent: &self.observed_spent_outpoints,
        });
    }
}

/// The claim on an outpoint `held` so far when `claimant` claims it too: `None`, which nothing
/// releases, if they name different transactions.
fn merged_claim(held: Option<&Option<Txid>>, claimant: &Option<Txid>) -> Option<Txid> {
    match held {
        Some(held) if held != claimant => None,
        _ => *claimant,
    }
}

fn no_owners(count: usize) -> Vec<Option<usize>> {
    vec![None; count]
}

/// Marks the address `coin` pays used if `account` watches its script. Returns whether it does.
fn mark_paid(account: &mut ManagedCoreFundsAccount, coin: &Utxo, network: Network) -> bool {
    let account_type = &mut account.keys_mut().managed_account_type;
    let script = &coin.txout.script_pubkey;
    if !account_type.contains_script_pub_key(script) {
        return false;
    }
    if let Ok(address) = Address::from_script(script, network) {
        account_type.mark_address_used(&address);
    }
    true
}
