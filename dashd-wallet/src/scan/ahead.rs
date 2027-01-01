//! Reads the next blocks of a scan on threads of their own: reading and decoding the blocks takes
//! most of a scan's time.
//!
//! A reader takes a run of blocks at a time. Small blocks are read in microseconds, and handing
//! over each one would take longer than that.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dash_consensus::Block;
use dashd_wallet_api::{BlockKey, WalletChain};

use crate::lock;

/// How many runs are read before the scan asks for them. With [`RUN_BYTES`] and one more block of
/// 2 MB each, they take less than 16 MB.
const DEPTH: usize = 7;

/// The longest run.
const RUN_BLOCKS: usize = 64;

/// A run ends with the block that reaches this size.
const RUN_BYTES: usize = 256 * 1024;

/// A run ends with the block that is read after this time: the scan may be waiting for the run,
/// and is not asked to stop meanwhile.
const RUN_TIME: Duration = Duration::from_millis(10);

/// One reader alone gains nothing: the scan would wait for it for most of the time.
const MOST_READERS: usize = 4;

/// Shorter scans read every block themselves.
const SHORTEST: i32 = 32;

/// The blocks from the one that the scan is at. Whether a block is still in the active chain is
/// for the scan to ask, when it has the data.
pub(super) struct Ahead {
    shared: Arc<Shared>,
    readers: Vec<JoinHandle<()>>,
}

struct Shared {
    chain: Arc<dyn WalletChain>,
    stop_height: i32,
    queue: Mutex<Queue>,
    /// The scan waits here for its next block.
    filled: Condvar,
    /// The readers wait here for something to do.
    room: Condvar,
    /// Counts the starts, and the end: what a reader took in an earlier one is of no use. Changes
    /// with the queue locked.
    start: AtomicU64,
}

struct Queue {
    next: Next,
    /// In the order of the chain.
    runs: VecDeque<Run>,
    /// How many blocks a reader takes.
    length: usize,
    /// The runs of an earlier start that a reader still has.
    stale: usize,
    closed: bool,
    scan_waits: bool,
    /// How many readers wait.
    idle: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Next {
    Block(BlockKey),
    /// A reader looks for it.
    Sought,
    /// The end of the scan's range, or of the chain.
    End,
}

/// At least one block.
struct Run {
    blocks: VecDeque<BlockKey>,
    state: State,
}

enum State {
    Unread,
    Reading,
    /// `None` for a block that the reader got no data of.
    Read(VecDeque<Option<Arc<Block>>>),
}

/// What a reader does next.
enum Work {
    /// Looks for the blocks of a run from this one on, at most that many.
    Seek(BlockKey, usize),
    Read(VecDeque<BlockKey>),
}

impl Ahead {
    /// Starts to read at `first`. `None` for a short scan, and when no thread is to be had.
    pub fn new(
        chain: &Arc<dyn WalletChain>,
        first: BlockKey,
        stop_height: Option<i32>,
    ) -> Option<Ahead> {
        // Half of the machine is left to the node by one scan.
        let cores = thread::available_parallelism().map_or(1, usize::from);
        Self::with_readers(chain, first, stop_height, cores.div_ceil(2).min(MOST_READERS))
    }

    fn with_readers(
        chain: &Arc<dyn WalletChain>,
        first: BlockKey,
        stop_height: Option<i32>,
        readers: usize,
    ) -> Option<Ahead> {
        let stop_height = stop_height.unwrap_or(i32::MAX);
        let last = chain.tip()?.height.min(stop_height);
        if last.saturating_sub(first.height) < SHORTEST {
            return None;
        }
        let shared = Arc::new(Shared {
            chain: chain.clone(),
            stop_height,
            queue: Mutex::new(Queue {
                next: Next::Block(first),
                runs: VecDeque::new(),
                length: 1,
                stale: 0,
                closed: false,
                scan_waits: false,
                idle: 0,
            }),
            filled: Condvar::new(),
            room: Condvar::new(),
            start: AtomicU64::new(0),
        });
        let readers = (0..readers).map_while(|_| {
            let shared = shared.clone();
            thread::Builder::new().name("walletscan".into()).spawn(move || shared.read()).ok()
        });
        let readers: Vec<_> = readers.collect();
        (!readers.is_empty()).then_some(Ahead {
            shared,
            readers,
        })
    }

    /// The data of `block`. `None` when nobody reads it, since the chain went another way, or when
    /// the reader got none: the scan reads the block itself, and [the readers
    /// go on](Self::go_on_at) at the next one.
    pub fn take(&self, block: &BlockKey) -> Option<Arc<Block>> {
        let mut queue = lock(&self.shared.queue);
        loop {
            let comes = match queue.runs.front_mut() {
                Some(run) if run.blocks.front() != Some(block) => false,
                Some(Run {
                    blocks,
                    state: State::Read(data),
                }) => {
                    blocks.pop_front();
                    let data = data.pop_front().flatten();
                    if blocks.is_empty() {
                        queue.runs.pop_front();
                        self.shared.wake_reader(&queue);
                    }
                    return data;
                }
                Some(_) => true,
                None => queue.next == Next::Block(*block) || queue.next == Next::Sought,
            };
            if !comes {
                self.shared.start.fetch_add(1, Ordering::Relaxed);
                queue.stale += queue.count(|state| matches!(state, State::Reading));
                queue.runs.clear();
                queue.next = Next::End;
                return None;
            }
            queue.scan_waits = true;
            queue = self.shared.filled.wait(queue).unwrap_or_else(PoisonError::into_inner);
            queue.scan_waits = false;
        }
    }

    /// The scan comes to `block`: the readers go on there when they have come to an end.
    pub fn go_on_at(&self, block: BlockKey) {
        let mut queue = lock(&self.shared.queue);
        if queue.runs.is_empty() && queue.next == Next::End {
            queue.next = Next::Block(block);
            self.shared.wake_reader(&queue);
        }
    }
}

impl Drop for Ahead {
    /// Waits for the reads that are under way.
    fn drop(&mut self) {
        let mut queue = lock(&self.shared.queue);
        queue.closed = true;
        self.shared.start.fetch_add(1, Ordering::Relaxed);
        self.shared.room.notify_all();
        drop(queue);
        for reader in self.readers.drain(..) {
            // It catches its panics.
            let _ = reader.join();
        }
    }
}

impl Queue {
    /// Where the first run is that a reader can take now.
    fn unread(&self) -> Option<usize> {
        self.runs.iter().position(|run| matches!(run.state, State::Unread))
    }

    /// The runs that wait to be read take no memory to speak of. The first of them comes before
    /// every other work, so the scan never waits for one that finds no room.
    fn has_room(&self) -> bool {
        self.stale + self.count(|state| !matches!(state, State::Unread)) < DEPTH
    }

    fn count(&self, which: impl Fn(&State) -> bool) -> usize {
        self.runs.iter().filter(|run| which(&run.state)).count()
    }

    fn has_work(&self) -> bool {
        self.has_room() && (self.unread().is_some() || matches!(self.next, Next::Block(_)))
    }

    fn take_work(&mut self) -> Option<Work> {
        if !self.has_room() {
            return None;
        }
        let Some(at) = self.unread() else {
            let Next::Block(first) = self.next else {
                return None;
            };
            self.next = Next::Sought;
            return Some(Work::Seek(first, self.length));
        };
        let run = &mut self.runs[at];
        let rest = run.blocks.split_off(self.length.min(run.blocks.len()));
        run.state = State::Reading;
        let blocks = run.blocks.clone();
        self.insert_unread(at + 1, rest);
        Some(Work::Read(blocks))
    }

    fn insert_unread(&mut self, at: usize, blocks: VecDeque<BlockKey>) {
        if !blocks.is_empty() {
            self.runs.insert(
                at,
                Run {
                    blocks,
                    state: State::Unread,
                },
            );
        }
    }

    /// The first blocks of the run that begins with `first` were read. The others are left for
    /// whoever comes next. True for the run that the scan is at.
    fn fill(&mut self, first: BlockKey, data: VecDeque<Option<Arc<Block>>>) -> bool {
        let Some(at) = self.runs.iter().position(|run| run.blocks.front() == Some(&first)) else {
            return false;
        };
        let run = &mut self.runs[at];
        let rest = run.blocks.split_off(data.len());
        self.length = match rest.is_empty() {
            true => self.length.max(data.len() * 2).min(RUN_BLOCKS),
            false => data.len(),
        };
        run.state = State::Read(data);
        self.insert_unread(at + 1, rest);
        at == 0
    }
}

impl Shared {
    /// One is enough: a reader that finds more than it takes wakes the next.
    fn wake_reader(&self, queue: &Queue) {
        if queue.idle > 0 && queue.has_work() {
            self.room.notify_one();
        }
    }

    /// What to do, and the start it belongs to. `None` at the end.
    fn begin(&self) -> Option<(Work, u64)> {
        let mut queue = lock(&self.queue);
        loop {
            if queue.closed {
                return None;
            }
            if let Some(work) = queue.take_work() {
                self.wake_reader(&queue);
                return Some((work, self.start.load(Ordering::Relaxed)));
            }
            queue.idle += 1;
            queue = self.room.wait(queue).unwrap_or_else(PoisonError::into_inner);
            queue.idle -= 1;
        }
    }

    /// The block after `block`, for a reader to begin with.
    fn after(&self, block: &BlockKey) -> Next {
        let next = self.chain.find_block(&block.hash).and_then(|found| found.next);
        match next {
            Some(hash) if block.height < self.stop_height => Next::Block(BlockKey {
                hash,
                height: block.height + 1,
            }),
            _ => Next::End,
        }
    }

    /// Up to `most` blocks from `first` on, and what comes after them.
    fn seek(&self, first: BlockKey, most: usize) -> (VecDeque<BlockKey>, Next) {
        let (mut blocks, mut last) = (VecDeque::from([first]), first);
        loop {
            let next = panic::catch_unwind(AssertUnwindSafe(|| self.after(&last)));
            match next.unwrap_or(Next::End) {
                Next::Block(next) if blocks.len() < most => {
                    blocks.push_back(next);
                    last = next;
                }
                next => return (blocks, next),
            }
        }
    }

    /// The data of the first of `blocks`, of one at least.
    fn read_run(&self, blocks: &VecDeque<BlockKey>, start: u64) -> VecDeque<Option<Arc<Block>>> {
        let begun = Instant::now();
        let (mut run, mut bytes) = (VecDeque::with_capacity(blocks.len()), 0);
        for block in blocks {
            let data = panic::catch_unwind(AssertUnwindSafe(|| self.chain.read_block(&block.hash)));
            let data = data.ok().and_then(|data| data.ok()).flatten();
            bytes += data.as_ref().map_or(0, |data| data.size() as usize);
            run.push_back(data);
            if !self.is_at(start) || bytes >= RUN_BYTES || begun.elapsed() >= RUN_TIME {
                break;
            }
        }
        run
    }

    fn read(&self) {
        while let Some((work, start)) = self.begin() {
            match work {
                Work::Seek(first, most) => {
                    let (blocks, next) = self.seek(first, most);
                    let mut queue = lock(&self.queue);
                    if self.is_at(start) {
                        queue.next = next;
                        let end = queue.runs.len();
                        queue.insert_unread(end, blocks);
                    }
                }
                Work::Read(blocks) => {
                    let data = self.read_run(&blocks, start);
                    let mut queue = lock(&self.queue);
                    if !self.is_at(start) {
                        drop(data);
                        queue.stale = queue.stale.saturating_sub(1);
                    } else if queue.fill(blocks[0], data) && queue.scan_waits {
                        self.filled.notify_one();
                    }
                }
            }
        }
    }

    /// The scan has not gone elsewhere since `start`.
    fn is_at(&self, start: u64) -> bool {
        self.start.load(Ordering::Relaxed) == start
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32};

    use dash_consensus::Tx;
    use dash_consensus::primitives::{Transaction, TxOut, TxType};
    use dashd_wallet_api::fake::FakeChain;

    use super::*;

    /// A chain with a block of each of these sizes, and a few bytes.
    fn chain(sizes: impl IntoIterator<Item = usize>) -> (Arc<FakeChain>, Vec<BlockKey>) {
        let chain = FakeChain::new();
        let mine = |(id, size)| {
            let outputs = vec![TxOut::from_duffs(1, vec![0; size].into())];
            let tx = Transaction::new(2, TxType::Spend, vec![], outputs, id, vec![]);
            chain.mine(vec![Arc::new(Tx::new(tx))])
        };
        let blocks = (0..).zip(sizes).map(mine).collect();
        (chain, blocks)
    }

    fn start(chain: &Arc<FakeChain>, first: BlockKey) -> Ahead {
        let chain: Arc<dyn WalletChain> = chain.clone();
        Ahead::new(&chain, first, None).expect("a long scan")
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let begun = Instant::now();
        while !done() {
            assert!(begun.elapsed() < Duration::from_secs(60), "it never comes");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn all_wait(ahead: &Ahead) -> bool {
        let queue = lock(&ahead.shared.queue);
        queue.idle == ahead.readers.len() && !queue.has_work()
    }

    fn sizes_read(ahead: &Ahead) -> Vec<usize> {
        let queue = lock(&ahead.shared.queue);
        let size = |block: &Option<Arc<Block>>| block.as_ref().expect("has data").size() as usize;
        let read = queue.runs.iter().filter_map(|run| match &run.state {
            State::Read(data) => Some(data.iter().map(size).sum()),
            _ => None,
        });
        read.collect()
    }

    #[test]
    fn the_blocks_come_in_order_whatever_their_size() {
        let sizes = (0..600).map(|n| match n {
            200..=260 => RUN_BYTES,
            400.. if n % 7 == 0 => RUN_BYTES / 3,
            _ => n % 50,
        });
        let (chain, blocks) = chain(sizes);
        let reads = Arc::new(AtomicU32::new(0));
        let count = reads.clone();
        chain.on_read(move |block| {
            count.fetch_add(1, Ordering::Relaxed);
            if block.height % 97 == 0 {
                thread::sleep(RUN_TIME);
            }
        });
        let ahead = start(&chain, blocks[0]);
        for block in &blocks {
            ahead.go_on_at(*block);
            let data = ahead.take(block).expect("a reader has it");
            assert_eq!(data.hash(), block.hash);
        }
        assert_eq!(reads.load(Ordering::Relaxed), 600, "each block once");
    }

    /// The readers stop at seven runs of 64 small blocks, or at seven large blocks.
    #[test]
    fn a_slow_scan_holds_little() {
        let (small, blocks) = chain([0; 700]);
        let ahead = start(&small, blocks[0]);
        for block in &blocks[..200] {
            ahead.take(block).expect("a reader has it");
        }
        wait_until(|| all_wait(&ahead));
        let queue = lock(&ahead.shared.queue);
        assert_eq!(queue.count(|state| !matches!(state, State::Unread)), DEPTH);
        assert!(queue.runs.iter().all(|run| run.blocks.len() <= RUN_BLOCKS));
        drop(queue);

        let (large, blocks) = chain((0..100).map(|n| {
            if n < 40 {
                0
            } else {
                RUN_BYTES
            }
        }));
        let ahead = start(&large, blocks[0]);
        for (n, block) in blocks.iter().enumerate() {
            ahead.take(block).expect("a reader has it");
            wait_until(|| all_wait(&ahead));
            let read = sizes_read(&ahead);
            assert!(read.iter().all(|bytes| *bytes < 2 * RUN_BYTES), "after {n}: {read:?}");
            match n {
                0..90 => assert_eq!(read.len(), DEPTH, "the readers keep up after {n}"),
                _ => assert!(read.len() <= DEPTH),
            }
        }
    }

    /// The end waits for the blocks being read, and no more are read.
    #[test]
    fn the_end_waits_for_no_run() {
        // A run ends with the large block, so that none has blocks from before and after the gate.
        let (chain, blocks) = chain((0..400).map(|n| {
            if n == 99 {
                RUN_BYTES
            } else {
                0
            }
        }));
        let (begun, open) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicBool::new(false)));
        let (count, gate) = (begun.clone(), open.clone());
        chain.on_read(move |block| {
            if block.height > 100 {
                count.fetch_add(1, Ordering::SeqCst);
                wait_until(|| gate.load(Ordering::SeqCst));
            }
        });
        let ahead = start(&chain, blocks[0]);
        for block in &blocks[..100] {
            ahead.take(block).expect("a reader has it");
        }
        let readers = u32::try_from(ahead.readers.len()).expect("a few");
        wait_until(|| begun.load(Ordering::SeqCst) == readers);
        let shared = ahead.shared.clone();
        let end = thread::spawn(move || drop(ahead));
        wait_until(|| lock(&shared.queue).closed);
        open.store(true, Ordering::SeqCst);
        end.join().expect("ends");
        assert_eq!(begun.load(Ordering::SeqCst), readers);
    }

    /// The runs that the scan has given up count until their readers are back. Three of the four
    /// readers stay in the first blocks; the last one fills the other places.
    #[test]
    fn a_scan_that_goes_elsewhere_holds_little() {
        let (chain, blocks) = chain([RUN_BYTES; 100]);
        let open = Arc::new(AtomicBool::new(false));
        let gate = open.clone();
        chain.on_read(move |block| {
            wait_until(|| (4..60).contains(&block.height) || gate.load(Ordering::SeqCst));
        });
        let wallet_chain: Arc<dyn WalletChain> = chain.clone();
        let ahead = Ahead::with_readers(&wallet_chain, blocks[0], None, 4).expect("a long scan");
        assert_eq!(ahead.readers.len(), 4);
        let shared = &ahead.shared;
        let counts = || {
            let queue = lock(&shared.queue);
            let reading = queue.count(|state| matches!(state, State::Reading));
            (reading, queue.count(|state| matches!(state, State::Read(_))), queue.stale)
        };
        wait_until(|| counts() == (3, DEPTH - 3, 0));
        assert_eq!(ahead.take(&blocks[9]).map(|block| block.hash()), None);
        assert_eq!(counts(), (0, 0, 3));
        ahead.go_on_at(blocks[10]);
        wait_until(|| counts() == (0, DEPTH - 3, 3));
        assert!(!lock(&shared.queue).has_work());
        open.store(true, Ordering::SeqCst);
        wait_until(|| all_wait(&ahead));
        assert_eq!(lock(&shared.queue).stale, 0);
        for block in &blocks[10..] {
            ahead.go_on_at(*block);
            assert_eq!(ahead.take(block).expect("a reader has it").hash(), block.hash);
        }
    }
}
