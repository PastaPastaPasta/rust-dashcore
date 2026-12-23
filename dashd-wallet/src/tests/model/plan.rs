use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_consensus::primitives::{OutPoint, Transaction, TxHash, TxIn, TxOut, TxType};
use dash_consensus::{Tx, TxRef};
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{MempoolRemovalReason, Script, TxState, WalletChain};

use super::{Picture, Step};

const MAX_REORG: u64 = 8;
/// How many of the newest transactions are used again, so that they meet each other often.
const RECENT: usize = 10;

/// SplitMix64.
pub(super) struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> Option<T> {
        (!from.is_empty()).then(|| from[self.below(from.len() as u64) as usize].clone())
    }
}

/// The transactions of a chain, and what they spend.
#[derive(Default)]
struct Coins {
    txs: BTreeSet<TxHash>,
    spent: BTreeSet<OutPoint>,
}

impl Coins {
    fn add(&mut self, tx: &TxRef) {
        self.txs.insert(tx.txid());
        self.spent.extend(tx.inputs().iter().map(TxIn::prevout));
    }
}

/// Turns numbers into steps that a chain could take from where it is. A number means something in
/// every situation, so any part of a sequence is a sequence too.
pub(super) struct Planner {
    scripts: Vec<Script>,
    /// Every transaction made so far, parents first.
    txs: Vec<TxRef>,
}

impl Planner {
    pub fn new(scripts: Vec<Script>) -> Planner {
        Planner {
            scripts,
            txs: Vec::new(),
        }
    }

    /// `wallet` is the wallet's last picture.
    pub fn plan(
        &mut self,
        number: u64,
        chain: &FakeChain,
        loaded: bool,
        wallet: &Picture,
    ) -> Vec<Step> {
        let rng = &mut Rng::new(number);
        match rng.below(30) {
            0..5 => self.mempool_add(rng, chain),
            5..10 => vec![Step::Mine(self.block(rng, &mut Self::confirmed(chain, 0)))],
            10..15 => self.reorg(rng, chain),
            15..18 => self.mempool_remove(rng, chain),
            18..21 => {
                let genesis = chain.block_hash(0).and_then(|hash| chain.find_block(&hash));
                let earliest = genesis.expect("a genesis block").time;
                let time = chain.now() + rng.below(1300) as i64 - 400;
                vec![Step::Time(time.max(earliest))]
            }
            21 => self.recent(rng).map(Step::InstantLock).into_iter().collect(),
            _ if !loaded => vec![Step::Load {
                accepted: self.can_resubmit(chain, wallet) && !rng.one_in(4),
            }],
            22..26 => self.send(rng, chain, wallet),
            26..29 => self.abandon(rng, wallet),
            _ => vec![Step::Unload],
        }
    }

    /// Whether the mempool has a transaction that only the next load finds. A load gets the mempool
    /// in no order, so it can meet a spend of the wallet's coins before the coins themselves.
    // Core: node/interfaces.cpp:1696
    pub fn overlooked(&self, chain: &FakeChain, wallet: &Picture) -> bool {
        let spends_ours = |input: &TxIn| {
            let parent = input.prevout().txid();
            wallet.txs.contains_key(&parent)
                && self.find(&parent).is_some_and(|tx| {
                    let output = &tx.outputs()[input.prevout().index() as usize];
                    output.value() > 0 && self.is_ours(output)
                })
        };
        self.mempool(chain)
            .iter()
            .any(|tx| !wallet.txs.contains_key(&tx.txid()) && tx.inputs().iter().any(spends_ours))
    }

    fn is_ours(&self, output: &TxOut) -> bool {
        self.scripts.iter().any(|ours| ours == output.script_pubkey().as_bytes())
    }

    fn find(&self, txid: &TxHash) -> Option<&TxRef> {
        self.txs.iter().find(|tx| tx.txid() == *txid)
    }

    fn recent(&self, rng: &mut Rng) -> Option<TxRef> {
        rng.pick(&self.txs[self.txs.len().saturating_sub(RECENT)..])
    }

    fn mempool(&self, chain: &FakeChain) -> Vec<TxRef> {
        self.txs.iter().filter(|tx| chain.is_in_mempool(&tx.txid())).cloned().collect()
    }

    /// The active chain without its last `depth` blocks.
    fn confirmed(chain: &FakeChain, depth: i32) -> Coins {
        let mut coins = Coins::default();
        for height in 0..=chain.tip().expect("a genesis block").height - depth {
            let hash = chain.block_hash(height).expect("on the active chain");
            let block = chain.read_block(&hash).expect("reads").expect("has data");
            block.txs().iter().for_each(|tx| coins.add(tx));
        }
        coins
    }

    fn with_mempool(&self, chain: &FakeChain) -> Coins {
        let mut coins = Self::confirmed(chain, 0);
        self.mempool(chain).iter().for_each(|tx| coins.add(tx));
        coins
    }

    /// Whether `tx` can follow `coins`. A parent that no plan made is always there.
    fn fits(&self, tx: &TxRef, coins: &Coins) -> bool {
        !coins.txs.contains(&tx.txid())
            && tx.inputs().iter().map(TxIn::prevout).all(|input| {
                !coins.spent.contains(&input)
                    && (self.find(&input.txid()).is_none() || coins.txs.contains(&input.txid()))
            })
    }

    fn add(&mut self, inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> TxRef {
        let number = u32::try_from(self.txs.len()).expect("a short sequence");
        let raw = Transaction::new(2, TxType::Spend, inputs, outputs, number, vec![]);
        let tx = Arc::new(Tx::new(raw));
        self.txs.push(tx.clone());
        tx
    }

    fn outputs(&self, rng: &mut Rng) -> Vec<TxOut> {
        (0..=rng.below(3))
            .map(|_| {
                let script = match rng.below(8) {
                    0..3 => vec![0x6a],
                    _ => rng.pick(&self.scripts).expect("a wallet with scripts"),
                };
                let value = match rng.below(8) {
                    0 => 0,
                    n => n as i64 * 1000,
                };
                TxOut::from_duffs(value, script.into())
            })
            .collect()
    }

    fn payment(&mut self, rng: &mut Rng, inputs: BTreeSet<OutPoint>) -> TxRef {
        let inputs =
            inputs.into_iter().map(|input| TxIn::new(input, vec![].into(), u32::MAX)).collect();
        let outputs = self.outputs(rng);
        self.add(inputs, outputs)
    }

    fn coinbase(&mut self, rng: &mut Rng) -> TxRef {
        let null = OutPoint::new(TxHash::from([0; 32]), u32::MAX);
        let outputs = self.outputs(rng);
        self.add(vec![TxIn::new(null, vec![].into(), u32::MAX)], outputs)
    }

    /// Spends outputs of the newest transactions, inputs that one of them has already, or coins
    /// from elsewhere.
    fn stranger(&mut self, rng: &mut Rng) -> TxRef {
        let mut inputs = BTreeSet::new();
        for _ in 0..=rng.below(3) / 2 {
            let known = self.recent(rng).and_then(|tx| match rng.below(8) {
                0..3 => {
                    let output = rng.below(tx.outputs().len() as u64);
                    Some(OutPoint::new(tx.txid(), output as u32))
                }
                3..6 if !tx.is_coinbase() => rng.pick(tx.inputs()).map(|input| input.prevout()),
                _ => None,
            });
            let elsewhere = || {
                let mut txid = [0; 32];
                txid.chunks_mut(8).for_each(|part| part.copy_from_slice(&rng.next().to_le_bytes()));
                OutPoint::new(TxHash::from(txid), 0)
            };
            inputs.insert(known.unwrap_or_else(elsewhere));
        }
        self.payment(rng, inputs)
    }

    /// The same transaction with another input script.
    fn clone_of(&mut self, tx: &TxRef) -> TxRef {
        let script = vec![self.txs.len() as u8];
        let inputs = tx.inputs().iter();
        let inputs = inputs
            .map(|input| TxIn::new(input.prevout(), script.clone().into(), input.sequence()))
            .collect();
        let (outputs, number) = (tx.outputs().to_vec(), tx.lock_time());
        let raw = Transaction::new(2, TxType::Spend, inputs, outputs, number, vec![]);
        let tx = Arc::new(Tx::new(raw));
        self.txs.push(tx.clone());
        tx
    }

    /// A transaction for the mempool or a block: an old one, a clone or a new one.
    fn any(&mut self, rng: &mut Rng) -> TxRef {
        match (self.recent(rng), rng.below(8)) {
            (Some(tx), 0) if !tx.is_coinbase() => self.clone_of(&tx),
            (Some(tx), 1..5) => tx,
            _ => self.stranger(rng),
        }
    }

    fn mempool_add(&mut self, rng: &mut Rng, chain: &FakeChain) -> Vec<Step> {
        let coins = self.with_mempool(chain);
        let mut tries = (0..4).map(|_| self.any(rng)).collect::<Vec<_>>().into_iter();
        let tx = tries.find(|tx| !tx.is_coinbase() && self.fits(tx, &coins));
        tx.map(Step::MempoolAdd).into_iter().collect()
    }

    /// A block on top of `coins`, which it is added to.
    fn block(&mut self, rng: &mut Rng, coins: &mut Coins) -> Vec<TxRef> {
        let mut block = Vec::new();
        if rng.one_in(3) {
            block.push(self.coinbase(rng));
        }
        for _ in 0..rng.below(5) {
            let tx = self.any(rng);
            if !tx.is_coinbase() && self.fits(&tx, coins) {
                coins.add(&tx);
                block.push(tx);
            }
        }
        if let Some(tx) = block.first().filter(|tx| tx.is_coinbase()) {
            coins.txs.insert(tx.txid());
        }
        block
    }

    fn reorg(&mut self, rng: &mut Rng, chain: &FakeChain) -> Vec<Step> {
        let height = chain.tip().expect("a genesis block").height;
        let depth = 1 + rng.below(MAX_REORG).min(rng.below(MAX_REORG)) as i32;
        let depth = depth.min(height);
        if depth == 0 {
            return Vec::new();
        }
        let mut coins = Self::confirmed(chain, depth);
        let blocks = (0..rng.below(depth as u64 + 2)).map(|_| self.block(rng, &mut coins));
        vec![Step::Reorg {
            depth: depth as u32,
            blocks: blocks.collect(),
        }]
    }

    /// The mempool's descendants of `roots`, children first.
    fn descendants(&self, chain: &FakeChain, roots: &BTreeSet<TxHash>) -> Vec<TxRef> {
        let mut family = roots.clone();
        let mut out = Vec::new();
        for tx in self.mempool(chain) {
            if !roots.contains(&tx.txid())
                && tx.inputs().iter().any(|input| family.contains(&input.prevout().txid()))
            {
                family.insert(tx.txid());
                out.push(tx);
            }
        }
        out.reverse();
        out
    }

    /// Every reason but `Block`, for which Core sends no event of its own.
    fn mempool_remove(&self, rng: &mut Rng, chain: &FakeChain) -> Vec<Step> {
        let Some(tx) = rng.pick(&self.mempool(chain)) else {
            return Vec::new();
        };
        let reasons = [
            MempoolRemovalReason::Expiry,
            MempoolRemovalReason::SizeLimit,
            MempoolRemovalReason::Reorg,
            MempoolRemovalReason::Conflict,
            MempoolRemovalReason::Manual,
        ];
        let reason = rng.pick(&reasons).expect("a reason");
        let mut gone = self.descendants(chain, &BTreeSet::from([tx.txid()]));
        gone.push(tx);
        gone.into_iter().map(|tx| Step::MempoolRemove(tx, reason)).collect()
    }

    /// Spends one or two of the wallet's coins, now and then one that is spent or gone.
    fn send(&mut self, rng: &mut Rng, chain: &FakeChain, wallet: &Picture) -> Vec<Step> {
        let careless = rng.one_in(4);
        let mut owned = Vec::new();
        for (txid, entry) in &wallet.txs {
            let tx = self.find(txid).expect("a transaction of the plan");
            let outputs = tx.outputs().iter().zip(0..);
            owned.extend(
                outputs
                    .filter(|(output, n)| {
                        self.is_ours(output) && (careless || !entry.spent.contains(n))
                    })
                    .map(|(_, n)| OutPoint::new(*txid, n)),
            );
        }
        let inputs: BTreeSet<OutPoint> =
            (0..=rng.below(2)).filter_map(|_| rng.pick(&owned)).collect();
        if inputs.is_empty() {
            return Vec::new();
        }
        let tx = self.payment(rng, inputs);
        let accepted = self.fits(&tx, &self.with_mempool(chain)) && !rng.one_in(3);
        vec![Step::Send {
            tx,
            accepted,
        }]
    }

    fn abandon(&self, rng: &mut Rng, wallet: &Picture) -> Vec<Step> {
        let inactive =
            wallet.txs.iter().filter(|(_, entry)| matches!(entry.state, TxState::Inactive { .. }));
        let txids: Vec<TxHash> = match rng.below(8) {
            0 => self.txs.iter().map(|tx| tx.txid()).collect(),
            1..5 => inactive.map(|(txid, _)| *txid).collect(),
            _ => wallet.txs.keys().copied().collect(),
        };
        let tx = rng.pick(&txids).and_then(|txid| self.find(&txid).cloned());
        tx.map(Step::Abandon).into_iter().collect()
    }

    /// Whether the mempool would take everything a load submits, which leaves out what has an
    /// InstantSend lock: `FakeChain` takes all or nothing.
    fn can_resubmit(&self, chain: &FakeChain, wallet: &Picture) -> bool {
        let active = |hash| chain.find_block(&hash).is_some_and(|block| block.in_active_chain);
        let mut coins = self.with_mempool(chain);
        let by_order: BTreeMap<i64, (&TxHash, &TxState)> =
            wallet.txs.iter().map(|(txid, tx)| (tx.order_pos, (txid, &tx.state))).collect();
        by_order.into_values().all(|(txid, state)| {
            let tx = self.find(txid).expect("a transaction of the plan");
            let stays = match state {
                TxState::Conflicted {
                    block,
                    ..
                } => active(*block),
                TxState::Inactive {
                    abandoned,
                } => *abandoned,
                _ => false,
            };
            let locked = chain.is_instant_send_locked(txid);
            if stays || locked || tx.is_coinbase() || coins.txs.contains(txid) {
                return true;
            }
            let fits = self.fits(tx, &coins);
            coins.add(tx);
            fits
        })
    }
}
