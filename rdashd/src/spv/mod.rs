//! `-spv`: the dash-spv client as dashd-node's [`SpvHost`]. The client and its tasks run on their
//! own small runtime; init, shutdown and the liveness job run on the node's threads.

mod config;
mod events;
mod liveness;
pub mod panic;
mod wallet;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use dash_spv::network::{RouterDeps, SpvRouter};
use dash_spv::{ClientConfig, DashSpvClient, EventHandler};
use dashcore::network::constants::NetworkExt as _;
use dashd_node::InitFailure;
use dashd_node::logging::Logger;
use dashd_node::spv_mode::{SpvHost, SpvStart};
use dashd_rpc::server::RpcServer;
use key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
use key_wallet_manager::WalletManager;
use tokio::runtime::Runtime;
use tokio::sync::RwLock;

use events::RdashdEvents;
use liveness::{Liveness, Ticks};
use wallet::SpvWallet;

type Wallets = WalletManager<ManagedWalletInfo>;
type SpvClient = DashSpvClient<Wallets, SpvRouter>;

const SPV_WORKERS: usize = 2;
const SPV_BLOCKING: usize = 2;
/// How long shutdown waits before it asks whether the runtime still runs, and for the runtime.
const SHUTDOWN_STEP: Duration = Duration::from_secs(10);
/// The most shutdown waits for a client whose runtime still runs.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(120);
const STALLED: &str = "SPV runtime stalled; the store was not flushed";

/// What the liveness job, the heartbeat and shutdown share.
#[derive(Default)]
struct Shared {
    stopping: AtomicBool,
    /// Set before the abort when the runtime stalled: shutdown must not wait on its workers.
    runtime_stalled: AtomicBool,
    /// Counts up every second the runtime runs.
    beat: AtomicU64,
    /// Held for a whole liveness tick.
    ticks: Mutex<Ticks>,
}

impl Shared {
    /// Ends the liveness job: no tick holds the client when this returns.
    fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        drop(self.ticks.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// SPV mode's client. Shutdown takes each part before it stops it, so main's catch path can run
/// shutdown again after a panic in it.
#[derive(Default)]
pub struct SpvNode {
    rt: Option<Runtime>,
    /// The only `DashSpvClient`: never cloned, so shutdown can consume it.
    client: Option<Arc<SpvClient>>,
    /// The client for the RPC commands, from `start` until `drop_rpc`.
    rpc: Arc<Mutex<Option<Arc<SpvClient>>>>,
    shared: Arc<Shared>,
    /// The runtime stalled: the client was leaked and the runtime must not be waited for.
    leaked: bool,
    logger: Option<Arc<Logger>>,
}

impl SpvHost for SpvNode {
    fn start(&mut self, ctx: SpvStart<'_>) -> Result<(), InitFailure> {
        let logger = Arc::clone(ctx.ui.logger());
        self.logger = Some(Arc::clone(&logger));
        let (config, peers) = config::client_config(&ctx)?;
        let mut wallets = Wallets::new(config.network);
        let wallet = wallet::load(ctx.args, ctx.chain, &ctx.spv_dir, &mut wallets)?;
        let events = Arc::new(RdashdEvents::new(&ctx));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(SPV_WORKERS)
            .max_blocking_threads(SPV_BLOCKING)
            .thread_name("spv")
            .enable_all()
            .build()
            .map_err(|e| InitFailure::Error(format!("Cannot start the SPV runtime: {e}")))?;
        let rt = self.rt.insert(rt);
        // Shutdown reads it from here on: after a failed start too.
        rt.spawn(heartbeat(Arc::clone(&self.shared)));
        let client = rt.block_on(connect(config, wallets, Arc::clone(&events)))?;
        let client = self.client.insert(Arc::new(client));
        if let Some(wallet) = &wallet {
            rt.block_on(refuse_older_birth(client, wallet, &ctx.spv_dir))?;
        }
        let run = client.run();
        #[cfg(feature = "test-hooks")]
        let run = crate::test_hooks::spv_run(run);
        rt.block_on(run).map_err(|e| error(e.to_string()))?;
        events.started(client.fail_stop());

        *self.rpc.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(client));
        let liveness = Liveness::new(&ctx, client, events, Arc::clone(&self.shared));
        ctx.scheduler.schedule_every(move || liveness.tick(), liveness::TICK);
        let file = wallet.map_or_else(|| "none".to_owned(), |w| w.path.display().to_string());
        logger.log_printf(&format!(
            "SPV mode: store {}, wallet {file}, peers {peers}\n",
            ctx.spv_dir.display()
        ));
        #[cfg(feature = "test-hooks")]
        crate::test_hooks::after_spv_start(rt, client.fail_stop());
        Ok(())
    }

    /// The SPV commands come with SB18 S3; they will read [`rpc`](Self::rpc).
    fn register_rpc(&self, _: &Arc<RpcServer>) {}

    /// Nothing to interrupt: only [`shutdown`](Self::shutdown) stops the client's network.
    fn interrupt(&self) {}

    fn shutdown(&mut self) -> Result<(), String> {
        self.shared.stop();
        self.drop_rpc();
        let stopped = self.client.take().map_or(Ok(()), |client| self.stop_client(client));
        #[cfg(feature = "test-hooks")]
        crate::test_hooks::in_spv_shutdown();
        if let Some(rt) = self.rt.take() {
            if self.leaked {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(SHUTDOWN_STEP);
            }
        }
        stopped
    }
}

impl SpvNode {
    /// Takes the client from the RPC commands, which the stopped RPC server no longer runs.
    fn drop_rpc(&self) {
        self.rpc.lock().unwrap_or_else(PoisonError::into_inner).take();
    }

    /// Stops the client and closes its store. A stalled runtime, or a handle that outlived the
    /// RPC commands', leaks the client: the store stays unflushed, and its lock ends with the
    /// process.
    fn stop_client(&mut self, client: Arc<SpvClient>) -> Result<(), String> {
        let rt = self.rt.as_ref().expect("the client runs on it");
        if self.shared.runtime_stalled.load(Ordering::SeqCst) {
            self.leaked = true;
            std::mem::forget(client);
            return Err(STALLED.to_owned());
        }
        let client = Arc::try_unwrap(client).map_err(|client| {
            let handles = Arc::strong_count(&client);
            self.leaked = true;
            std::mem::forget(client);
            if let Some(logger) = &self.logger {
                logger.log_printf(&format!("SPV client still has {handles} handles at shutdown\n"));
            }
            "SPV client handles outlived shutdown; the store was not flushed".to_owned()
        })?;
        let (tx, rx) = mpsc::sync_channel(1);
        rt.spawn(async move {
            #[cfg(feature = "test-hooks")]
            crate::test_hooks::before_spv_stop().await;
            let _ = tx.send(client.shutdown().await.map_err(|e| e.to_string()));
        });
        let stopped = wait_for_stop(&rx, || self.shared.beat.load(Ordering::SeqCst), SHUTDOWN_STEP);
        stopped.unwrap_or_else(|| {
            self.leaked = true;
            Err(STALLED.to_owned())
        })
    }
}

/// The client's stop result; `None` once a whole `step` passed without a heartbeat, or at
/// [`SHUTDOWN_LIMIT`]. A tokio timeout is no bound when every worker is blocked.
fn wait_for_stop(
    rx: &mpsc::Receiver<Result<(), String>>,
    beat: impl Fn() -> u64,
    step: Duration,
) -> Option<Result<(), String>> {
    let limit = Instant::now() + SHUTDOWN_LIMIT;
    loop {
        let before = beat();
        match rx.recv_timeout(step) {
            Ok(stopped) => return Some(stopped),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Some(Err("the SPV client's stop panicked".to_owned()));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if beat() == before || Instant::now() >= limit {
                    return None;
                }
            }
        }
    }
}

async fn heartbeat(shared: Arc<Shared>) {
    let mut every = tokio::time::interval(Duration::from_secs(1));
    loop {
        every.tick().await;
        shared.beat.fetch_add(1, Ordering::SeqCst);
    }
}

fn error(text: impl Into<String>) -> InitFailure {
    InitFailure::Error(text.into())
}

/// The client on the router, over its opened store.
async fn connect(
    config: ClientConfig,
    wallets: Wallets,
    events: Arc<RdashdEvents>,
) -> Result<SpvClient, InitFailure> {
    let handlers: Vec<Arc<dyn EventHandler>> = vec![events];
    let wallets = Arc::new(RwLock::new(wallets));
    DashSpvClient::with_router(config, RouterDeps::new(), wallets, handlers)
        .await
        .map_err(|e| error(e.to_string()))
}

/// A wallet born below the store's first header would end the client's run to lower the store's
/// start. Height 0 stands for an unknown birth, which the client scans from the store's start.
async fn refuse_older_birth(
    client: &SpvClient,
    wallet: &SpvWallet,
    spv_dir: &Path,
) -> Result<(), InitFailure> {
    let Some(tip) = client.tip_header().await.map(|tip| tip.height()) else {
        return Ok(());
    };
    let birth = wallet.birth.max(client.network().await.hd_wallet_sync_floor());
    let stored = |height| async move {
        let header = client.header_at(height).await;
        header.map(|h| h.is_some()).map_err(|e| error(e.to_string()))
    };
    if wallet.birth == 0 || birth >= tip || stored(birth).await? {
        return Ok(());
    }
    // The stored heights are one range up to the tip.
    let (mut missing, mut start) = (birth, tip);
    while start - missing > 1 {
        let middle = missing + (start - missing) / 2;
        if stored(middle).await? {
            start = middle;
        } else {
            missing = middle;
        }
    }
    Err(error(format!(
        "-spvwallet {}'s birth height {} is below the SPV store's start {start}; delete {} to \
         resync",
        wallet.path.display(),
        wallet.birth,
        spv_dir.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stop that outlasts one step is waited for while the runtime runs, and given up on once
    /// it does not.
    #[test]
    fn a_slow_stop_is_waited_for_while_the_runtime_beats() {
        let step = Duration::from_millis(50);
        let beat = AtomicU64::new(0);
        let beats = || beat.fetch_add(1, Ordering::SeqCst);

        let (tx, rx) = mpsc::sync_channel(1);
        let slow = std::thread::spawn(move || {
            std::thread::sleep(step * 5);
            tx.send(Ok(())).unwrap();
        });
        assert_eq!(wait_for_stop(&rx, beats, step), Some(Ok(())));
        slow.join().unwrap();

        let (tx, rx) = mpsc::sync_channel(1);
        assert_eq!(wait_for_stop(&rx, || 7, step), None, "no beat in a step");
        drop(tx);
        let ended = wait_for_stop(&rx, || 7, step);
        assert_eq!(ended, Some(Err("the SPV client's stop panicked".to_owned())));
    }
}
