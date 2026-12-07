use super::seam::ClOwner;
use crate::client::chain::{
    ChainSub, LockInput, LockSeam, LockWake, OwnerLink, OwnerLinkRx, OwnerSeam, SubItem,
};
use crate::error::SyncResult;
use crate::network::{InboundMessage, MessageType, NetworkManager};
use crate::storage::{BlockHeaderStorage, MetadataStorage};
use crate::sync::{
    ChainLockManager, ManagerIdentifier, SyncEvent, SyncManager, SyncManagerProgress, SyncState,
};
use async_trait::async_trait;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::Inventory;
use std::net::SocketAddr;
use std::sync::Arc;

#[async_trait]
impl<H: BlockHeaderStorage, M: MetadataStorage> SyncManager for ChainLockManager<H, M> {
    fn identifier(&self) -> ManagerIdentifier {
        ManagerIdentifier::ChainLock
    }

    fn state(&self) -> SyncState {
        self.progress.state()
    }

    fn set_state(&mut self, state: SyncState) {
        self.progress.set_state(state);
    }

    fn wanted_message_types(&self) -> &'static [MessageType] {
        &[MessageType::ChainLock, MessageType::Inv]
    }

    fn on_disconnect(&mut self) {
        self.requested_chainlocks.clear();
        self.masternode_ready = false;
    }

    async fn handle_message(
        &mut self,
        peer: SocketAddr,
        msg: InboundMessage,
        network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        match &*msg {
            NetworkMessage::CLSig(chainlock) => {
                self.chainlock_by_seam(chainlock, msg.sender()).await
            }
            NetworkMessage::Inv(inv) => {
                // Check for ChainLock inventory items, filtering out already-requested ones
                let chainlocks_to_request: Vec<Inventory> = inv
                    .iter()
                    .filter(|item| {
                        if let Inventory::ChainLock(hash) = item {
                            // Only request if we haven't already requested this ChainLock
                            !self.requested_chainlocks.contains(hash)
                        } else {
                            false
                        }
                    })
                    .cloned()
                    .collect();

                if !chainlocks_to_request.is_empty() {
                    tracing::info!(
                        "Received {} ChainLock announcements, requesting via getdata",
                        chainlocks_to_request.len()
                    );
                    if network
                        .send_to(peer, NetworkMessage::GetData(chainlocks_to_request.clone()))
                        .await
                    {
                        for item in &chainlocks_to_request {
                            if let Inventory::ChainLock(hash) = item {
                                self.requested_chainlocks.insert(*hash);
                            }
                        }
                    }
                }
                Ok(vec![])
            }
            _ => Ok(vec![]),
        }
    }

    async fn handle_sync_event(
        &mut self,
        event: &SyncEvent,
        _network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        // `MasternodeStateUpdated` fires on every MnListDiff / QRInfo
        // update. Once ready, each one only retries a deferred chainlock;
        // the rest below is one-shot startup work. Also drop buffered
        // events that arrive between `stop_sync` and the next
        // `start_sync`, otherwise the one-shot would force `Synced` while
        // peerless. `MasternodeStateUpdated` re-fires once `MasternodesManager`
        // completes a sync cycle after reconnect.
        if self.state() == SyncState::WaitingForConnections {
            return Ok(vec![]);
        }

        // A chainlock waiting for its header is retried as headers are stored.
        let retry = match event {
            SyncEvent::MasternodeStateUpdated {
                ..
            } => true,
            SyncEvent::BlockHeadersStored {
                ..
            } => self.masternode_ready,
            _ => false,
        };
        if !retry {
            return Ok(vec![]);
        }

        if self.masternode_ready {
            return Ok(self
                .revalidate_pending()
                .await
                .map(|chain_lock| SyncEvent::ChainLockReceived {
                    chain_lock,
                    validated: true,
                })
                .into_iter()
                .collect());
        }

        let chainlock = self.on_masternode_ready().await;
        self.set_state(SyncState::Synced);
        tracing::info!("ChainLock manager synced (masternode data available)");

        // Re-broadcast the best chainlock we know about so downstream
        // consumers (e.g. the wallet manager's record promotion) learn
        // pre-ready state without waiting for a fresh CLSig from the
        // network. Covers both the persisted-from-disk case and a
        // chainlock that arrived during initial sync but couldn't be
        // validated until now.
        if self.chainlocks_enabled() {
            if let Some(chain_lock) = chainlock {
                return Ok(vec![SyncEvent::ChainLockReceived {
                    chain_lock,
                    validated: true,
                }]);
            }
        }

        Ok(vec![])
    }

    fn progress(&self) -> SyncManagerProgress {
        SyncManagerProgress::ChainLock(self.progress.clone())
    }

    fn take_chain_sub(&mut self) -> Option<ChainSub> {
        self.chain.take()
    }

    async fn handle_chain_item(
        &mut self,
        item: SubItem,
        _network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        Ok(self.floor_notice(item).await)
    }

    fn take_lock_link(&mut self) -> Option<OwnerLinkRx> {
        self.seam.take_link()
    }

    fn bind_lock_owner(&mut self, link: &OwnerLink, network: &Arc<dyn NetworkManager>) {
        let mut owner = ClOwner::new(
            OwnerSeam::new(&link.handle, link.probe.clone()),
            link.headers.clone(),
            network.clone(),
        );
        owner.pending = link.pending.lock().take();
        self.seam = LockSeam::Owner(Box::new(owner));
    }

    async fn restore_lock(&mut self, link: &OwnerLink) -> SyncResult<()> {
        let floor = crate::client::chain::pinned(&link.source).and_then(|pin| pin.snap.cl_floor);
        if let Some(lock) = self
            .stored_chainlock()
            .filter(|lock| {
                self.chainlocks_enabled() && floor.is_none_or(|f| f.height < lock.block_height)
            })
            .cloned()
        {
            self.restore_chainlock(&lock).await?;
        }
        if let Some(done) = self.restore_done.take() {
            let _ = done.send(());
        }
        Ok(())
    }

    fn take_lock_input(&mut self) -> Option<LockInput> {
        self.owner_lock_input()
    }

    fn lock_retry_from(&self) -> Option<u64> {
        self.owner_retry_from()
    }

    async fn handle_lock_wake(
        &mut self,
        wake: LockWake,
        _network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        self.lock_wake(wake).await
    }
}
