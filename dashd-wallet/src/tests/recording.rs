use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use dash_sqlite_crash::vfs::{self, Event};

use crate::db::fs::{OsFs, WalletFs};

/// The real files, in the same recording and with the same faults as SQLite's. Like the recording
/// VFS it logs a sync and does not perform it.
pub(super) struct RecordingFs {
    /// The wallet's directory, which the recording is about.
    dir: PathBuf,
}

fn name(path: &Path) -> String {
    path.file_name().expect("a file name").to_string_lossy().into_owned()
}

fn step(event: Option<Event>, run: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    if vfs::fault() {
        return Err(io::Error::other("injected"));
    }
    run()?;
    event.into_iter().for_each(vfs::record);
    Ok(())
}

impl RecordingFs {
    pub fn new(dir: PathBuf) -> RecordingFs {
        RecordingFs {
            dir,
        }
    }
}

impl WalletFs for RecordingFs {
    fn create(&self, path: &Path) -> io::Result<()> {
        let event = Event::Create {
            file: name(path),
        };
        step(Some(event), || OsFs.create(path))
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        let event = Event::Write {
            file: name(to),
            offset: 0,
            data: fs::read(from)?,
        };
        step(Some(event), || OsFs.copy(from, to))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let event = Event::Rename {
            from: name(from),
            to: name(to),
        };
        step(Some(event), || OsFs.rename(from, to))
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        if !path.exists() {
            return OsFs.remove(path);
        }
        let event = Event::Delete {
            file: name(path),
        };
        step(Some(event), || OsFs.remove(path))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        step((path == self.dir).then_some(Event::CreateDir), || OsFs.create_dir(path))
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        step((path == self.dir).then_some(Event::RemoveDir), || OsFs.remove_dir(path))
    }

    fn overwrite_zero(&self, path: &Path, most: u64) -> io::Result<()> {
        let event = Event::Write {
            file: name(path),
            offset: 0,
            data: vec![0; usize::try_from(path.metadata()?.len().min(most)).expect("a small file")],
        };
        step(Some(event), || OsFs.overwrite_zero(path, most))
    }

    fn sync_file(&self, path: &Path) -> io::Result<()> {
        let event = Event::Sync {
            file: name(path),
        };
        step(Some(event), || Ok(()))
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let event = if path == self.dir {
            Some(Event::SyncDir)
        } else {
            (Some(path) == self.dir.parent()).then_some(Event::SyncParent)
        };
        step(event, || Ok(()))
    }
}
