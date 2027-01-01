//! `Hdr::derived`: the chain work and `time_max` of a height, against a fresh count over every
//! header, whatever was read or changed before.

use std::sync::Arc;

use dash_consensus::pow::block_proof;
use dash_num::CompactTarget;
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};

use super::super::hdr::slot::Committed;
use super::super::hdr::{segment_name, Hdr, BASE_EVERY};
use super::*;

/// Real targets of a range of difficulties.
const BITS: [u32; 5] = [0x1e0f_fff0, 0x1b04_864c, 0x1a01_0c5f, 0x1965_c0f4, 0x207f_ffff];

/// The header files under test beside the `(bits, time)` of each active header.
struct Pair {
    files: Hdr<OsIo>,
    start: u32,
    headers: Vec<(u32, u32)>,
    /// The work and `time_max` of each height, counted anew after every change.
    fresh: Vec<(Work, u32)>,
    rng: StdRng,
    _dir: tempfile::TempDir,
}

impl Pair {
    fn new(seed: u64, start: u32, n: u32, anchor: Option<(Work, u32)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files = Hdr::empty(Arc::new(OsIo::default()), dir.path().to_path_buf(), 500);
        let mut p = Pair {
            files,
            start,
            headers: Vec::new(),
            fresh: Vec::new(),
            rng: StdRng::seed_from_u64(seed),
            _dir: dir,
        };
        p.append(n);
        p.files.anchor = anchor;
        p.count();
        p
    }

    /// `n` headers with random targets and times that go back and forth.
    fn run(&mut self, n: u32) -> (Vec<(u32, u32)>, Vec<RawHeader>) {
        let new: Vec<(u32, u32)> = (0..n)
            .map(|_| {
                (BITS[self.rng.random_range(0..BITS.len())], self.rng.random_range(1_000..9_000))
            })
            .collect();
        let raw = new
            .iter()
            .map(|(bits, time)| {
                let mut h = [0; 80];
                h[68..72].copy_from_slice(&time.to_le_bytes());
                h[72..76].copy_from_slice(&bits.to_le_bytes());
                (self.rng.random(), h)
            })
            .collect();
        (new, raw)
    }

    fn append(&mut self, n: u32) {
        let (new, raw) = self.run(n);
        self.files.append(self.start + self.headers.len() as u32, &raw).unwrap();
        self.headers.extend(new);
        self.count();
    }

    fn prepend(&mut self, n: u32) {
        let (mut new, raw) = self.run(n);
        self.start -= n;
        self.files.prepend(self.start, &raw).unwrap();
        new.append(&mut self.headers);
        self.headers = new;
        self.count();
    }

    /// Cuts the active chain down to `tip`.
    fn lower(&mut self, tip: u32) {
        self.files.lower(Some(tip)).unwrap();
        self.headers.truncate((tip - self.start) as usize + 1);
        self.count();
    }

    fn count(&mut self) {
        let proofs = BITS.map(|bits| (bits, block_proof(CompactTarget::new(bits))));
        let proof = |of: u32| proofs.iter().find(|(bits, _)| *bits == of).unwrap().1;
        let ((bits, time), above) = self.headers.split_first().unwrap();
        let mut sum = self.files.anchor.unwrap_or((proof(*bits), *time));
        self.fresh = vec![sum];
        for (bits, time) in above {
            sum = (sum.0 + proof(*bits), sum.1.max(*time));
            self.fresh.push(sum);
        }
    }

    fn tip(&self) -> u32 {
        self.start + self.headers.len() as u32 - 1
    }

    fn random_height(&mut self) -> u32 {
        self.rng.random_range(self.start..=self.tip())
    }

    fn check(&mut self, h: u32) {
        let want = self.fresh[(h - self.start) as usize];
        assert_eq!(self.files.derived(h).unwrap(), want, "height {h} of {}", self.start);
    }

    /// Reads upward, as an open does, or at random heights.
    fn read(&mut self) {
        let from = self.random_height();
        if self.rng.random() {
            for h in from..=self.tip().min(from + 40) {
                self.check(h);
            }
        } else {
            for _ in 0..8 {
                let h = self.random_height();
                self.check(h);
            }
        }
    }
}

/// Genesis, a base height, its neighbours, and a checkpoint with and without its known work.
fn pairs() -> impl Iterator<Item = Pair> {
    let known = Some((Work::from_u64(1 << 60), 8_000));
    let starts = [0, BASE_EVERY - 1, BASE_EVERY, BASE_EVERY + 1, 50_000 - 24];
    let all = starts.into_iter().flat_map(move |start| [(start, None), (start, known)]);
    all.zip(1..).map(|((start, anchor), seed)| Pair::new(seed, start, 1_500, anchor))
}

#[test]
fn the_work_at_every_height_is_a_fresh_count_in_any_order_of_reads() {
    for mut p in pairs() {
        for h in p.start..=p.tip() {
            p.check(h);
        }
        for h in (p.start..=p.tip()).rev().step_by(7) {
            p.check(h);
        }
        for _ in 0..20 {
            p.read();
        }
    }
}

#[test]
fn the_work_after_a_reorg_a_cut_tip_or_a_prepend_is_a_fresh_count() {
    for mut p in pairs() {
        for _ in 0..60 {
            p.read();
            // The last read is above, at or below what the next change touches.
            let last = p.random_height();
            p.check(last);
            let kind = p.rng.random_range(0..4);
            match kind {
                0 => p.append(30),
                1 if p.files.anchor.is_none() && p.start >= 10 => {
                    p.prepend(10);
                    p.check(last);
                }
                _ => {
                    let to = [last, last.saturating_sub(1), last + 1, p.random_height()]
                        [p.rng.random_range(0..4)]
                    .clamp(p.start, p.tip());
                    p.lower(to);
                    let same_height = last.saturating_sub(to);
                    if kind == 2 {
                        p.append(same_height + 3);
                        p.check(last);
                    }
                }
            }
            if p.headers.len() < 1_200 {
                p.append(400);
            }
            let tip = p.tip();
            p.check(tip);
        }
    }
}

#[test]
fn a_store_emptied_and_filled_again_counts_from_its_new_start() {
    let mut p = Pair::new(1, 100, 50, None);
    p.check(149);
    p.files.lower(None).unwrap();
    p.headers.clear();
    p.start = 120;
    p.append(50);
    p.check(149);
    p.check(169);
}

#[test]
fn a_read_that_failed_leaves_the_sums_right() {
    for mut p in pairs() {
        // The first segments are on disk only: two stay in memory.
        let (at, h) = (p.start + 10, p.start + 40);
        p.check(at);
        let file = p._dir.path().join(segment_name(h / 500));
        let bytes = std::fs::read(&file).unwrap();
        std::fs::write(&file, []).unwrap();
        assert!(p.files.derived(h).is_err());
        std::fs::write(&file, bytes).unwrap();
        for h in [h, at, h + 1, p.tip()] {
            p.check(h);
        }
    }
}

#[test]
fn a_store_opened_over_a_longer_file_counts_from_what_it_opened() {
    for mut p in pairs() {
        p.check(p.tip());
        let tip = p.tip() - 7;
        let snapshot = p.files.snapshot().unwrap();
        snapshot.sync().unwrap();
        let tip_hash = p.files.hash_at(tip).unwrap();
        let committed = Committed::Range {
            start: p.start,
            tip,
            tip_hash,
            linked: false,
        };
        let segments: Vec<u32> = (p.start / 500..=p.tip() / 500).collect();
        let (dir, anchor) = (p._dir.path().to_path_buf(), p.files.anchor);
        p.files = Hdr::open(Arc::new(OsIo::default()), dir, 500, committed, &segments).unwrap();
        p.files.truncate(&segments).unwrap();
        p.files.anchor = anchor;
        p.headers.truncate((tip - p.start) as usize + 1);
        p.count();
        p.check(tip);
        p.append(30);
        for h in tip - 20..=p.tip() {
            p.check(h);
        }
    }
}

#[test]
fn an_anchor_learned_after_reads_counts_from_then_on() {
    for mut p in pairs().filter(|p| p.files.anchor.is_none()) {
        let h = p.start + 700;
        p.check(h);
        p.files.anchor = Some((Work::from_u64(1 << 60), 8_000));
        p.count();
        for h in [h, h + 1, p.start, p.tip()] {
            p.check(h);
        }
    }
}

#[test]
fn a_read_above_the_tip_is_not_remembered() {
    for mut p in pairs() {
        let tip = p.start + 1_100;
        p.lower(tip);
        p.files.derived(tip + 5).unwrap();
        p.append(20);
        for h in [tip + 5, tip + 6, tip, p.tip()] {
            p.check(h);
        }
    }
}

on_both!(the_store_counts_the_work_of_the_branch_it_moved_to, |mk| {
    let s = mk();
    let proof = |bits: u32| block_proof(CompactTarget::new(bits));
    let old = linked(0, 2_100, 0, [0; 32]);
    let mut new = linked(1_500, 700, 1, hash(1_499, 0));
    for (_, header) in &mut new {
        header[72..76].copy_from_slice(&BITS[1].to_le_bytes());
    }
    s.put_headers(0, &old).unwrap();
    for branch in [None, Some(&new)] {
        if let Some(headers) = branch {
            s.put_headers(1_500, headers).unwrap();
        }
        let mut sum = Work::from_u64(0);
        let mut rows = s.from_height(0).unwrap();
        rows.retain(|r| s.active_height_of(r.hash.as_bytes()).unwrap().is_some());
        rows.sort_unstable_by_key(|r| r.height);
        assert_eq!(
            rows.len(),
            if branch.is_some() {
                2_200
            } else {
                2_100
            }
        );
        for r in rows {
            let moved = branch.is_some() && r.height >= 1_500;
            sum += proof(if moved {
                BITS[1]
            } else {
                0x207f_ffff
            });
            assert_eq!(r.chain_work, sum, "height {}", r.height);
        }
    }
});
