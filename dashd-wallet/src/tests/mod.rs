mod crash;
mod files;
mod recording;
mod wallet;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use dash_params::{ChainParamsBuilder, ChainSetup, Network, Release};
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{CreateOptions, ExtTable, Wallet, WalletError, WalletLoader as _, with_ops};
use tempfile::TempDir;

use crate::{ServiceConfig, WalletService};

fn params() -> Arc<ChainSetup> {
    let builder = ChainParamsBuilder::new(Network::Regtest, Release::V24_0);
    Arc::new(builder.build().expect("regtest"))
}

fn config(wallet_dir: &Path) -> ServiceConfig {
    ServiceConfig {
        params: params(),
        datadir: wallet_dir.to_owned(),
        wallet_dir: Some(wallet_dir.to_owned()),
        wallet_arg_set: true,
        unsafe_sync: false,
    }
}

/// A new wallet directory with mode 0700, and a service over it.
fn service() -> (TempDir, Arc<WalletService>) {
    let dir = tempfile::tempdir().expect("a directory under TMPDIR");
    let service = service_at(dir.path());
    (dir, service)
}

fn service_at(dir: &Path) -> Arc<WalletService> {
    WalletService::new(config(dir), FakeChain::new())
}

fn blank() -> CreateOptions {
    CreateOptions {
        blank: true,
        ..CreateOptions::default()
    }
}

fn create(service: &WalletService, name: &str) -> Arc<dyn Wallet> {
    service.create(name, blank()).expect("creates").wallet
}

fn load(service: &WalletService, name: &str) -> Arc<dyn Wallet> {
    service.load(name, None).expect("loads").wallet
}

fn code_and_text(error: WalletError) -> (i32, String) {
    (error.code(), error.to_string())
}

/// Not UTF-8.
const REQUEST: &[u8] = b"\0\xff\xfe";

const SALT: ExtTable = ExtTable("cj_salt");

fn set_label(wallet: &dyn Wallet, script: &[u8], label: &str) -> Result<(), WalletError> {
    with_ops(wallet, |ops| ops.set_address_book(script, label, None))
}

fn label(wallet: &dyn Wallet, script: &[u8]) -> Option<String> {
    with_ops(wallet, |ops| Ok(ops.address_book_entry(script).and_then(|entry| entry.label)))
        .expect("reads")
}

/// What a wallet has, as its handle tells it.
type State = BTreeMap<String, String>;

fn state(wallet: &dyn Wallet) -> State {
    with_ops(wallet, |ops| {
        let mut state = State::from([
            ("flags".to_owned(), ops.flags().to_string()),
            ("version".to_owned(), ops.version().to_string()),
            ("locator".to_owned(), format!("{:?}", ops.best_block_locator())),
            ("last block".to_owned(), format!("{:?}", ops.last_block())),
        ]);
        ops.address_book(&mut |entry| {
            state.insert(format!("address {:?}", entry.script), format!("{entry:?}"));
            if let Some(value) = ops.dest_data(&entry.script, "rr0") {
                state.insert(format!("rr0 {:?}", entry.script), format!("{value:?}"));
            }
        });
        for table in ExtTable::KNOWN {
            ops.ext_scan(ExtTable(table), &[], &mut |key, value| {
                state.insert(format!("{table} {key:?}"), format!("{value:?}"));
                true
            })?;
        }
        Ok(state)
    })
    .expect("reads")
}
