//! Automatic backups of legacy wallets (`-createwalletbackups`, `-maxwalletbackups`,
//! `AutoBackupWallet`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use dash_clock::format_iso8601_date_time;

use crate::db::UNFINISHED_BACKUP;

const LOCKED: &str = "Wallet is locked, can't replenish keypool! Automatic backups and mixing are \
                      disabled, please unlock your wallet to replenish keypool.";

const NOT_SUPPORTED: &str = "Automatic wallet backups are not supported!\n";
const EXISTS: &str = "Failed to create backup, file already exists! This could happen if you \
                      restarted wallet in less than 60 seconds. You can continue if you are ok \
                      with this.";

/// After this long nobody writes to an unfinished backup any more.
const CUT_OFF: Duration = Duration::from_secs(60 * 60);

/// The most `-createwalletbackups` can ask for.
const MAX_RECENT: i64 = 20;

/// The process's backup settings and state, for all its wallets (`nWalletBackups`), and where the
/// backups go.
#[derive(Debug)]
pub struct AutoBackups {
    dir: Result<PathBuf, String>,
    /// Without the limit of 10.
    setting: i32,
    max: usize,
    state: AtomicI32,
}

/// Off, as with `-createwalletbackups=0`.
impl Default for AutoBackups {
    fn default() -> Self {
        AutoBackups::new(0, 0, Ok(PathBuf::new()))
    }
}

/// The open wallet a backup is made of.
#[derive(Debug)]
pub struct Source<'a> {
    pub name: &'a str,
    pub descriptors: bool,
    pub blank: bool,
    /// `IsLocked(true)`: locked for mixing too.
    pub locked: bool,
}

/// What `AutoBackupWallet` returns and fills in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub done: bool,
    /// Loading or creating the wallet fails with it.
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

/// The name of a wallet's backups without the time.
fn stem(name: &str) -> &str {
    match name {
        "" => "wallet.dat",
        name => name,
    }
}

/// The time in a backup's name, to the minute.
// Core: v24.1.0-rc.3 wallet/wallet.cpp:4061
fn stamp(time: i64) -> String {
    format_iso8601_date_time(time)[..16].replace(['T', ':'], "-")
}

/// Reads [`stamp`] back. `None` for any other text, and for a year Core does not read.
// Core: v24.1.0-rc.3 wallet/wallet.cpp:4069
fn parse_stamp(text: &str) -> Option<i64> {
    if text.len() != "YYYY-MM-DD-HH-MM".len() {
        return None;
    }
    let numbers: Vec<i64> = text.split('-').map(str::parse).collect::<Result<_, _>>().ok()?;
    let &[year, month, day, hour, minute] = &numbers[..] else {
        return None;
    };
    if !(1970..=2200).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    // Years from March on, so that a leap day is a year's last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = year / 4 - year / 100 + year / 400;
    let days = year * 365 + leap_days + (month * 153 + 2) / 5 + day - 1 - 719_468;
    let time = ((days * 24 + hour) * 60 + minute) * 60;
    // A day or an hour that does not exist comes back as another one.
    (stamp(time) == text).then_some(time)
}

/// The time of `file` if it has the name of a backup of that wallet.
fn backup_time(file: &str, stem: &str) -> Option<i64> {
    parse_stamp(file.strip_prefix(stem)?.strip_prefix('.')?)
}

/// `GetBackupsToDelete`: what goes when the backup of `now` is written. The `keep` newest stay,
/// and of those older by one to two hours, two to four, four to eight and so on, the oldest of
/// each, nearest first, up to `max` in all. One of a later time, which only a clock that went back
/// leaves, stays and does not count.
// Core: v24.1.0-rc.3 wallet/wallet.cpp:4024
fn to_delete(
    mut backups: Vec<(i64, PathBuf)>,
    now: i64,
    keep: usize,
    max: usize,
) -> impl Iterator<Item = PathBuf> {
    let keep = keep.min(max);
    if keep == 0 {
        backups.clear();
    }
    backups.retain(|(time, _)| *time <= now);
    backups.sort_by(|a, b| b.cmp(a));
    let newest = backups.first().map_or(now, |(time, _)| *time);
    let old = backups.split_off(keep.min(backups.len()));
    let mut oldest = BTreeMap::new();
    for (i, (time, _)) in old.iter().enumerate() {
        if let Some(range) = ((newest - time) / 3600).checked_ilog2() {
            oldest.insert(range, i);
        }
    }
    let kept: BTreeSet<usize> = oldest.into_values().take(max - keep).collect();
    old.into_iter().enumerate().filter(move |(i, _)| !kept.contains(i)).map(|(_, (_, path))| path)
}

/// Whether `file` has the name of such a backup while it is being made.
fn is_unfinished(file: &str, stem: &str) -> bool {
    let named = file.strip_suffix(UNFINISHED_BACKUP).and_then(|file| file.rsplit_once('.'));
    named.is_some_and(|(file, id)| {
        id.len() == 16
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && backup_time(file, stem).is_some()
    })
}

/// Makes `dir`. The names of new directories are durable where the system can do that.
fn make_dirs(dir: &Path) -> io::Result<()> {
    let missing = dir.ancestors().take_while(|dir| !dir.exists()).count();
    fs::create_dir_all(dir)?;
    for parent in dir.ancestors().skip(1).take(missing) {
        let _ = fs::File::open(parent).and_then(|parent| parent.sync_all());
    }
    Ok(())
}

/// Also by a link to nothing, which a copy would follow.
fn is_taken(file: &Path) -> bool {
    fs::symlink_metadata(file).is_ok()
}

fn warning(text: String, log: &impl Fn(&str)) -> Outcome {
    log(&format!("{text}\n"));
    Outcome {
        warnings: vec![text],
        ..Outcome::default()
    }
}

impl AutoBackups {
    /// `InitAutoBackup`: `recent` is `-createwalletbackups`, `max` is `-maxwalletbackups`, `dir` is
    /// `-walletbackupsdir`, whose error counts once a backup is made.
    // Core: v24.1.0-rc.3 wallet/wallet.cpp:4093
    pub fn new(recent: i64, max: i64, dir: Result<PathBuf, String>) -> AutoBackups {
        let max = max.clamp(0, i32::MAX.into());
        let setting = recent.clamp(0, MAX_RECENT).min(max) as i32;
        AutoBackups {
            dir,
            setting,
            max: max as usize,
            state: AtomicI32::new(setting),
        }
    }

    /// How many of the newest backups to keep; 0 for off, -1 after a failure, and -2 when the last
    /// wallet was locked, so that its key pool was not filled.
    pub fn state(&self) -> i32 {
        self.state.load(Ordering::Relaxed)
    }

    /// Turns them on again when a locked wallet has turned them off, once an unlocked one has
    /// filled its key pool. The limit of 10 is for the start only.
    // Core: wallet/wallet.cpp:4257
    pub fn key_pool_filled(&self) {
        let _ = self.state.compare_exchange(-2, self.setting, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// `AutoBackupWallet` of an open wallet. `backup` writes it to a file and notes how many keys
    /// are left; `log` takes the wallet's log lines. A directory that cannot be made is an error
    /// here, where Core lets the exception pass.
    // Core: wallet/wallet.cpp:3759
    pub fn create(
        &self,
        source: &Source<'_>,
        now: i64,
        backup: impl FnOnce(&Path) -> Result<(), String>,
        log: impl Fn(&str),
    ) -> Outcome {
        let refused = if source.descriptors {
            Some(NOT_SUPPORTED)
        } else if source.blank {
            Some("Wallet is blank, won't create new backup for it!\n")
        } else {
            None
        };
        let (file, keep) = match self.place(refused, source.name, now, &log) {
            Ok(place) => place,
            Err(outcome) => return outcome,
        };
        if backup(&file).is_err() {
            return self.failed(format!("Failed to create backup {}!", file.display()), &log);
        }
        if source.locked {
            // A failure of another wallet's backup stays.
            let (on, off) = (keep as i32, -2);
            let _ = self.state.compare_exchange(on, off, Ordering::Relaxed, Ordering::Relaxed);
            return warning(LOCKED.into(), &log);
        }
        self.remove_old(source.name, now, keep, &log)
    }

    /// `AutoBackupWallet` of the file `wallet`, before the wallet `name` is read from it. `copy`
    /// writes a copy of it. One that is there already stays: it is of the same minute.
    // Core: wallet/wallet.cpp:3248, :3842-3863
    pub fn before_load(
        &self,
        name: &str,
        descriptors: bool,
        wallet: &Path,
        now: i64,
        copy: impl FnOnce(&Path) -> Result<(), String>,
        log: impl Fn(&str),
    ) -> Outcome {
        let refused = descriptors.then_some(NOT_SUPPORTED);
        let (file, keep) = match self.place(refused, name, now, &log) {
            Ok(place) => place,
            Err(outcome) => return outcome,
        };
        if is_taken(&file) {
            return warning(EXISTS.into(), &log);
        }
        if let Err(e) = copy(&file) {
            return self.failed(format!("Failed to create backup, error: {e}"), &log);
        }
        log(&format!("Creating backup of {} -> {}\n", wallet.display(), file.display()));
        self.remove_old(name, now, keep, &log)
    }

    /// The file of the next backup and how many to keep, or what comes of making none.
    fn place(
        &self,
        refused: Option<&str>,
        name: &str,
        now: i64,
        log: &impl Fn(&str),
    ) -> Result<(PathBuf, usize), Outcome> {
        let keep = usize::try_from(self.state()).unwrap_or(0);
        let off = (keep == 0).then_some("Automatic wallet backups are disabled!\n");
        if let Some(line) = refused.or(off) {
            log(line);
            return Err(Outcome::default());
        }
        let dir = self.dir(log).map_err(|error| {
            log(&format!("{error}\n"));
            self.state.store(-1, Ordering::Relaxed);
            Outcome {
                error: Some(error),
                ..Outcome::default()
            }
        })?;
        Ok((dir.join(format!("{}.{}", stem(name), stamp(now))), keep))
    }

    /// The directory, made when it is not there.
    fn dir(&self, log: &impl Fn(&str)) -> Result<&Path, String> {
        let dir = self.dir.as_ref().map_err(String::clone)?;
        let name = dir.display();
        if dir.exists() {
            let error = || format!("{name} is not a valid backup folder!");
            return dir.is_dir().then_some(&**dir).ok_or_else(error);
        }
        log(&format!("Creating backup folder {name}\n"));
        match make_dirs(dir) {
            Ok(()) => Ok(dir),
            Err(_) => Err(format!("Wasn't able to create wallet backup folder {name}!")),
        }
    }

    fn failed(&self, text: String, log: &impl Fn(&str)) -> Outcome {
        self.state.store(-1, Ordering::Relaxed);
        warning(text, log)
    }

    fn remove_old(&self, name: &str, now: i64, keep: usize, log: &impl Fn(&str)) -> Outcome {
        match self.try_remove_old(stem(name), now, keep, log) {
            Ok(()) => Outcome {
                done: true,
                ..Outcome::default()
            },
            Err(e) => warning(format!("Failed to delete backup, error: {e}"), log),
        }
    }

    /// Removes the wallet's backups [`to_delete`] names and those a crash cut off. A file with
    /// another name stays.
    fn try_remove_old(
        &self,
        stem: &str,
        now: i64,
        keep: usize,
        log: &impl Fn(&str),
    ) -> io::Result<()> {
        let mut backups = Vec::new();
        for entry in fs::read_dir(self.dir.as_ref().map_err(|e| io::Error::other(&**e))?)? {
            let entry = entry?;
            let (name, path) = (entry.file_name(), entry.path());
            let name = name.to_str().unwrap_or_default();
            if !path.is_file() {
                continue;
            }
            if let Some(time) = backup_time(name, stem) {
                backups.push((time, path));
            } else if is_unfinished(name, stem)
                && path.metadata()?.modified()?.elapsed().is_ok_and(|age| age > CUT_OFF)
            {
                fs::remove_file(path)?;
            }
        }
        for path in to_delete(backups, now, keep, self.max) {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            log(&format!("Old backup deleted: {}\n", path.display()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::{Duration, SystemTime};

    use super::*;

    const NOW: i64 = 1_700_000_000;
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const MAIN: Source<'_> = Source {
        name: "",
        descriptors: false,
        blank: false,
        locked: false,
    };

    /// A backup of `source` at `now`, by a wallet that writes a file or fails, and the log.
    fn create(backups: &AutoBackups, source: &Source<'_>, now: i64, ok: bool) -> (Outcome, String) {
        let lines = RefCell::new(String::new());
        let write = |file: &Path| match ok {
            true => fs::write(file, "wallet").map_err(|e| e.to_string()),
            false => Err("no".to_owned()),
        };
        let outcome = backups.create(source, now, write, |line| lines.borrow_mut().push_str(line));
        let dir = backups.dir.as_ref().map_or("-".into(), |dir| dir.display().to_string());
        let lines = lines.into_inner().replace(&dir, "DIR").replace('\\', "/");
        (outcome, lines)
    }

    fn files(backups: &AutoBackups) -> Vec<String> {
        let entries = fs::read_dir(backups.dir.as_ref().expect("a path")).expect("a directory");
        let mut names: Vec<_> =
            entries.map(|e| e.expect("read").file_name().into_string().expect("UTF-8")).collect();
        names.sort();
        names
    }

    fn done() -> Outcome {
        Outcome {
            done: true,
            ..Outcome::default()
        }
    }

    #[test]
    fn a_backup_is_named_by_wallet_and_minute() {
        let root = tempfile::tempdir().expect("a directory");
        let backups = AutoBackups::new(99, 30, Ok(root.path().join("a/backups")));
        assert_eq!(backups.state(), 20);
        assert_eq!(
            create(&backups, &MAIN, NOW, true),
            (done(), "Creating backup folder DIR\n".into())
        );
        let named = Source {
            name: "w.1",
            ..MAIN
        };
        assert_eq!(create(&backups, &named, NOW + 60, true), (done(), String::new()));
        assert_eq!(files(&backups), ["w.1.2023-11-14-22-14", "wallet.dat.2023-11-14-22-13"]);
    }

    /// `init_auto_backup_clamping` of Core's `backup_tests`.
    #[test]
    fn the_settings_have_limits() {
        const MAX: usize = i32::MAX as usize;
        for (recent, max, expected) in [
            (10, 30, (10, 30)),
            (100, 30, (20, 30)),
            (-5, 30, (0, 30)),
            (15, 12, (12, 12)),
            (10, 0, (0, 0)),
            (10, -1, (0, 0)),
            (10, 3_000_000_000, (10, MAX)),
            (4_294_967_296, 30, (20, 30)),
        ] {
            let backups = AutoBackups::new(recent, max, Ok(PathBuf::new()));
            assert_eq!((backups.state(), backups.max), expected, "{recent} {max}");
        }
    }

    /// `parse_backup_file_time` of Core's `backup_tests`, and the days around leap days.
    #[test]
    fn a_name_gives_the_time_back() {
        let day = parse_stamp("2026-08-04-00-00").expect("a time");
        assert_eq!(day, 1_785_801_600);
        for days in -20_000..60_000 {
            let time = day + days * DAY + 14 * HOUR + 30 * MINUTE;
            assert_eq!(parse_stamp(&stamp(time + 59)), Some(time), "{}", stamp(time));
        }
        assert!(parse_stamp("1970-01-01-00-00").is_some());
        assert!(parse_stamp("2200-12-31-23-59").is_some());
        assert!(parse_stamp("2000-02-29-00-00").is_some());
        for text in [
            "",
            "bak",
            "2026-08-02",
            "2026-08-02-14-3x",
            "2026-13-02-14-30",
            "2026-00-02-14-30",
            "2026-02-30-14-30",
            "2026-08-00-14-30",
            "2026-08-02-24-30",
            "2026-08-02-14-60",
            "2026-08-02-14-+3",
            "2026-08-02-14-30-00",
            "2026-8-2-14-30",
            "2026-08-9223372036854775807-14-30",
            "2026-8-2-14-0030",
            "2026-08-02-14-3\u{e9}",
            "2026-08-02-14-\u{e9}",
            "2026-08-02-14- 3",
            "2026-08-02--4-30",
            "2100-02-29-00-00",
            "2500-01-01-00-00",
            "2201-01-01-00-00",
            "1969-12-31-23-59",
        ] {
            assert_eq!(parse_stamp(text), None, "{text}");
        }
    }

    /// The times that stay, newest first, once the backup of `now` is written.
    fn kept(times: &[i64], now: i64, keep: usize, max: usize) -> Vec<i64> {
        let backups = times.iter().map(|&time| (time, PathBuf::from(stamp(time)))).collect();
        let mut kept = times.to_vec();
        for path in to_delete(backups, now, keep, max) {
            let time = parse_stamp(path.to_str().expect("UTF-8")).expect("a time");
            let at = kept.iter().position(|kept| *kept == time).expect("deleted once");
            kept.remove(at);
        }
        kept.sort_by(|a, b| b.cmp(a));
        kept
    }

    fn days_ago(days: impl IntoIterator<Item = i64>) -> Vec<i64> {
        days.into_iter().map(|days| DAY * (20_000 - days)).collect()
    }

    /// `retention_by_count_and_age` of Core's `backup_tests`.
    #[test]
    fn older_backups_thin_out() {
        let now = DAY * 20_000;
        assert_eq!(kept(&days_ago(0..10), now, 10, 50), days_ago(0..10), "ten of ten");

        // Less than an hour older than the newest.
        let minutes: Vec<_> = (0..11).rev().map(|minute| now + minute * MINUTE).collect();
        assert_eq!(kept(&minutes, minutes[0], 10, 50), minutes[..10]);

        let daily = days_ago(0..100);
        let ranges = |last: &[i64]| days_ago((0..10).chain(last.iter().copied()));
        assert_eq!(kept(&daily, now, 10, 50), ranges(&[10, 21, 42, 85, 99]));
        assert_eq!(kept(&daily, now, 10, 12), ranges(&[10, 21]));
        assert_eq!(kept(&daily, now, 10, 10), ranges(&[]));
        assert_eq!(kept(&daily, now, 10, 5), days_ago(0..5));
        for (keep, max) in [(0, 30), (10, 0)] {
            assert_eq!(kept(&daily, now, keep, max), daily, "off");
        }

        // A range begins with its whole hour.
        let ages =
            |minutes: &[i64]| minutes.iter().map(|age| now - age * MINUTE).collect::<Vec<_>>();
        let edges = ages(&[0, 59, 60, 119, 120, 239, 240, 479, 480]);
        assert_eq!(kept(&edges, now, 1, 50), ages(&[0, 119, 239, 479, 480]));

        // One new backup after 60 days without any pushes one out.
        let mut idle = vec![now];
        idle.extend((0..15).rev().map(|minute| now - 60 * DAY + minute * MINUTE));
        let mut expected = idle[..10].to_vec();
        expected.push(now - 60 * DAY);
        assert_eq!(kept(&idle, now, 10, 50), expected);
    }

    /// `clock_moved_backward` of Core's `backup_tests`.
    #[test]
    fn a_later_backup_stays_and_does_not_count() {
        let mut times = days_ago(0..40);
        let now = DAY * (20_000 - 20) + 30 * MINUTE;
        times.insert(20, now);
        let gone = days_ago([29].into_iter().chain(31..39));
        let expected: Vec<_> = times.iter().copied().filter(|time| !gone.contains(time)).collect();
        assert_eq!(kept(&times, now, 10, 50), expected);
    }

    /// `frequent_backups_keep_history` of Core's `backup_tests`: 20 a day for 60 days.
    #[test]
    fn frequent_backups_keep_a_history() {
        let first = DAY * 20_000;
        let mut times = Vec::new();
        for i in 0..20 * 60 {
            let now = first + i * 72 * MINUTE;
            times.push(now);
            times = kept(&times, now, 10, 30);
            assert!(times.len() <= 30);
        }
        let older = |age| times.iter().filter(|time| times[0] - **time >= age).count();
        assert!(older(DAY) >= 4 && older(7 * DAY) >= 3, "{times:?}");
        assert_eq!(times.last(), Some(&first));
    }

    /// The files of Core's `wallet_auto_backup.py`, and those of a backup cut off.
    #[test]
    fn only_the_wallet_s_own_backups_go() {
        let root = tempfile::tempdir().expect("a directory");
        let backups = AutoBackups::new(2, 4, Ok(root.path().to_owned()));
        let age = |name: &str, minutes: u64| {
            let file = fs::File::create(root.path().join(name)).expect("created");
            let then = SystemTime::now() - Duration::from_secs(60 * minutes);
            file.set_modified(then).expect("set");
        };
        let gone = [30 * MINUTE, 3 * HOUR, 1000 * HOUR];
        let stay = [MINUTE, 3 * HOUR + 30 * MINUTE, 100 * HOUR, -DAY];
        // The time a file was written does not count.
        let named = |ago: &i64| format!("wallet.dat.{}", stamp(NOW - ago));
        gone.iter().for_each(|ago| age(&named(ago), 0));
        stay.iter().for_each(|ago| age(&named(ago), 99_999));
        age("wallet.dat.2023-11-14-21-05.0123456789abcdef.rdashd-backup", 61);
        let others = [
            "wallet",
            "wallet.2023-11-14-21-01",
            "wallet.dat",
            "wallet.dat.1",
            "wallet.dat.1.2023-11-14-21-01",
            "wallet.dat.2023-11-14-21-01.2023-11-14-21-01",
            "wallet.dat.2023-11-14",
            "wallet.dat.2023-11-14-21-05.rdashd-backup",
            "wallet.dat.2023-11-14-21-05.mine.rdashd-backup",
            "wallet.dat.mine.rdashd-backup",
            "wallet.dat.txt",
            "wallet.dat.2023-02-30-21-01",
            "other.2023-11-14-21-05.0123456789abcdef.rdashd-backup",
        ];
        others.iter().for_each(|name| age(name, 99));
        // Another node may be writing it.
        age("wallet.dat.2023-11-14-21-06.0123456789abcdef.rdashd-backup", 59);
        fs::create_dir(root.path().join("wallet.dat.2023-11-14-21-04")).expect("created");
        let (outcome, log) = create(&backups, &MAIN, NOW, true);
        assert_eq!(outcome, done());
        let line = |ago| format!("Old backup deleted: DIR/{}\n", named(ago));
        assert_eq!(log, gone.iter().map(line).collect::<String>());
        let mut expected = others.map(str::to_owned).to_vec();
        expected.extend(stay.iter().chain([&0]).map(named));
        expected.extend([
            "wallet.dat.2023-11-14-21-04".to_owned(),
            "wallet.dat.2023-11-14-21-06.0123456789abcdef.rdashd-backup".to_owned(),
        ]);
        expected.sort_unstable();
        assert_eq!(files(&backups), expected);
    }

    #[test]
    fn some_wallets_get_none() {
        let root = tempfile::tempdir().expect("a directory");
        let dir = root.path().join("backups");
        let backups = |setting| AutoBackups::new(setting, 30, Ok(dir.clone()));
        let descriptors = Source {
            descriptors: true,
            ..MAIN
        };
        let blank = Source {
            blank: true,
            ..MAIN
        };
        for (setting, source, line) in [
            (1, &descriptors, "Automatic wallet backups are not supported!\n"),
            (1, &blank, "Wallet is blank, won't create new backup for it!\n"),
            (0, &MAIN, "Automatic wallet backups are disabled!\n"),
            (-5, &MAIN, "Automatic wallet backups are disabled!\n"),
        ] {
            let backups = backups(setting);
            assert_eq!(create(&backups, source, NOW, true), (Outcome::default(), line.into()));
            assert_eq!(backups.state(), i32::from(setting == 1));
        }
        assert!(!dir.exists());
    }

    /// `-walletbackupsdir=` has no path, which matters to a wallet that gets a backup only.
    #[test]
    fn a_directory_without_a_path_fails_the_backup() {
        let backups = |setting| AutoBackups::new(setting, 30, Err("no path".into()));
        let descriptors = Source {
            descriptors: true,
            ..MAIN
        };
        for (setting, source, state) in [(0, &MAIN, 0), (1, &descriptors, 1)] {
            let backups = backups(setting);
            assert_eq!(create(&backups, source, NOW, true).0, Outcome::default());
            assert_eq!(backups.state(), state);
        }
        let backups = backups(1);
        let (outcome, log) = create(&backups, &MAIN, NOW, true);
        assert_eq!((outcome.error.as_deref(), &*log), (Some("no path"), "no path\n"));
        assert_eq!(backups.state(), -1);
    }

    #[test]
    fn a_failure_turns_them_off() {
        let root = tempfile::tempdir().expect("a directory");
        let file = root.path().join("file");
        fs::write(&file, "").expect("written");
        for (dir, text) in [
            (file.clone(), "DIR is not a valid backup folder!"),
            (file.join("under"), "Wasn't able to create wallet backup folder DIR!"),
        ] {
            let backups = AutoBackups::new(1, 30, Ok(dir.clone()));
            let (outcome, log) = create(&backups, &MAIN, NOW, true);
            let error = outcome.error.expect("an error");
            assert_eq!(error.replace(&dir.display().to_string(), "DIR"), text);
            assert!(!outcome.done && log.ends_with(&format!("{text}\n")), "{log}");
            assert_eq!(backups.state(), -1);
        }

        let backups = AutoBackups::new(1, 30, Ok(root.path().join("backups")));
        let (outcome, log) = create(&backups, &MAIN, NOW, false);
        assert_eq!((outcome.done, &outcome.error, outcome.warnings.len()), (false, &None, 1));
        assert!(log.ends_with("Failed to create backup DIR/wallet.dat.2023-11-14-22-13!\n"));
        assert_eq!(backups.state(), -1);

        let backups = AutoBackups::new(1, 30, Ok(root.path().join("backups")));
        let locked = Source {
            locked: true,
            ..MAIN
        };
        let (outcome, log) = create(&backups, &locked, NOW, true);
        assert_eq!(outcome.warnings, [LOCKED]);
        assert_eq!(log, format!("{LOCKED}\n"));
        assert_eq!(backups.state(), -2);
        assert_eq!(files(&backups).len(), 1, "the backup is made all the same");
    }

    #[test]
    fn a_locked_wallet_leaves_a_failure() {
        let root = tempfile::tempdir().expect("a directory");
        let backups = AutoBackups::new(1, 30, Ok(root.path().to_owned()));
        let locked = Source {
            locked: true,
            ..MAIN
        };
        let other_fails = |file: &Path| {
            backups.state.store(-1, Ordering::Relaxed);
            fs::write(file, "wallet").map_err(|e| e.to_string())
        };
        let outcome = backups.create(&locked, NOW, other_fails, |_| {});
        assert_eq!((outcome.done, outcome.warnings), (false, vec![LOCKED.to_owned()]));
        assert_eq!(backups.state(), -1);
    }

    /// A backup of the wallet's file before a load, as [`create`] gives it.
    fn load(backups: &AutoBackups, descriptors: bool, now: i64, ok: bool) -> (Outcome, String) {
        let lines = RefCell::new(String::new());
        let copy = |file: &Path| match ok {
            true => fs::write(file, "copy").map_err(|e| e.to_string()),
            false => Err("no".to_owned()),
        };
        let log = |line: &str| lines.borrow_mut().push_str(line);
        let outcome = backups.before_load("w", descriptors, Path::new("W"), now, copy, log);
        let dir = backups.dir.as_ref().map_or("-".into(), |dir| dir.display().to_string());
        (outcome, lines.into_inner().replace(&dir, "DIR").replace('\\', "/"))
    }

    #[test]
    fn a_load_copies_the_file_once_a_minute() {
        let root = tempfile::tempdir().expect("a directory");
        let backups = AutoBackups::new(1, 30, Ok(root.path().to_owned()));
        assert_eq!(load(&backups, true, NOW, true), (Outcome::default(), NOT_SUPPORTED.into()));
        let line = "Creating backup of W -> DIR/w.2023-11-14-22-13\n".to_owned();
        assert_eq!(load(&backups, false, NOW, true), (done(), line));

        let (outcome, log) = load(&backups, false, NOW, false);
        assert_eq!(outcome.warnings, [EXISTS]);
        assert_eq!((outcome.done, outcome.error, log), (false, None, format!("{EXISTS}\n")));
        assert_eq!(backups.state(), 1, "the next load makes one");

        let (outcome, log) = load(&backups, false, NOW + 60, true);
        assert_eq!(outcome, done());
        assert!(log.ends_with("Old backup deleted: DIR/w.2023-11-14-22-13\n"), "{log}");
        assert_eq!(files(&backups), ["w.2023-11-14-22-14"]);

        let (outcome, _) = load(&backups, false, NOW + 120, false);
        assert_eq!(outcome.warnings, ["Failed to create backup, error: no"]);
        assert_eq!(backups.state(), -1);
        let off = "Automatic wallet backups are disabled!\n".to_owned();
        assert_eq!(load(&backups, false, NOW + 180, true), (Outcome::default(), off));
    }

    #[test]
    fn a_filled_key_pool_turns_them_on_again() {
        let root = tempfile::tempdir().expect("a directory");
        for (state, then) in [(-2, 3), (-1, -1), (0, 0), (3, 3)] {
            let backups = AutoBackups::new(3, 30, Ok(root.path().to_owned()));
            backups.state.store(state, Ordering::Relaxed);
            backups.key_pool_filled();
            assert_eq!(backups.state(), then);
        }
        // Then more than 10 files stay.
        let backups = AutoBackups::new(12, Ok(root.path().to_owned()));
        assert_eq!(backups.state(), 10);
        backups.state.store(-2, Ordering::Relaxed);
        backups.key_pool_filled();
        assert_eq!(backups.state(), 12);
        for minute in 0..14 {
            assert!(load(&backups, false, NOW + 60 * minute, true).0.done);
        }
        assert_eq!(files(&backups).len(), 12);
    }
}
