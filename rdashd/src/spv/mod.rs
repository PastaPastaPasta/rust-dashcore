//! `-spv`: the dash-spv client as dashd-node's [`SpvHost`]. The client and its tasks run on their
//! own small runtime; init, shutdown and the liveness job run on the node's threads.

mod config;
mod events;
mod liveness;
pub mod panic;
mod rpc;
mod wallet;
mod wallet_rpc;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use dash_clock::Clock as _;
use dash_spv::network::RouterDeps;
use dash_spv::{ClientConfig, DashSpvClient, EventHandler, SpvFailStop};
use dashcore::network::constants::NetworkExt as _;
use dashd_node::InitFailure;
use dashd_node::logging::Logger;
use dashd_node::spv_mode::{SpvHost, SpvStart};
use dashd_rpc::core_write::TxJsonParams;
use dashd_rpc::server::RpcServer;
use dashd_rpc::warnings::RpcWarnings;
use key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
use key_wallet_manager::WalletManager;
use tokio::runtime::Runtime;
use tokio::sync::RwLock;

use events::{RdashdEvents, SpvCache};
use liveness::{Liveness, Ticks};
use panic::Fatal;
use rpc::{RpcSlot, SpvStaticInfo};

type Wallets = WalletManager<ManagedWalletInfo>;
pub type SpvClient = DashSpvClient<Wallets>;

const SPV_WORKERS: usize = 2;
const SPV_BLOCKING: usize = 2;
/// How long shutdown waits before it asks whether the runtime still runs, and for the runtime.
const SHUTDOWN_STEP: Duration = Duration::from_secs(10);
/// The most shutdown waits for a client whose runtime still runs.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(120);
const STALLED: &str = "SPV runtime stalled; the store was not flushed";
const TOO_SLOW: &str =
    "the SPV client did not stop within 120 s; whether its store was flushed is not known";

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
pub struct SpvNode {
    rt: Option<Runtime>,
    /// The one handle left at shutdown, which consumes the client. The client clones itself into its
    /// own tasks, which its stop joins.
    client: Option<Arc<SpvClient>>,
    /// The client and caches for the RPC commands, filled in `start` and emptied in `drop_rpc`.
    rpc: Arc<RpcSlot>,
    /// Set before the client.
    fatal: Option<Fatal>,
    shared: Arc<Shared>,
    /// The runtime stalled: the client was leaked and the runtime must not be waited for.
    leaked: bool,
    logger: Option<Arc<Logger>>,
    /// Whether wallet RPC commands are registered (`!disablewallet`).
    wallet_rpc: bool,
}

impl Default for SpvNode {
    fn default() -> Self {
        let warnings = RpcWarnings {
            node: Arc::new(dashd_node::warnings::Warnings::new()),
            deprecated: true,
        };
        Self::new(warnings, true)
    }
}

impl SpvNode {
    pub fn new(warnings: RpcWarnings, wallet_rpc: bool) -> Self {
        let shared = Arc::new(Shared::default());
        let cache = Arc::new(SpvCache::default());
        let rpc = Arc::new(RpcSlot::new(Arc::clone(&shared), cache, warnings));
        Self {
            rt: None,
            client: None,
            rpc,
            fatal: None,
            shared,
            leaked: false,
            logger: None,
            wallet_rpc,
        }
    }
}

impl SpvHost for SpvNode {
    fn start(&mut self, ctx: SpvStart<'_>) -> Result<(), InitFailure> {
        let logger = Arc::clone(ctx.ui.logger());
        self.logger = Some(Arc::clone(&logger));
        self.fatal = Some(Fatal::new(&ctx.abort));
        let (config, peers) = config::client_config(&ctx)?;
        let filters_enabled = config.enable_filters;
        let local_relay = config.enable_mempool_tracking;
        let subversion = config.user_agent.clone();
        let mut wallets = Wallets::new(config.network);
        let wallet = wallet::load(ctx.args, ctx.chain, &ctx.spv_dir, &mut wallets)?;
        let cache = self.rpc.cache();
        cache.reset_start_time(ctx.clock.node_now().secs());
        let events = Arc::new(RdashdEvents::new(&ctx, cache));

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
            let (floor, start) = rt.block_on(covered(client));
            if let Some(text) = start.and_then(|s| wallet.refusal(floor, s, &ctx.spv_dir)) {
                return Err(error(text));
            }
        }
        let run = client.run();
        #[cfg(feature = "test-hooks")]
        let run = crate::test_hooks::spv_run(run);
        rt.block_on(run).map_err(|e| error(e.to_string()))?;
        events.started();
        // Only now does a new store have a start.
        if let Some(wallet) = &wallet {
            let (floor, start) = rt.block_on(covered(client));
            if let Some(text) = start.and_then(|s| wallet.warning(floor, s, &ctx.spv_dir)) {
                ctx.ui.init_warning(&text);
            }
        }

        let info = SpvStaticInfo {
            chain_name: ctx
                .chain
                .devnet_name
                .clone()
                .unwrap_or_else(|| ctx.chain.network.network_id().to_owned()),
            genesis_time: i64::from(ctx.chain.genesis.time),
            spv_dir: ctx.spv_dir.clone(),
            tx_json: TxJsonParams {
                key_io: dashd_node::rpc::key_io_params(ctx.chain),
                service: dashd_rpc::server::is_deprecated_rpc_enabled(ctx.args, "service"),
            },
            subversion,
            local_services: client.local_services(),
            local_relay,
            filters_enabled,
            has_wallet: wallet.is_some(),
        };
        self.rpc.attach(Arc::clone(client), rt.handle().clone(), info);
        let liveness = Liveness::new(&ctx, client, events, Arc::clone(&self.shared));
        ctx.scheduler.schedule_every(move || liveness.tick(), liveness::TICK);
        let file = wallet.map_or_else(|| "none".to_owned(), |w| w.path.display().to_string());
        logger.log_printf(&format!(
            "SPV mode: store {}, wallet {file}, peers {peers}\n",
            ctx.spv_dir.display()
        ));
        #[cfg(feature = "test-hooks")]
        crate::test_hooks::after_spv_start(rt, client.fail_stop(), &ctx.spv_dir);
        Ok(())
    }

    fn register_rpc(&self, table: &Arc<RpcServer>) {
        rpc::register(table, Arc::clone(&self.rpc), self.wallet_rpc);
    }

    /// Nothing to interrupt: only [`shutdown`](Self::shutdown) stops the client's network.
    fn interrupt(&self) {
        #[cfg(feature = "test-hooks")]
        crate::test_hooks::in_spv_interrupt(self.client.as_deref());
    }

    fn shutdown(&mut self) -> Result<(), String> {
        self.shared.stop();
        self.drop_rpc();
        self.rpc.wait_in_flight(rpc::DRAIN_BOUND);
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
        self.rpc.detach();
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
        let latch = Arc::clone(client.fail_stop());
        let (tx, rx) = mpsc::sync_channel(1);
        rt.spawn(async move {
            #[cfg(feature = "test-hooks")]
            crate::test_hooks::before_spv_stop().await;
            let _ = tx.send(client.shutdown().await.map_err(|e| e.to_string()));
        });
        let beat = || self.shared.beat.load(Ordering::SeqCst);
        let stopped = wait_for_stop(&rx, beat, SHUTDOWN_STEP, SHUTDOWN_LIMIT);
        stopped.unwrap_or_else(|gave_up| {
            self.leaked = true;
            Err(gave_up.to_owned())
        })?;
        unreported(&latch, self.fatal.as_ref().expect("set before the client"))
    }
}

/// The error of a stop that found no fault: a fail-stop that tripped once the shutdown was
/// requested, which the events and the liveness job leave to the shutdown. The client's own stop
/// only logs its failed flush.
fn unreported(latch: &SpvFailStop, fatal: &Fatal) -> Result<(), String> {
    match latch.reason() {
        Some(cause) if !fatal.reported() => Err(cause),
        _ => Ok(()),
    }
}

/// The client's stop result, or why the wait for it ended: a whole `step` passed without a
/// heartbeat, or `limit` passed. A tokio timeout is no bound when every worker is blocked.
fn wait_for_stop(
    rx: &mpsc::Receiver<Result<(), String>>,
    beat: impl Fn() -> u64,
    step: Duration,
    limit: Duration,
) -> Result<Result<(), String>, &'static str> {
    let deadline = Instant::now() + limit;
    loop {
        let before = beat();
        match rx.recv_timeout(step) {
            Ok(stopped) => return Ok(stopped),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok(Err("the SPV client's stop panicked".to_owned()));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if beat() == before {
                    return Err(STALLED);
                }
                if Instant::now() >= deadline {
                    return Err(TOO_SLOW);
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

/// The blocks the wallet can be paid in, as heights: the network's first with HD wallets, and the
/// first the store covers, once it has a chain.
async fn covered(client: &SpvClient) -> (u32, Option<u32>) {
    (client.network().await.hd_wallet_sync_floor(), client.anchor_height().await)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stop that outlasts one step is waited for while the runtime runs, up to the limit, and
    /// given up on once it does not.
    #[test]
    fn a_slow_stop_is_waited_for_while_the_runtime_beats() {
        let (step, long) = (Duration::from_millis(50), Duration::from_secs(60));
        let beat = AtomicU64::new(0);
        let beats = || beat.fetch_add(1, Ordering::SeqCst);

        let (tx, rx) = mpsc::sync_channel(1);
        let slow = std::thread::spawn(move || {
            std::thread::sleep(step * 5);
            tx.send(Ok(())).unwrap();
        });
        assert_eq!(wait_for_stop(&rx, beats, step, long), Ok(Ok(())));
        slow.join().unwrap();

        let (tx, rx) = mpsc::sync_channel(1);
        let slower = std::thread::spawn(move || {
            std::thread::sleep(step * 20);
            let _ = tx.send(Ok(()));
        });
        assert_eq!(wait_for_stop(&rx, beats, step, step * 2), Err(TOO_SLOW));
        slower.join().unwrap();

        let (tx, rx) = mpsc::sync_channel(1);
        assert_eq!(wait_for_stop(&rx, || 7, step, long), Err(STALLED), "no beat in a step");
        drop(tx);
        let ended = wait_for_stop(&rx, || 7, step, long);
        assert_eq!(ended, Ok(Err("the SPV client's stop panicked".to_owned())));
    }
}
