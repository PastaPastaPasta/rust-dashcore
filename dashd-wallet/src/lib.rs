//! The node wallet service (WL2 design): it keeps wallets in files and gives out handles to the
//! loaded ones. `dashd-wallet-api` has the interface.
//!
//! - [`WalletService`]: the loaded wallets, and loading, creating and unloading them.
//! - `wallet`: one loaded wallet, and the lock scope of `with`.
//! - `state`: what a wallet has in memory, changed together with its file or not at all.
//! - `keys`: the secret keys, and `spk`: the scripts they own.
//! - `ledger`: the wallet's transactions.
//! - `options`: what a wallet takes from the program's options.
//! - `ops`: what can be done under the lock.
//! - [`spend`]: coin selection, fees and signing.
//! - [`external_signer`], [`auto_backup`]: Core's files of those names.
//! - `inbox`: the node's events on their way to the wallets.
//! - `scan`: reading the chain's blocks, for a load and for the rescans.
//! - `db`: the file, its tables, and how a file is made and opened so that a crash at any point
//!   leaves the whole wallet or none.
//!
//! Core lines are at v24.0.7, under `src/`.

#![forbid(unsafe_code)]

pub mod auto_backup;
mod coins;
mod db;
mod encrypt;
pub mod external_signer;
mod inbox;
mod keys;
mod ledger;
mod notify;
mod ops;
mod options;
mod scan;
mod scripts;
mod service;
pub mod spend;
mod spk;
mod state;
mod stored;
#[cfg(all(test, unix))]
mod tests;
mod wallet;

use std::sync::{Mutex, MutexGuard, PoisonError};

use dashd_wallet_api::WalletError;

pub use keys::HdDefaults;
pub use options::{Options, ReadOptions};
pub use service::{ServiceConfig, WalletService};

type Result<T> = std::result::Result<T, WalletError>;

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The error of what a later slice of WL2a adds.
fn later<T>(what: &str, slice: &str) -> Result<T> {
    Err(WalletError::Misc(format!("The wallet does not have {what} yet (WL2a slice {slice}).")))
}
