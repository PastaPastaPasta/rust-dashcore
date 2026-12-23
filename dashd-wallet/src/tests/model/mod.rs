//! The reference the real ledger is tested against (WL2 design §21.2): Core's rules written out over
//! plain maps, with no storage, threads or caches.
//!
//! - [`wallet`]: the rules.
//! - [`real`]: the wallet they are compared with.
//! - [`plan`]: random sequences of steps that a chain could really take.
//! - [`run`]: applies one sequence to two wallets, compares them, and cuts a failing one down.
//! - `cases`: sequences whose result is written out by hand.
//!
//! Core lines are `wallet/wallet.cpp` at v24.0.7 unless they name another file.

mod cases;
mod plan;
mod real;
mod run;
mod wallet;

use std::collections::BTreeMap;
use std::fmt;

use dash_consensus::TxRef;
use dash_consensus::primitives::TxHash;
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{BlockKey, MempoolRemovalReason, Script, TxNotice, TxState};

/// The wallet that is tested against the model. A changed copy of the model can stand here too, to
/// see that the tests find the change.
type UnderTest = real::Real;

/// A wallet over a `FakeChain` of its own. The same steps make the same blocks on every chain.
trait Subject {
    /// A new wallet that owns `scripts`, loaded on a chain that has only its genesis block.
    fn new(scripts: &[Script]) -> Self
    where
        Self: Sized;

    /// Returns once the wallet has handled every event of the step. False where Core refuses.
    fn apply(&mut self, step: &Step) -> bool;

    /// `None` while the wallet is not loaded.
    fn picture(&mut self) -> Option<Picture>;
}

#[derive(Clone)]
enum Step {
    /// `setmocktime`, which the next blocks carry too.
    Time(i64),
    Mine(Vec<TxRef>),
    /// Disconnects `depth` blocks, then connects `blocks`.
    Reorg {
        depth: u32,
        blocks: Vec<Vec<TxRef>>,
    },
    MempoolAdd(TxRef),
    MempoolRemove(TxRef, MempoolRemovalReason),
    InstantLock(TxRef),
    /// `CommitTransaction`; the mempool takes the transaction when `accepted`.
    Send {
        tx: TxRef,
        accepted: bool,
    },
    Abandon(TxRef),
    Unload,
    /// The mempool takes what the wallet submits again when `accepted`.
    Load {
        accepted: bool,
    },
}

impl Step {
    /// The chain's part of the step.
    fn drive(&self, chain: &FakeChain) {
        match self {
            Step::Time(time) => chain.set_time(*time),
            Step::Mine(txs) => {
                chain.mine(txs.clone());
            }
            Step::Reorg {
                depth,
                blocks,
            } => chain.reorg(*depth, blocks.clone()),
            Step::MempoolAdd(tx) => chain.add_to_mempool(tx.clone()),
            Step::MempoolRemove(tx, reason) => chain.remove_from_mempool(&tx.txid(), *reason),
            Step::InstantLock(tx) => chain.lock_transaction(tx.clone()),
            Step::Send {
                accepted,
                ..
            }
            | Step::Load {
                accepted,
            } => chain.refuse_broadcasts((!accepted).then_some("refused")),
            Step::Abandon(_) | Step::Unload => {}
        }
    }
}

/// Everything that is compared after a step. Slice 5 adds the balances, the coin list and the pool
/// counters.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Picture {
    last_block: BlockKey,
    txs: BTreeMap<TxHash, TxPicture>,
    /// Since the last picture, in order.
    notices: Vec<Notice>,
    /// What it gave to the mempool since the last picture, taken or not, and whether to relay it.
    offered: Vec<(TxHash, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TxPicture {
    state: TxState,
    order_pos: i64,
    time_received: u32,
    time_smart: u32,
    /// The outputs for which `IsSpent` is true.
    spent: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Notice {
    /// `transaction_changed`.
    Changed(TxNotice),
    /// `transaction_added`.
    Added {
        txid: TxHash,
        block: Option<BlockKey>,
    },
    /// `instant_lock_received`.
    Locked(TxHash),
}

impl Notice {
    fn txid(&self) -> TxHash {
        match self {
            Notice::Changed(notice) => notice.txid,
            Notice::Added {
                txid,
                ..
            }
            | Notice::Locked(txid) => *txid,
        }
    }
}

/// A transaction by its lock time, which is its number, with the inputs and output scripts.
struct Short<'a>(&'a TxRef);

impl fmt::Display for Short<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Short(tx) = self;
        write!(f, "#{} {:.8} (", tx.lock_time(), tx.txid().to_string())?;
        for input in tx.inputs() {
            let prevout = input.prevout();
            write!(f, "{:.8}:{} ", prevout.txid().to_string(), prevout.index())?;
        }
        f.write_str("->")?;
        for output in tx.outputs() {
            let script = output.script_pubkey().as_bytes();
            write!(f, " {:02x?}={}", script.get(3..7).unwrap_or(script), output.value())?;
        }
        f.write_str(")")
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let block = |f: &mut fmt::Formatter<'_>, txs: &[TxRef]| {
            f.write_str(" [")?;
            txs.iter().try_for_each(|tx| write!(f, " {}", Short(tx)))?;
            f.write_str(" ]")
        };
        match self {
            Step::Time(time) => write!(f, "time {time}"),
            Step::Mine(txs) => {
                f.write_str("mine")?;
                block(f, txs)
            }
            Step::Reorg {
                depth,
                blocks,
            } => {
                write!(f, "reorg {depth}")?;
                blocks.iter().try_for_each(|txs| block(f, txs))
            }
            Step::MempoolAdd(tx) => write!(f, "mempool + {}", Short(tx)),
            Step::MempoolRemove(tx, reason) => write!(f, "mempool - {} {reason:?}", Short(tx)),
            Step::InstantLock(tx) => write!(f, "instant lock {}", Short(tx)),
            Step::Send {
                tx,
                accepted,
            } => write!(f, "send {} accepted={accepted}", Short(tx)),
            Step::Abandon(tx) => write!(f, "abandon {}", Short(tx)),
            Step::Unload => f.write_str("unload"),
            Step::Load {
                accepted,
            } => write!(f, "load accepted={accepted}"),
        }
    }
}
