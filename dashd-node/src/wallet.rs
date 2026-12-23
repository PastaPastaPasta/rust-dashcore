//! The node's wallets: made with the node, or not with the wallet disabled; their commands, their
//! load at start and their end.

use std::path::Path;
use std::sync::{Arc, Weak};

use dash_args::{ArgsManager, RuntimeError};
use dash_consensus::BlsCtx;
use dash_params::ChainSetup;
use dashd_rpc::server::{RpcServer, is_deprecated_rpc_enabled};
use dashd_rpc::wallet::{WalletRpc, register_wallet_commands};
use dashd_wallet::{HdDefaults, ServiceConfig, WalletService};
use dashd_wallet_api::{SecretBytes, Subscription};

use crate::error::InitFailure;
use crate::init::wallet::{DEFAULT_MNEMONIC_BITS, enabled, options};
use crate::rpc::wallet::{Backlog, NodeWalletChain};
use crate::rpc::{ChainSlot, key_io_params};
use crate::ui::Ui;

mod notify;

// Core: wallet/scriptpubkeyman.h:35
const DEFAULT_KEYPOOL_SIZE: i64 = 1000;

/// Core's wallet loader among the node's chain clients. Without a loaded wallet it costs the node
/// nothing but its commands: no thread, no listener on V's signals, no open file.
pub struct NodeWallets {
    service: Arc<WalletService>,
    chain: Arc<NodeWalletChain>,
    /// `-walletnotify` and `-instantsendnotify`.
    _commands: Option<Subscription>,
}

impl Backlog for WalletService {
    fn backlog(&self) -> usize {
        WalletService::backlog(self)
    }

    fn on_backlog_below(&self, n: usize, f: Box<dyn FnOnce() + Send>) {
        WalletService::on_backlog_below(self, n, f);
    }
}

fn keypool(args: &ArgsManager) -> Result<i64, RuntimeError> {
    args.get_int_arg("-keypool", DEFAULT_KEYPOOL_SIZE)
}

fn hd_defaults(args: &ArgsManager) -> Result<HdDefaults, RuntimeError> {
    let secret = |name| Ok(SecretBytes::new(args.get_arg(name, "")?.into_bytes()));
    let use_hd = args.is_arg_set("-usehd").then(|| args.get_bool_arg("-usehd", true));
    Ok(HdDefaults {
        use_hd: use_hd.transpose()?,
        seed: args.is_arg_set("-hdseed").then(|| secret("-hdseed")).transpose()?,
        mnemonic: secret("-mnemonic")?,
        passphrase: secret("-mnemonicpassphrase")?,
        // `parameter_interaction` has checked it.
        mnemonic_bits: args.get_int_arg("-mnemonicbits", DEFAULT_MNEMONIC_BITS)? as u32,
        allow_long_passphrase: args.get_bool_arg("-allow-deprecated-long-mnemonics", false)?,
    })
}

// Core: coinjoin/options.cpp:70
fn coinjoin_rounds(args: &ArgsManager) -> Result<i32, RuntimeError> {
    Ok((args.get_int_arg("-coinjoinrounds", 4)? as i32).clamp(2, 16))
}

impl NodeWallets {
    /// `WalletInit::Construct`: none with the wallet disabled.
    // Core: wallet/init.cpp:195-206
    pub fn construct(
        args: &Arc<ArgsManager>,
        params: &ChainSetup,
        ui: &Ui,
        chain: NodeWalletChain,
    ) -> Result<Option<NodeWallets>, InitFailure> {
        if !enabled(args, params.network)? {
            ui.logger().log_printf("Wallet disabled!\n");
            return Ok(None);
        }
        let wallet_dir = match args.is_arg_set("-walletdir") {
            true => Some(args.get_path_arg("-walletdir", Path::new(""))?),
            false => None,
        };
        let config = ServiceConfig {
            params: Arc::new(params.clone()),
            datadir: args.get_data_dir_net()?,
            wallet_dir,
            wallet_arg_set: args.is_arg_set("-wallet"),
            cross_chain: args.get_bool_arg("-walletcrosschain", false)?,
            unsafe_sync: args.get_bool_arg("-unsafesqlitesync", false)?,
            options: {
                let args = Arc::clone(args);
                Arc::new(move |chain| options(&args, chain.relay_min_fee()))
            },
            // Core: wallet/scriptpubkeyman.cpp:2375
            keypool: keypool(args)?.clamp(1, u32::MAX.into()) as u32,
            hd: hd_defaults(args)?,
            coinjoin_enabled: args.get_bool_arg("-enablecoinjoin", true)?,
            coinjoin_rounds: Arc::new(coinjoin_rounds(args)?.into()),
        };
        let chain = Arc::new(chain);
        let service = WalletService::new(config, Arc::clone(&chain) as _);
        let backlog: Weak<WalletService> = Arc::downgrade(&service);
        chain.wait_for(backlog);
        Ok(Some(NodeWallets {
            _commands: notify::connect(args, ui.logger(), &*service)?,
            service,
            chain,
        }))
    }

    /// `registerRpcs`: from here `help` lists the wallet's commands and `slot`'s node waits for
    /// the wallets where Core waits for its validation queue.
    // Core: wallet/interfaces.cpp WalletLoaderImpl::registerRpcs
    pub fn register(
        &self,
        table: &RpcServer,
        args: &ArgsManager,
        params: &ChainSetup,
        slot: &Arc<ChainSlot>,
    ) -> Result<(), InitFailure> {
        let bls_slot = Arc::clone(slot);
        let context = WalletRpc {
            control: Arc::clone(table.control()),
            loader: Arc::clone(&self.service) as _,
            chain: Arc::clone(&self.chain) as _,
            key_io: key_io_params(params),
            warning_field: is_deprecated_rpc_enabled(args, "walletwarningfield"),
            keypool: keypool(args)?,
            service: is_deprecated_rpc_enabled(args, "service"),
            long_mnemonics: args.get_bool_arg("-allow-deprecated-long-mnemonics", false)?,
            avoid_partial_spends: args.get_bool_arg("-avoidpartialspends", false)?,
            // Core's flag starts legacy.
            bls: Box::new(move || bls_slot.bls().unwrap_or(BlsCtx::LEGACY)),
        };
        register_wallet_commands(table, Arc::new(context));
        slot.attach_wallets(Arc::clone(&self.service) as _);
        Ok(())
    }

    /// Tells whether anything still owns the wallets' chain, as each wallet command does.
    #[cfg(test)]
    pub(crate) fn chain_owners(&self) -> std::sync::Weak<NodeWalletChain> {
        Arc::downgrade(&self.chain)
    }

    /// `VerifyWallets`. The user has been told why when it fails.
    // Core: init.cpp:1635-1640
    pub fn verify(&self, args: &ArgsManager) -> Result<(), InitFailure> {
        for name in args.get_settings_list("-wallet") {
            name.get_str()?;
        }
        self.service.verify_startup_wallets().map_err(|_| InitFailure::Reported)
    }

    /// `LoadWallets`, once [`verify`](Self::verify) has passed. The user has been told why when it
    /// fails.
    // Core: init.cpp:2324-2328
    pub fn load(&self) -> Result<(), InitFailure> {
        self.service.load_startup_wallets().map(drop).map_err(|_| InitFailure::Reported)
    }

    /// `StartWallets`, once the node is ready.
    // Core: init.cpp:2805-2807
    pub fn start(&self) {
        self.chain.started();
        self.service.start_wallets();
    }

    /// `FlushWallets` and `UnloadWallets` in one: each wallet's file ends at the last block that
    /// wallet has seen, and its next load goes on from there. Call it with no command running.
    // Core: init.cpp:339-341, :466-468
    pub fn shutdown(&self) {
        if let Err(e) = self.service.shutdown() {
            tracing::error!("the wallets did not close: {e}");
        }
        self.chain.stop();
    }
}
