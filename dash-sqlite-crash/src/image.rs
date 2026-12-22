//! Power-loss images from a recorded log (SB10 plan §6), and the prefix check.
//!
//! A crash after the first `at` events leaves, for each file, its bytes as of its last sync before
//! `at`, plus any of the later operations: each write in 512-byte sector pieces, where a sector
//! keeps a temporal prefix of the pieces written to it (ST3a's `FaultyFlatFiles` adversary), and
//! each truncate kept or lost. No image has a `-shm` file.
//!
//! The directory is a journal of its own: it keeps the creations, renames and deletes up to its
//! last sync, and a temporal prefix of the later ones, whatever the files keep. So a name may
//! lead to a file whose bytes were lost, and synced bytes may have no name.
//!
//! The model assumes powersafe overwrite (SQLite's default `SQLITE_POWERSAFE_OVERWRITE=1`): a
//! crash during a write to a sector leaves the sector's other bytes as they were, so a write
//! never damages data outside the bytes it writes.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::hash::{Hash, Hasher};

use crate::vfs::Event;

pub const SECTOR: u64 = 512;

/// Files by name in the database's directory.
pub type Files = BTreeMap<String, Vec<u8>>;

/// Files by number, in the order they were created: a name moves from one to another.
type Names = BTreeMap<String, usize>;

/// An operation after the last sync of its file, or of the directory, which a crash may keep or
/// lose.
enum Pending {
    /// The part of write event `event` that falls in sector `sector`; the `ord`-th piece written
    /// to that sector since the sync.
    Piece {
        event: usize,
        file: usize,
        sector: u64,
        offset: u64,
        data: Vec<u8>,
        ord: usize,
    },
    Truncate {
        event: usize,
        file: usize,
        size: u64,
    },
    /// A creation, rename or delete.
    Name {
        event: usize,
        change: NameChange,
    },
}

enum NameChange {
    Create(String, usize),
    Rename(String, String),
    Delete(String),
}

impl NameChange {
    fn apply(&self, names: &mut Names) {
        match self {
            Self::Create(name, file) => {
                names.insert(name.clone(), *file);
            }
            Self::Rename(from, to) => {
                let file = names.remove(from).expect("renames a file of the directory");
                names.insert(to.clone(), file);
            }
            Self::Delete(name) => {
                names.remove(name);
            }
        }
    }
}

/// What a crash keeps: per sector, how many of its pieces (a temporal prefix); per truncate,
/// whether it happened; of the directory's changes, how many (a temporal prefix).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Choice {
    pieces: Vec<usize>,
    toggles: Vec<bool>,
    names: usize,
}

/// A crash point: the durable files and what is pending.
pub struct Point {
    durable: Vec<Vec<u8>>,
    names: Names,
    pending: Vec<Pending>,
    /// Pieces per sector key, in key order.
    sectors: Vec<usize>,
    sector_index: HashMap<(usize, u64), usize>,
    toggles: usize,
    /// The number of pending [`NameChange`]s.
    name_changes: usize,
}

fn write(bytes: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let end = offset as usize + data.len();
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[offset as usize..end].copy_from_slice(data);
}

/// The file each event of `log` is about (0 for one about none), and the number of files.
fn files_of(base: &Files, log: &[Event]) -> (Vec<usize>, usize) {
    let mut names: Names = base.keys().cloned().zip(0..).collect();
    let mut files = names.len();
    let of = log
        .iter()
        .map(|event| match event {
            Event::Write {
                file,
                ..
            }
            | Event::Truncate {
                file,
                ..
            }
            | Event::Sync {
                file,
            } => *names.get(file).unwrap_or_else(|| panic!("{file} is not in the directory")),
            Event::Create {
                ..
            } => {
                files += 1;
                name_change(event, files - 1).expect("a creation").apply(&mut names);
                files - 1
            }
            _ => {
                if let Some(change) = name_change(event, 0) {
                    change.apply(&mut names);
                }
                0
            }
        })
        .collect();
    (of, files)
}

fn name_change(event: &Event, file: usize) -> Option<NameChange> {
    match event {
        Event::Create {
            file: name,
        } => Some(NameChange::Create(name.clone(), file)),
        Event::Rename {
            from,
            to,
        } => Some(NameChange::Rename(from.clone(), to.clone())),
        Event::Delete {
            file: name,
        } => Some(NameChange::Delete(name.clone())),
        _ => None,
    }
}

impl Point {
    /// The crash after the first `at` events of `log`, recorded from `base`.
    pub fn new(base: &Files, log: &[Event], at: usize) -> Self {
        let log = &log[..at];
        let (file_of, files) = files_of(base, log);
        let mut last_sync = HashMap::new();
        let mut last_dir_sync = 0;
        for (i, event) in log.iter().enumerate() {
            match event {
                Event::Sync {
                    ..
                } => {
                    last_sync.insert(file_of[i], i);
                }
                Event::SyncDir => last_dir_sync = i,
                _ => {}
            }
        }
        let mut point = Self {
            durable: base
                .values()
                .cloned()
                .chain(std::iter::repeat(Vec::new()))
                .take(files)
                .collect(),
            names: base.keys().cloned().zip(0..).collect(),
            pending: Vec::new(),
            sectors: Vec::new(),
            sector_index: HashMap::new(),
            toggles: 0,
            name_changes: 0,
        };
        for (i, event) in log.iter().enumerate() {
            let file = file_of[i];
            let synced = last_sync.get(&file).is_some_and(|&s| i < s);
            match event {
                Event::Write {
                    offset,
                    data,
                    ..
                } if synced => write(&mut point.durable[file], *offset, data),
                Event::Write {
                    offset,
                    data,
                    ..
                } => point.push_pieces(i, file, *offset, data),
                Event::Truncate {
                    size,
                    ..
                } if synced => point.durable[file].resize(*size as usize, 0),
                Event::Truncate {
                    size,
                    ..
                } => {
                    point.toggles += 1;
                    point.pending.push(Pending::Truncate {
                        event: i,
                        file,
                        size: *size,
                    });
                }
                _ => match name_change(event, file) {
                    Some(change) if i < last_dir_sync => change.apply(&mut point.names),
                    Some(change) => {
                        point.name_changes += 1;
                        point.pending.push(Pending::Name {
                            event: i,
                            change,
                        });
                    }
                    None => {}
                },
            }
        }
        point
    }

    fn push_pieces(&mut self, event: usize, file: usize, offset: u64, data: &[u8]) {
        let mut at = offset;
        let end = offset + data.len() as u64;
        while at < end {
            let sector = at / SECTOR;
            let piece_end = end.min((sector + 1) * SECTOR);
            let key = *self.sector_index.entry((file, sector)).or_insert_with(|| {
                self.sectors.push(0);
                self.sectors.len() - 1
            });
            let ord = self.sectors[key];
            self.sectors[key] += 1;
            self.pending.push(Pending::Piece {
                event,
                file,
                sector,
                offset: at,
                data: data[(at - offset) as usize..(piece_end - offset) as usize].to_vec(),
                ord,
            });
            at = piece_end;
        }
    }

    /// The number of distinct choices, saturating.
    pub fn choices(&self) -> u64 {
        let pieces = self.sectors.iter().fold(1u64, |n, &k| n.saturating_mul(k as u64 + 1));
        pieces
            .saturating_mul(1u64.checked_shl(self.toggles as u32).unwrap_or(u64::MAX))
            .saturating_mul(self.name_changes as u64 + 1)
    }

    /// Every choice, in a fixed order.
    pub fn all(&self) -> Vec<Choice> {
        let mut out = vec![Choice {
            pieces: Vec::new(),
            toggles: Vec::new(),
            names: 0,
        }];
        for &n in &self.sectors {
            out = out
                .into_iter()
                .flat_map(|c| {
                    (0..=n).map(move |k| {
                        let mut c = c.clone();
                        c.pieces.push(k);
                        c
                    })
                })
                .collect();
        }
        for _ in 0..self.toggles {
            out = out
                .into_iter()
                .flat_map(|c| {
                    [false, true].map(|t| {
                        let mut c = c.clone();
                        c.toggles.push(t);
                        c
                    })
                })
                .collect();
        }
        out.into_iter()
            .flat_map(|c| {
                (0..=self.name_changes).map(move |names| Choice {
                    names,
                    ..c.clone()
                })
            })
            .collect()
    }

    /// The choice that keeps the pending operations for which `keep(event, sector)` holds, cut
    /// to a temporal prefix per sector and for the directory. `sector` is `None` for all but a
    /// write.
    pub fn choice_where(&self, mut keep: impl FnMut(usize, Option<u64>) -> bool) -> Choice {
        let mut pieces = vec![0; self.sectors.len()];
        let mut broken = vec![false; self.sectors.len()];
        let mut toggles = Vec::new();
        let (mut names, mut names_broken) = (0, false);
        for p in &self.pending {
            match p {
                Pending::Piece {
                    event,
                    file,
                    sector,
                    ..
                } => {
                    let key = self.sector_index[&(*file, *sector)];
                    if !broken[key] && keep(*event, Some(*sector)) {
                        pieces[key] += 1;
                    } else {
                        broken[key] = true;
                    }
                }
                Pending::Truncate {
                    event,
                    ..
                } => toggles.push(keep(*event, None)),
                Pending::Name {
                    event,
                    ..
                } => {
                    if !names_broken && keep(*event, None) {
                        names += 1;
                    } else {
                        names_broken = true;
                    }
                }
            }
        }
        Choice {
            pieces,
            toggles,
            names,
        }
    }

    /// The temporal prefixes (the first `m` pending operations, for `m` evenly spread up to all),
    /// then `random` choices drawn from `seed`. With pending changes of the directory, also each
    /// prefix of them with every byte kept and with none.
    pub fn sampled(&self, prefixes: usize, random: usize, seed: u64) -> Vec<Choice> {
        let n = self.pending.len();
        let mut out: Vec<Choice> = (0..=prefixes.min(n))
            .map(|i| {
                let m = if prefixes >= n {
                    i
                } else {
                    i * n / prefixes
                };
                let mut seen = 0;
                self.choice_where(|_, _| {
                    seen += 1;
                    seen <= m
                })
            })
            .collect();
        let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for _ in 0..random {
            out.push(Choice {
                pieces: self.sectors.iter().map(|&k| (next() % (k as u64 + 1)) as usize).collect(),
                toggles: (0..self.toggles).map(|_| next() % 2 == 0).collect(),
                names: match self.name_changes {
                    0 => 0,
                    n => (next() % (n as u64 + 1)) as usize,
                },
            });
        }
        if self.name_changes > 0 {
            for kept in [true, false] {
                let bytes = self.choice_where(|_, _| kept);
                out.extend((0..=self.name_changes).map(|names| Choice {
                    names,
                    ..bytes.clone()
                }));
            }
        }
        out
    }

    /// The files a crash with `choice` leaves.
    pub fn image(&self, choice: &Choice) -> Files {
        let mut files = self.durable.clone();
        let mut names = self.names.clone();
        let mut toggle = choice.toggles.iter();
        let mut names_kept = 0;
        for p in &self.pending {
            match p {
                Pending::Piece {
                    file,
                    sector,
                    offset,
                    data,
                    ord,
                    ..
                } => {
                    if *ord < choice.pieces[self.sector_index[&(*file, *sector)]] {
                        write(&mut files[*file], *offset, data);
                    }
                }
                Pending::Truncate {
                    file,
                    size,
                    ..
                } => {
                    if *toggle.next().expect("a toggle per truncate") {
                        files[*file].resize(*size as usize, 0);
                    }
                }
                Pending::Name {
                    change,
                    ..
                } => {
                    if names_kept < choice.names {
                        change.apply(&mut names);
                        names_kept += 1;
                    }
                }
            }
        }
        names.into_iter().map(|(name, file)| (name, std::mem::take(&mut files[file]))).collect()
    }
}

/// A number that tells images apart.
pub fn fingerprint(files: &Files) -> u64 {
    let mut h = DefaultHasher::new();
    files.hash(&mut h);
    h.finish()
}

/// The commit whose state `got` is: one at or after `required` (every commit acknowledged durable
/// before the crash). `states[j]` is the state after the first `j` commits. When states repeat
/// (a commit that changes nothing, or one that undoes another), the latest match is taken: the
/// content is all a crash can be judged by.
pub fn prefix_of<K: Ord + Debug, V: PartialEq + Debug>(
    states: &[BTreeMap<K, V>],
    required: usize,
    got: &BTreeMap<K, V>,
) -> Result<usize, String> {
    match states.iter().rposition(|s| s == got) {
        Some(j) if j >= required => Ok(j),
        Some(j) => {
            Err(format!("recovered the state after {j} commits, but {required} were durable"))
        }
        None => {
            let close = states
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.iter().filter(|e| !got.contains_key(e.0)).count())
                .map_or(0, |(j, _)| j);
            Err(format!(
                "recovered a state that is no commit prefix (nearest: {close} commits): {got:?}"
            ))
        }
    }
}

/// The commit a crash after the first `at` events must keep: the last one acknowledged durable.
pub fn required(log: &[Event], at: usize) -> usize {
    log[..at]
        .iter()
        .filter_map(|e| match e {
            Event::Acked {
                commit,
                durable: true,
            } => Some(*commit),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Files, Point};
    use crate::vfs::Event;

    fn create(file: &str) -> Event {
        Event::Create {
            file: file.to_owned(),
        }
    }

    fn write(file: &str, data: &[u8]) -> Event {
        Event::Write {
            file: file.to_owned(),
            offset: 0,
            data: data.to_vec(),
        }
    }

    fn sync(file: &str) -> Event {
        Event::Sync {
            file: file.to_owned(),
        }
    }

    fn rename(from: &str, to: &str) -> Event {
        Event::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    fn files(files: &[(&str, &[u8])]) -> Files {
        files.iter().map(|(name, bytes)| ((*name).to_owned(), bytes.to_vec())).collect()
    }

    fn images(base: &Files, log: &[Event]) -> BTreeSet<Files> {
        let point = Point::new(base, log, log.len());
        let all = point.all();
        assert_eq!(all.len() as u64, point.choices());
        all.iter().map(|c| point.image(c)).collect()
    }

    /// The bytes and the name of a new file are durable by syncs of their own.
    #[test]
    fn a_new_file_needs_two_syncs() {
        let base = Files::new();
        let mut log = vec![create("a"), write("a", b"x")];
        let (none, empty, full) = (files(&[]), files(&[("a", b"")]), files(&[("a", b"x")]));
        assert_eq!(images(&base, &log), BTreeSet::from([none.clone(), empty, full.clone()]));
        log.push(sync("a"));
        assert_eq!(images(&base, &log), BTreeSet::from([none, full.clone()]));
        log.push(Event::SyncDir);
        assert_eq!(images(&base, &log), BTreeSet::from([full]));
    }

    /// A rename that is not synced may be lost, and may be kept without the file's bytes.
    #[test]
    fn a_rename_moves_a_file_over_another() {
        let base = files(&[("a", b"old")]);
        let mut log = vec![create("b"), write("b", b"new"), Event::SyncDir, rename("b", "a")];
        let lost = files(&[("a", b"")]);
        let (kept, new) = (files(&[("a", b"old"), ("b", b"new")]), files(&[("a", b"new")]));
        let torn = files(&[("a", b"old"), ("b", b"")]);
        assert_eq!(images(&base, &log), BTreeSet::from([kept.clone(), torn, new.clone(), lost]));
        log.insert(2, sync("b"));
        assert_eq!(images(&base, &log), BTreeSet::from([kept, new.clone()]));
        log.push(Event::SyncDir);
        assert_eq!(images(&base, &log), BTreeSet::from([new]));
    }

    /// The directory keeps a prefix: a later delete never without an earlier creation.
    #[test]
    fn the_directory_keeps_a_prefix() {
        let base = files(&[("a", b"1")]);
        let log = [
            create("b"),
            Event::Delete {
                file: "a".to_owned(),
            },
        ];
        assert_eq!(
            images(&base, &log),
            BTreeSet::from([base.clone(), files(&[("a", b"1"), ("b", b"")]), files(&[("b", b"")])])
        );
    }
}
