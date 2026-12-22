//! The network a dashd suite's clients run on, which each test target names.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use key_wallet_manager::WalletInterface;
use tokio::sync::RwLock;

use crate::client::{ClientConfig, DashSpvClient, EventHandler};
use crate::error::Result;
use crate::network::{NetworkManager, PeerNetworkManager};

/// A network a dashd suite builds its clients on.
pub trait SuiteNetwork: NetworkManager + Sized {
    /// `true` for the router.
    const ROUTER: bool;

    /// A client on this network.
    fn client<W: WalletInterface>(
        config: ClientConfig,
        wallet: Arc<RwLock<W>>,
        handlers: Vec<Arc<dyn EventHandler>>,
    ) -> impl Future<Output = Result<DashSpvClient<W, Self>>>;
}

impl SuiteNetwork for PeerNetworkManager {
    const ROUTER: bool = false;

    async fn client<W: WalletInterface>(
        config: ClientConfig,
        wallet: Arc<RwLock<W>>,
        handlers: Vec<Arc<dyn EventHandler>>,
    ) -> Result<DashSpvClient<W, Self>> {
        let network = PeerNetworkManager::new(&config).await;
        DashSpvClient::new(config, network, wallet, handlers).await
    }
}

#[cfg(feature = "__router")]
impl SuiteNetwork for crate::network::SpvRouter {
    const ROUTER: bool = true;

    async fn client<W: WalletInterface>(
        config: ClientConfig,
        wallet: Arc<RwLock<W>>,
        handlers: Vec<Arc<dyn EventHandler>>,
    ) -> Result<DashSpvClient<W, Self>> {
        let deps = crate::network::RouterDeps::new();
        DashSpvClient::with_router(config, deps, wallet, handlers).await
    }
}

/// Asserts the `run.log` in `log_dir` shows no dial of the other network: through legacy's
/// connect if `router`, else through the router's `NetCore::open`. A test on a multi-thread
/// runtime logs neither, as the log is the test thread's. Skipped while the test panics.
pub fn assert_no_dial_of_the_other_network(router: bool, log_dir: &Path) {
    if std::thread::panicking() {
        return;
    }
    let log = std::fs::read_to_string(log_dir.join("run.log")).expect("the test's run.log");
    let count = |marker| log.lines().filter(|l| l.contains(marker)).count();
    let dials = (count(" net: trying v"), count(" dash_spv::network: peer connected: "));
    let other = if router {
        dials.1
    } else {
        dials.0
    };
    assert_eq!(other, 0, "router: {router}, dialled (router, legacy): {dials:?}");
}
