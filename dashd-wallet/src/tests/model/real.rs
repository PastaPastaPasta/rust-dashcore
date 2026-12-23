use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, LazyLock, Mutex};

use dash_consensus::primitives::{OutPoint, TxHash};
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{
    BlockKey, LoaderListener, Pool, Script, Subscription, TxNotice, Wallet, WalletChain,
    WalletError, WalletListener, WalletLoader as _, with_ops,
};
use tempfile::TempDir;

use super::super::{KEYPOOL, ahead, config, create_keyed, open_on, service};
use super::{Notice, Picture, Step, Subject, TxPicture};
use crate::ledger::Seen;
use crate::{ServiceConfig, WalletService, lock};

const NAME: &str = "w";

/// The first address of each pool.
pub(super) fn scripts() -> Vec<Script> {
    static SCRIPTS: LazyLock<Vec<Script>> = LazyLock::new(|| {
        let (_dir, service) = service();
        let wallet = create_keyed(&service, NAME);
        let pools = [Pool::External, Pool::Internal, Pool::CoinJoin];
        pools.into_iter().flat_map(|pool| ahead(&*wallet, pool, 1)).collect()
    });
    SCRIPTS.clone()
}

/// The wallet as a service loads it, with a file and the wallets' thread.
pub(super) struct Real {
    chain: Arc<FakeChain>,
    service: Arc<WalletService>,
    wallet: Option<Arc<dyn Wallet>>,
    /// The tip at the last unload.
    left_at: Option<BlockKey>,
    heard: Arc<Heard>,
    _follower: Subscription,
    dir: TempDir,
}

#[derive(Default)]
struct Heard(Mutex<Vec<Notice>>);

impl WalletListener for Heard {
    fn transaction_changed(&self, _: &str, notice: &TxNotice) {
        lock(&self.0).push(Notice::Changed(notice.clone()));
    }

    fn transaction_added(&self, _: &str, txid: &TxHash, block: Option<&BlockKey>) {
        lock(&self.0).push(Notice::Added {
            txid: *txid,
            block: block.copied(),
        });
    }
}

/// Listens to each wallet from its load on.
struct Follower(Arc<Heard>, Mutex<Option<Subscription>>);

impl LoaderListener for Follower {
    fn loaded(&self, wallet: &Arc<dyn Wallet>) {
        *lock(&self.1) = Some(wallet.subscribe(self.0.clone()));
    }
}

impl Real {
    fn load(&mut self) {
        if self.left_at != self.chain.tip() {
            self.scan();
        }
        self.wallet = Some(self.service.load(NAME, None).expect("loads").wallet);
    }

    /// What a load does before its events, on the file itself: the service has no scan before
    /// slice 6.
    // Core: :3599-3690, :2107-2170
    fn scan(&self) {
        let wallet = open_on(self.dir.path(), NAME, KEYPOOL, self.chain.clone());
        let _subscription = wallet.subscribe(self.heard.clone());
        let tip = self.chain.tip().expect("a genesis block");
        let scan = wallet.locked(|ops| {
            let fork = ops.state.last_block().expect("a locator").height;
            if fork == tip.height {
                return Ok(());
            }
            ops.state.move_forward(tip);
            for height in fork..=tip.height {
                let hash = self.chain.block_hash(height).expect("on the active chain");
                let meta = self.chain.find_block(&hash).expect("a block");
                let block = self.chain.read_block(&hash)?.expect("has data");
                ops.state.write(|state| {
                    for (tx, pos) in block.txs().iter().zip(0..) {
                        let seen = Seen::Block {
                            key: meta.key,
                            time: meta.time,
                            max_time: meta.max_time,
                            pos,
                            old: true,
                        };
                        state.sync(tx, seen, true)?;
                    }
                    Ok(())
                })?;
            }
            ops.meet_mempool()?;
            ops.write_best_block()
        });
        scan.expect("scans");
    }

    fn wallet(&self) -> &dyn Wallet {
        &**self.wallet.as_ref().expect("is loaded")
    }
}

impl Subject for Real {
    fn new(scripts: &[Script]) -> Real {
        let chain = FakeChain::new();
        let dir = tempfile::tempdir().expect("a directory under TMPDIR");
        let config = ServiceConfig {
            unsafe_sync: true,
            ..config(dir.path())
        };
        let service = WalletService::new(config, chain.clone());
        let heard = Arc::new(Heard::default());
        let follower = service.subscribe(Arc::new(Follower(heard.clone(), Mutex::default())));
        let wallet = create_keyed(&service, NAME);
        let ours = with_ops(&*wallet, |ops| {
            Ok(scripts.iter().all(|script| !ops.is_mine(script).is_empty()))
        });
        assert_eq!(ours, Ok(true));
        Real {
            chain,
            service,
            wallet: Some(wallet),
            left_at: None,
            heard,
            _follower: follower,
            dir,
        }
    }

    fn apply(&mut self, step: &Step) -> bool {
        step.drive(&self.chain);
        let mut done = true;
        match step {
            Step::Send {
                tx,
                ..
            } => {
                let sent = with_ops(self.wallet(), |ops| {
                    ops.commit_transaction(tx.clone(), BTreeMap::new(), Vec::new())
                });
                assert_eq!(sent, Ok(tx.txid()));
            }
            Step::Abandon(tx) => {
                done = match with_ops(self.wallet(), |ops| ops.abandon(&tx.txid())) {
                    Err(WalletError::InvalidAddressOrKey(_)) => false,
                    abandoned => abandoned.map(|()| true).expect("answers"),
                };
            }
            Step::Unload => {
                let wallet = self.wallet.take().expect("is loaded");
                self.service.unload(wallet, None).expect("unloads");
                self.left_at = self.chain.tip();
            }
            Step::Load {
                ..
            } => self.load(),
            _ => {}
        }
        if let Some(wallet) = &self.wallet {
            wallet.sync_with_chain().expect("syncs");
        }
        done
    }

    fn picture(&mut self) -> Option<Picture> {
        let wallet = self.wallet.as_ref()?;
        let picture = with_ops(&**wallet, |ops| {
            let mut txs = BTreeMap::new();
            ops.txs_ordered(&mut |tx| {
                let txid = tx.tx.txid();
                let outputs = 0..tx.tx.outputs().len() as u32;
                let picture = TxPicture {
                    state: tx.state,
                    order_pos: tx.order_pos,
                    time_received: tx.time_received,
                    time_smart: tx.time_smart,
                    spent: outputs.filter(|n| ops.is_spent(&OutPoint::new(txid, *n))).collect(),
                };
                txs.insert(txid, picture);
                true
            });
            Ok(Picture {
                last_block: ops.last_block().expect("a last block"),
                txs,
                notices: mem::take(&mut *lock(&self.heard.0)),
            })
        });
        Some(picture.expect("reads"))
    }
}
