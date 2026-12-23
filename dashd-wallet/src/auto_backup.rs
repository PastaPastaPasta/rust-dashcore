//! Automatic backups of legacy wallets (`-createwalletbackups`, `AutoBackupWallet`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::SystemTime;

use dash_clock::format_iso8601_date_time;

const LOCKED: &str = "Wallet is locked, can't replenish keypool! Automatic backups and mixing are \
                      disabled, please unlock your wallet to replenish keypool.";

/// The process's backup setting and state, for all its wallets (`nWalletBackups`), and where the
/// backups go.
#[derive(Debug)]
pub struct AutoBackups {
    dir: PathBuf,
    state: AtomicI32,
}

/// The wallet a backup is made of.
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

impl AutoBackups {
    /// `InitAutoBackup`: `setting` is `-createwalletbackups`, `dir` is `-walletbackupsdir`.
    // Core: wallet/wallet.cpp:3740
    pub fn new(setting: i64, dir: PathBuf) -> AutoBackups {
        AutoBackups {
            dir,
            state: AtomicI32::new(setting.clamp(0, 10) as i32),
        }
    }

    /// How many backups to keep; 0 for off, -1 after a failure, and -2 when the last wallet was
    /// locked, so that its key pool was not filled.
    pub fn state(&self) -> i32 {
        self.state.load(Ordering::Relaxed)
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
        let mut outcome = Outcome::default();
        let keep = self.state();
        let off = if source.descriptors {
            "Automatic wallet backups are not supported!\n"
        } else if source.blank {
            "Wallet is blank, won't create new backup for it!\n"
        } else if keep <= 0 {
            "Automatic wallet backups are disabled!\n"
        } else {
            ""
        };
        if !off.is_empty() {
            log(off);
            return outcome;
        }
        let dir = self.dir.display();
        if !self.dir.exists() {
            log(&format!("Creating backup folder {dir}\n"));
            if fs::create_dir_all(&self.dir).is_err() {
                outcome.error = Some(format!("Wasn't able to create wallet backup folder {dir}!"));
            }
        } else if !self.dir.is_dir() {
            outcome.error = Some(format!("{dir} is not a valid backup folder!"));
        }
        if let Some(error) = &outcome.error {
            log(&format!("{error}\n"));
            self.state.store(-1, Ordering::Relaxed);
            return outcome;
        }

        let name = match source.name {
            "" => "wallet.dat",
            name => name,
        };
        let minute = format_iso8601_date_time(now)[..16].replace(['T', ':'], "-");
        let file = self.dir.join(format!("{name}.{minute}"));
        let mut warn = |warning: String| {
            log(&format!("{warning}\n"));
            outcome.warnings.push(warning);
        };
        if backup(&file).is_err() {
            warn(format!("Failed to create backup {}!", file.display()));
            self.state.store(-1, Ordering::Relaxed);
            return outcome;
        }
        if source.locked {
            warn(LOCKED.into());
            self.state.store(-2, Ordering::Relaxed);
            return outcome;
        }
        match self.remove_old(name, keep as usize, &log) {
            Ok(()) => outcome.done = true,
            Err(e) => warn(format!("Failed to delete backup, error: {e}")),
        }
        outcome
    }

    /// Keeps the `keep` newest backups of the wallet.
    fn remove_old(&self, name: &str, keep: usize, log: &impl Fn(&str)) -> io::Result<()> {
        let mut backups: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.is_file() && path.file_stem().is_some_and(|stem| stem == name) {
                backups.push((path.metadata()?.modified()?, path));
            }
        }
        backups.sort();
        let old = backups.len().saturating_sub(keep);
        for (_, path) in backups.iter().take(old).rev() {
            fs::remove_file(path)?;
            log(&format!("Old backup deleted: {}\n", path.display()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use super::*;

    const NOW: i64 = 1_700_000_000;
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
        let dir = backups.dir.display().to_string();
        let lines = lines.into_inner().replace(&dir, "DIR");
        (outcome, lines)
    }

    fn files(backups: &AutoBackups) -> Vec<String> {
        let entries = fs::read_dir(&backups.dir).expect("a directory");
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
        let backups = AutoBackups::new(99, root.path().join("a/backups"));
        assert_eq!(backups.state(), 10);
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

    #[test]
    fn only_the_newest_backups_of_the_wallet_stay() {
        let root = tempfile::tempdir().expect("a directory");
        let backups = AutoBackups::new(2, root.path().to_owned());
        let age = |name: &str, minutes: u64| {
            let file = fs::File::create(root.path().join(name)).expect("created");
            let then = SystemTime::now() - Duration::from_secs(60 * minutes);
            file.set_modified(then).expect("set");
        };
        age("wallet.dat.1", 3);
        age("wallet.dat.2", 1);
        age("wallet.dat.3", 2);
        age("other.1", 9);
        fs::create_dir(root.path().join("wallet.dat.4")).expect("created");
        let (outcome, log) = create(&backups, &MAIN, NOW, true);
        assert_eq!(outcome, done());
        assert_eq!(
            log,
            "Old backup deleted: DIR/wallet.dat.3\nOld backup deleted: DIR/wallet.dat.1\n"
        );
        assert_eq!(
            files(&backups),
            ["other.1", "wallet.dat.2", "wallet.dat.2023-11-14-22-13", "wallet.dat.4"]
        );
    }

    #[test]
    fn some_wallets_get_none() {
        let root = tempfile::tempdir().expect("a directory");
        let dir = root.path().join("backups");
        let backups = |setting| AutoBackups::new(setting, dir.clone());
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

    #[test]
    fn a_failure_turns_them_off() {
        let root = tempfile::tempdir().expect("a directory");
        let file = root.path().join("file");
        fs::write(&file, "").expect("written");
        for (dir, text) in [
            (file.clone(), "DIR is not a valid backup folder!"),
            (file.join("under"), "Wasn't able to create wallet backup folder DIR!"),
        ] {
            let backups = AutoBackups::new(1, dir.clone());
            let (outcome, log) = create(&backups, &MAIN, NOW, true);
            let error = outcome.error.expect("an error");
            assert_eq!(error.replace(&dir.display().to_string(), "DIR"), text);
            assert!(!outcome.done && log.ends_with(&format!("{text}\n")), "{log}");
            assert_eq!(backups.state(), -1);
        }

        let backups = AutoBackups::new(1, root.path().join("backups"));
        let (outcome, log) = create(&backups, &MAIN, NOW, false);
        assert_eq!((outcome.done, &outcome.error, outcome.warnings.len()), (false, &None, 1));
        assert!(log.ends_with("Failed to create backup DIR/wallet.dat.2023-11-14-22-13!\n"));
        assert_eq!(backups.state(), -1);

        let backups = AutoBackups::new(1, root.path().join("backups"));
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
}
