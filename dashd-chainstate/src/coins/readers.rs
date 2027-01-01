//! [`CoinReaders`]: standing threads that read the coins a block still has to spend while V
//! connects it at the tip (BL-1529).
//!
//! V reads a block's coins one after the other, and waits for the disk at each that the engine has
//! not cached. So V times its own reads ([`BlockReads::fetch`]), and the first slow one of a block
//! hands the coins after it to the readers. Blocks whose coins are in memory wake no reader.
//!
//! - The readers only fill the engine's cache. V reads every coin itself, in its own order, and so
//!   meets every error itself; a reader's failed read ends that block's list and is not reported.
//! - V never waits on a reader: it hands the list out with `try_send`. A list ends with its block,
//!   and a read under way then may end later.
//! - Dropping the readers joins them, each after the read it is in: a snapshot never outlives them,
//!   so the engine's owner drops them before it closes the engine.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use dash_consensus::primitives::TxRef;
use dashd_store::KvEngine;

use super::cache::CoinsCache;
use super::key::OutPointKey;
use super::table::CoinsTable;
use crate::chain::{NoWaitGuard, NodeJoinHandle, spawn_thread};
use crate::store::{CoinsReadError, GuardedEngine};

const READERS: usize = 8;

/// A read from memory takes some microseconds, one from an SSD some hundred. A read whose thread
/// lost its CPU can pass for one from the disk, and then the readers work for nothing.
const SLOW_READ: Duration = Duration::from_micros(100);

/// The coins of one block that V has not come to yet.
struct Ahead {
    keys: Vec<OutPointKey>,
    next: AtomicUsize,
}

impl Ahead {
    fn take(&self) -> Option<&OutPointKey> {
        self.keys.get(self.next.fetch_add(1, Ordering::Relaxed))
    }

    fn end(&self) {
        self.next.store(self.keys.len(), Ordering::Relaxed);
    }
}

/// The reader threads: see the module docs.
pub struct CoinReaders {
    lists: Option<Sender<Arc<Ahead>>>,
    threads: Vec<NodeJoinHandle<()>>,
    slow: Duration,
    /// How many blocks handed out a list.
    #[cfg(test)]
    pub(crate) handed_out: Arc<AtomicUsize>,
}

impl CoinReaders {
    /// Starts the threads over `db`.
    ///
    /// # Errors
    ///
    /// The OS refused a thread; the ones already started stop.
    pub fn spawn<E>(db: &Arc<GuardedEngine<E>>) -> std::io::Result<Self>
    where
        E: KvEngine + Send + Sync + 'static,
    {
        Self::with_limit(db, SLOW_READ)
    }

    /// [`Self::spawn`], with the readers woken by a read that takes `slow` or longer.
    pub(crate) fn with_limit<E>(db: &Arc<GuardedEngine<E>>, slow: Duration) -> std::io::Result<Self>
    where
        E: KvEngine + Send + Sync + 'static,
    {
        let (send, lists) = bounded::<Arc<Ahead>>(READERS);
        let mut readers = Self {
            lists: Some(send),
            threads: Vec::with_capacity(READERS),
            slow,
            #[cfg(test)]
            handed_out: Arc::default(),
        };
        for i in 0..READERS {
            let (db, lists) = (Arc::clone(db), lists.clone());
            let read = move || {
                let _marked = NoWaitGuard::set();
                let table = CoinsTable::default();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it waits only for V's next list; the drop closes the channel before it \
                              joins"
                )]
                while let Ok(list) = lists.recv() {
                    let snapshot = db.snapshot();
                    while let Some(k) = list.take() {
                        if !table.warm(&snapshot, k) {
                            list.end();
                        }
                    }
                }
            };
            readers.threads.push(spawn_thread(&format!("d-coinread.{i}"), read)?);
        }
        Ok(readers)
    }

    /// The reads of the next block V connects.
    pub(crate) fn block(&self) -> BlockReads<'_> {
        BlockReads {
            readers: self,
            ahead: None,
        }
    }
}

impl Drop for CoinReaders {
    fn drop(&mut self) {
        self.lists = None;
        for thread in self.threads.drain(..) {
            // A reader has nothing to report. A marked task doesn't wait for it (LO-9).
            let _ = thread.join();
        }
    }
}

/// V's own reads of one block's coins. Its drop ends the block's list.
pub(crate) struct BlockReads<'r> {
    readers: &'r CoinReaders,
    /// What the block's first slow read handed out.
    ahead: Option<Arc<Ahead>>,
}

impl BlockReads<'_> {
    /// Whether `k`, an input of `txs[i]`, is unspent in `tip`, as [`CoinsCache::fetch`] has it. The
    /// first slow read hands the readers what `txs[i..]` still need.
    pub(super) fn fetch<E: KvEngine>(
        &mut self,
        tip: &mut CoinsCache<E>,
        k: &OutPointKey,
        txs: &[TxRef],
        i: usize,
    ) -> Result<bool, CoinsReadError> {
        if let Some(entry) = tip.cached(k) {
            return Ok(!entry.flags.is_spent());
        }
        if self.ahead.is_some() {
            return Ok(tip.fetch(k)?.is_some());
        }
        let start = Instant::now();
        let have = tip.fetch(k)?.is_some();
        if start.elapsed() >= self.readers.slow {
            self.hand_out(still_to_read(tip, txs, i));
        }
        Ok(have)
    }

    #[cold]
    fn hand_out(&mut self, keys: Vec<OutPointKey>) {
        #[cfg(test)]
        self.readers.handed_out.fetch_add(1, Ordering::Relaxed);
        let wanted = keys.len().min(READERS);
        let ahead = self.ahead.insert(Arc::new(Ahead {
            keys,
            next: AtomicUsize::new(0),
        }));
        for _ in 0..wanted {
            // Full while the readers are still in an earlier block's reads: V does without.
            let _ = self.readers.lists.as_ref().map(|lists| lists.try_send(Arc::clone(ahead)));
        }
    }
}

impl Drop for BlockReads<'_> {
    fn drop(&mut self) {
        if let Some(ahead) = &self.ahead {
            ahead.end();
        }
    }
}

/// The coins that `txs[i..]` spend and `tip` has not cached, in their order, without the outputs of
/// the block `txs` itself.
fn still_to_read<E: KvEngine>(tip: &CoinsCache<E>, txs: &[TxRef], i: usize) -> Vec<OutPointKey> {
    let own: HashSet<_> = txs.iter().map(|tx| tx.txid()).collect();
    txs[i..]
        .iter()
        .filter(|tx| !tx.is_coinbase())
        .flat_map(|tx| tx.inputs())
        .map(|input| input.prevout())
        .filter(|out| !own.contains(&out.txid()))
        .map(|out| OutPointKey::new(&out))
        .filter(|k| tip.cached(k).is_none())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_gives_each_coin_once_until_it_ends() {
        let keys: Vec<_> = (0..4).map(|n| OutPointKey([n; 36])).collect();
        let ahead = Ahead {
            keys: keys.clone(),
            next: AtomicUsize::new(0),
        };
        assert_eq!(ahead.take(), Some(&keys[0]));
        assert_eq!(ahead.take(), Some(&keys[1]));
        ahead.end();
        assert_eq!(ahead.take(), None);
        assert_eq!(ahead.take(), None);
    }
}
