//! The run's header chain (DEC-2317): one value gives the ChainLock dispatch its view and the
//! managers their chain inputs, so neither half of the switch is built without the other.

use std::sync::Arc;

use key_wallet_manager::WalletInterface;
use tokio::sync::{broadcast, mpsc, RwLock};
use tokio::task::JoinHandle;

use super::chain::{
    self, ChainSub, GuardedEstablish, HeaderHandle, HeaderIngress, IngressReplies, SourceState,
    SpvChainHost, SubKind, WalletOpenCheck,
};
use super::event_handler::ChainView;
use super::SpvFailStop;
use crate::error::{SpvError, SyncError};
use crate::storage::PersistentBlockHeaderStorage;
use crate::sync::{ChainIo, SyncEvent};

/// Where a run's managers and its ChainLock dispatch read the header chain from.
pub(super) enum ChainMode {
    /// The header storage, with no chain input: the managers `new` builds for the stored
    /// progress, and tests.
    Headers(Arc<RwLock<PersistentBlockHeaderStorage>>),
    /// The chain host's chain, which stores every header.
    Chain(ChainRun),
}

/// The chain host a run opened, and the tasks that start and follow it.
pub(super) struct ChainRun {
    pub(super) host: Arc<SpvChainHost>,
    pub(super) ingress: Option<(HeaderIngress, IngressReplies)>,
    fail: Arc<SpvFailStop>,
    starter: Option<JoinHandle<()>>,
    bridge: Option<JoinHandle<()>>,
}

impl ChainRun {
    pub(super) fn new(mut host: SpvChainHost, fail: Arc<SpvFailStop>) -> Self {
        Self {
            ingress: host.take_ingress(),
            host: Arc::new(host),
            fail,
            starter: None,
            bridge: None,
        }
    }
}

impl ChainMode {
    /// The dispatch's view of whether the wallets' chain holds a chainlock's block.
    pub(super) fn dispatch_view(&self) -> ChainView {
        match self {
            ChainMode::Headers(headers) => ChainView::Headers(Arc::clone(headers)),
            ChainMode::Chain(run) => {
                let source = run.host.source();
                ChainView::Chain(Arc::new(move || chain::pinned(&source)))
            }
        }
    }

    /// A subscriber of `kind`; none without a chain.
    pub(super) fn subscribe(&self, kind: SubKind) -> Option<ChainSub> {
        match self {
            ChainMode::Headers(_) => None,
            ChainMode::Chain(run) => Some(run.host.subscribe(kind)),
        }
    }

    /// The header task's handle, for the ChainLock manager; none without a chain.
    pub(super) fn header_task(&self) -> Option<HeaderHandle> {
        match self {
            ChainMode::Headers(_) => None,
            ChainMode::Chain(run) => Some(run.host.handle()),
        }
    }

    /// The filters manager's subscriber and the latch its refused wallet rewind trips: with
    /// them its commits store locators, without them heights alone.
    pub(super) fn filters_chain(&self) -> Option<(ChainSub, Arc<SpvFailStop>)> {
        match self {
            ChainMode::Headers(_) => None,
            ChainMode::Chain(run) => {
                Some((run.host.subscribe(SubKind::Filters), Arc::clone(&run.fail)))
            }
        }
    }

    /// The headers manager's way to the header task, once: a chain whose ingress is gone is an
    /// error, not a headers manager that drops every header while the rest follow the chain.
    pub(super) fn chain_io(&mut self) -> Result<Option<ChainIo>, SpvError> {
        match self {
            ChainMode::Headers(_) => Ok(None),
            ChainMode::Chain(run) => {
                let (ingress, replies) = run.ingress.take().ok_or_else(|| {
                    SyncError::InvalidState("the header task's ingress was taken".into())
                })?;
                Ok(Some(ChainIo::new(ingress, replies, run.host.status())))
            }
        }
    }

    /// Spawns the chain's event bridge onto `events`, and the task that starts the chain's
    /// subscribers: with masternodes on it first establishes the anchor at the first caught-up,
    /// not behind state (the Q1 interim, DEC-2240), then runs the wallets' open check (DEC-2271)
    /// and starts the subscribers. A failure there reaches `failure`.
    pub(super) fn start<W: WalletInterface + 'static>(
        &mut self,
        wallet: Arc<RwLock<W>>,
        check: Arc<WalletOpenCheck>,
        masternodes: bool,
        events: broadcast::Sender<SyncEvent>,
        failure: mpsc::Sender<String>,
    ) {
        let ChainMode::Chain(run) = self else {
            return;
        };
        run.bridge = Some(tokio::spawn(run.host.event_bridge(events).run()));
        let (host, fail) = (Arc::clone(&run.host), Arc::clone(&run.fail));
        run.starter = Some(tokio::spawn(async move {
            if let Err(e) = start_chain(&host, &wallet, &check, &fail, masternodes).await {
                let _ = failure.try_send(format!("starting the header chain: {e}"));
            }
        }));
    }

    /// Closes the subscribers' feeds, so a header step parked on a pump returns.
    pub(super) fn stop_subscribers(&self) {
        if let ChainMode::Chain(run) = self {
            run.host.stop_subscribers();
        }
    }

    /// Ends the starter, drops the host and its handle, and waits until the header task has
    /// published `Stopped`, which ends the bridge. The managers have ended first.
    pub(super) async fn stop(self) {
        let ChainMode::Chain(run) = self else {
            return;
        };
        if let Some(starter) = run.starter {
            starter.abort();
            let _ = starter.await;
        }
        let mut source = run.host.source();
        drop(run.host);
        let _ = source.wait_for(|s| matches!(s.state, SourceState::Stopped)).await;
        if let Some(bridge) = run.bridge {
            let _ = bridge.await;
        }
    }
}

/// The starter's steps, in order.
async fn start_chain<W: WalletInterface>(
    host: &SpvChainHost,
    wallet: &RwLock<W>,
    check: &WalletOpenCheck,
    fail: &SpvFailStop,
    masternodes: bool,
) -> Result<(), SpvError> {
    let mut status = host.status();
    while masternodes && !status.borrow().established {
        let s = status.wait_for(|s| s.established || (s.caught_up && !s.behind)).await;
        if s.map_err(|_| stopped())?.established {
            break;
        }
        match host.handle().establish().await {
            GuardedEstablish::Established => {}
            GuardedEstablish::Stale(_) => status.changed().await.map_err(|_| stopped())?,
            GuardedEstablish::Failed(e) => return Err(e),
        }
    }
    status.wait_for(|s| s.established).await.map_err(|_| stopped())?;
    let pin = host.pinned().ok_or_else(stopped)?;
    check.rewind_wallets_to_chain(&pin, wallet, fail).await?;
    let started = host.start_subscribers().await;
    started.inspect_err(|e| fail.trip(format!("starting the chain's subscribers: {e}")))
}

fn stopped() -> SpvError {
    SyncError::InvalidState("the header task stopped".into()).into()
}
