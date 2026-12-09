//! A chain host on a `DiskStorageManager`'s store, for the sync managers' chain-input tests
//! (PLAN-r1 §4.3): the managers read the headers the host's chain writes, and each follows a
//! subscriber of it.

use std::time::Duration;

use super::step::{mine, SPACING};
use super::sub::{anchor, rig_in, Rig};
use super::*;
use crate::storage::DiskStorageManager;

pub(crate) struct Host {
    rig: Rig,
    pub(crate) storage: DiskStorageManager,
}

impl Host {
    /// An Established host at the 20000 pack, its subscribers started.
    pub(crate) async fn new() -> Host {
        Self::open(false).await
    }

    /// `new`, with masternodes on: a Candidate store, which [`Host::replace`] can replace.
    pub(crate) async fn replaceable() -> Host {
        Self::open(true).await
    }

    async fn open(mn: bool) -> Host {
        let storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rig = rig_in(storage.store().clone(), dir, mn, 1024, HEADER_WINDOW, |_| {}).await;
        Host {
            rig,
            storage,
        }
    }

    /// Replaces the chain with a new generation at a 10000 pack.
    pub(crate) async fn replace(&self) {
        self.replace_at(10000).await;
    }

    /// Replaces the chain with a new generation at the pack at `height`: at
    /// [`Host::anchor_height`], the anchor the chain had.
    pub(crate) async fn replace_at(&self, height: u32) {
        let out = self.rig.host.handle().replace(pack_anchor(&pack(height, 1_000_000))).await;
        assert!(matches!(out, ReplaceOutcome::Replaced(_)), "{out:?}");
    }

    /// The anchor's height: the first mined header is one above it.
    pub(crate) fn anchor_height() -> u32 {
        anchor().height
    }

    pub(crate) fn subscribe(&self, kind: SubKind) -> ChainSub {
        self.rig.host.subscribe(kind)
    }

    /// `n` headers on the anchor, told apart from other branches by `salt`, sent to the chain.
    pub(crate) async fn chain(&self, n: u32, salt: u8) -> Vec<Header> {
        let headers = mine(anchor().hash, 1_000_000, n, salt);
        self.rig.send(&headers).await;
        headers
    }

    /// `n` headers on the first `keep` of `base`, sent: with more work than `base`, they fork
    /// it at `anchor_height() + keep`.
    pub(crate) async fn branch(&self, base: &[Header], keep: u32, n: u32, salt: u8) -> Vec<Header> {
        let time = 1_000_000 + keep * SPACING;
        let headers = mine(base[keep as usize - 1].hash(), time, n, salt);
        self.rig.send(&headers).await;
        headers
    }

    /// `n` headers on the pack at `height`, sent: the chain after a Reanchor to it.
    pub(crate) async fn chain_at(&self, height: u32, n: u32, salt: u8) -> Vec<Header> {
        let headers = mine(pack(height, 1_000_000).hash, 1_000_000, n, salt);
        self.rig.send(&headers).await;
        headers
    }

    /// `n` headers on the anchor, told apart from other branches by `salt`, not sent.
    pub(crate) fn mined(n: u32, salt: u8) -> Vec<Header> {
        mine(anchor().hash, 1_000_000, n, salt)
    }

    /// The task's unconnecting count for `peer`, through the host's own handle: it outlives a
    /// headers manager moved into its run loop.
    pub(crate) async fn count(&self, peer: dash_chain::PeerId) -> Option<u32> {
        self.rig.host.handle().count(peer).await
    }

    /// Sends `headers` to the chain from another peer, and waits for their reply.
    pub(crate) async fn send(&self, headers: &[Header]) {
        self.rig.send(headers).await;
    }

    /// The chain task's ingress, its replies and its published state, for the headers manager.
    pub(crate) fn chain_io(
        &mut self,
    ) -> (HeaderIngress, IngressReplies, tokio::sync::watch::Receiver<HeaderSyncState>) {
        let (ingress, replies) = self.rig.host.take_ingress().expect("the ingress");
        (ingress, replies, self.rig.host.status())
    }

    /// Closes the feed of every live subscriber of `kind`, as the lag budget closes a pump.
    pub(crate) fn lag(&self, kind: SubKind) {
        for e in self.rig.host.subs.live(ChainGen(1)).iter().filter(|e| e.kind == kind) {
            e.close();
        }
    }

    pub(crate) fn fail(&self) -> Arc<SpvFailStop> {
        Arc::clone(&self.rig.setup.fail)
    }

    /// An open check that placed the wallets on the host's chain as it is now.
    pub(crate) fn opened(&self) -> Arc<crate::client::chain::WalletOpenCheck> {
        let check = crate::client::chain::WalletOpenCheck::default();
        *check.placed.lock() = Some(self.rig.host.pinned().expect("an established chain").gen);
        Arc::new(check)
    }

    /// The filters manager's Reanchor on the host's task.
    pub(crate) fn reanchor(&self) -> BirthReanchor {
        BirthReanchor::new(&self.rig.host.handle())
    }
}

/// `sub`'s next item.
pub(crate) async fn item(sub: &mut ChainSub) -> SubItem {
    match tokio::time::timeout(Duration::from_secs(60), sub.next()).await {
        Ok(Ok(item)) => item,
        other => panic!("{other:?}"),
    }
}

/// `sub`'s next item, which is a `Resync` for `why`.
pub(crate) async fn resync(sub: &mut ChainSub, why: ResyncWhy) -> SubItem {
    let next = item(sub).await;
    assert!(
        matches!(&next, SubItem::Notice(ChainNotice::Resync { why: w, .. }) if *w == why),
        "{next:?}"
    );
    next
}

/// `sub`'s next item, which is a notice of a move to the tip `to`, with the fork `fork` when
/// it is a reorg.
pub(crate) async fn moved(sub: &mut ChainSub, to: &Header, fork: Option<u32>) -> SubItem {
    let next = item(sub).await;
    let at = match &next {
        SubItem::Notice(ChainNotice::Advanced {
            to,
            ..
        }) => (to.hash, None),
        SubItem::Notice(ChainNotice::Reorg {
            new_tip,
            fork,
            ..
        }) => (new_tip.hash, Some(fork.height)),
        other => panic!("{other:?}"),
    };
    assert_eq!(at, (to.hash(), fork), "{next:?}");
    next
}

/// A dash-chain hash as dashcore's.
pub(crate) fn core_hash(h: &Header) -> dashcore::BlockHash {
    dashcore::BlockHash::from_byte_array(*h.hash().as_bytes())
}
