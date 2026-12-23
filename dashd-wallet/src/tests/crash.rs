//! Power loss at every point, and I/O errors (WL2 design §17.3). A scenario is recorded once.
//! Then, for a crash after each event, the files it may leave are loaded by a new service, which
//! has to find the state after some prefix of the commits, with every one that was acknowledged.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use dash_sqlite_crash::image::{Files, Point, fingerprint, prefix_of, required};
use dash_sqlite_crash::vfs::{self, Event};
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{AddressPurpose, WalletError, WalletLoader as _, flags, with_ops};
use tempfile::TempDir;

use super::recording::RecordingFs;
use super::{REQUEST, SALT, State, blank, config, create, label, load, params, set_label, state};
use crate::WalletService;
use crate::db::Storage;
use crate::db::tables::{ALL, TableSet};

/// The images of one point up to which all are tried; above it, a sample.
const EXHAUSTIVE: u64 = 64;

/// The unsynced writes that a sample keeps alone and loses alone, per point at most.
const ALONE: usize = 32;

/// A directory with the wallet `w`, whose files go through the recording.
struct Lab {
    root: TempDir,
    fs: Arc<RecordingFs>,
    tables: &'static [TableSet],
}

impl Lab {
    fn new(tables: &'static [TableSet]) -> Lab {
        vfs::register();
        let root = tempfile::tempdir().expect("a directory under TMPDIR");
        let fs = Arc::new(RecordingFs::new(root.path().join("w")));
        Lab {
            root,
            fs,
            tables,
        }
    }

    /// The wallet's directory as an image has it, or none.
    fn of(files: Option<&Files>, tables: &'static [TableSet]) -> Lab {
        let lab = Lab::new(tables);
        if let Some(files) = files {
            fs::create_dir(lab.dir()).expect("creates");
            for (name, bytes) in files {
                fs::write(lab.dir().join(name), bytes).expect("writes");
            }
        }
        lab
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("w")
    }

    fn service(&self) -> Arc<WalletService> {
        let mut storage = Storage::new(&params(), self.fs.clone(), self.tables, false);
        storage.vfs = Some(vfs::NAME);
        WalletService::with_storage(config(self.root.path()), storage, FakeChain::new())
    }

    fn files(&self) -> Files {
        let entries = fs::read_dir(self.dir()).expect("lists");
        entries
            .map(|entry| {
                let entry = entry.expect("an entry");
                let bytes = fs::read(entry.path()).expect("reads");
                (entry.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }

    /// Loads the wallet, or finds none; anything else is a failure.
    fn state(&self) -> Result<Option<State>, String> {
        let service = self.service();
        match service.load("w", None) {
            Ok(loaded) => {
                let state = state(&*loaded.wallet);
                service.unload(loaded.wallet, None).map_err(|e| e.to_string())?;
                Ok(Some(state))
            }
            Err(WalletError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The commits of a scenario, and what the wallet has after each.
struct Scenario {
    base: Files,
    states: Vec<State>,
}

impl Scenario {
    fn start(base: Files, first: State) -> Scenario {
        vfs::start();
        Scenario {
            base,
            states: vec![first],
        }
    }

    /// The call that made this state has returned.
    fn acked(&mut self, state: State) {
        self.states.push(state);
        vfs::acked(self.states.len() - 1, true);
    }

    /// Crashes after every event. `recover` gives what is found in the wallet's directory of an
    /// image, which may be missing.
    fn crash(self, name: &str, recover: impl Fn(Option<&Files>) -> Result<State, String>) {
        let log = vfs::stop();
        let mut found = HashMap::new();
        let (mut images, mut lost_dirs) = (0, 0);
        let (mut alone, mut unsynced) = (0, 0);
        for at in 0..=log.len() {
            let point = Point::new(&self.base, &log, at);
            let choices = if point.choices() <= EXHAUSTIVE {
                point.all()
            } else {
                alone += point.unsynced().min(ALONE);
                unsynced += point.unsynced();
                point.sampled(24, 24, ALONE, at as u64)
            };
            for choice in choices {
                images += 1;
                let has_dir = point.has_dir(&choice);
                lost_dirs += usize::from(!has_dir);
                let files = point.image(&choice);
                let commit = found.entry((has_dir, fingerprint(&files))).or_insert_with(|| {
                    recover(has_dir.then_some(&files))
                        .and_then(|state| prefix_of(&self.states, 0, &state))
                });
                let after = at.checked_sub(1).map(|last| event_name(&log[last]));
                match commit {
                    Ok(commit) => assert!(
                        *commit >= required(&log, at),
                        "{name}, a crash after event {at} ({after:?}): only {commit} commits"
                    ),
                    Err(e) => panic!("{name}, a crash after event {at} ({after:?}): {e}"),
                }
            }
        }
        println!(
            "{name}: {} events, {images} images, {} distinct, {lost_dirs} without the directory; \
             the samples have {alone} of {unsynced} unsynced writes alone",
            log.len(),
            found.len()
        );
    }
}

fn event_name(event: &Event) -> String {
    match event {
        Event::Write {
            file,
            offset,
            data,
        } => format!("write {file} {offset}+{}", data.len()),
        other => format!("{other:?}"),
    }
}

#[test]
fn crash_create() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let mut scenario = Scenario::start(Files::new(), State::new());
    let wallet = create(&service, "w");
    scenario.acked(state(&*wallet));
    service.unload(wallet, None).expect("unloads");
    assert_eq!(lab.files().into_keys().collect::<Vec<_>>(), ["wallet.dat"]);

    scenario.crash("create", |files| {
        let lab = Lab::of(files, ALL);
        let found = lab.state()?;
        if found.is_none() {
            // The name is free again.
            let service = lab.service();
            let created = service.create("w", blank()).map_err(|e| e.to_string())?;
            service.unload(created.wallet, None).map_err(|e| e.to_string())?;
        }
        let left = lab.files();
        match left.len() {
            1 => Ok(found.unwrap_or_default()),
            _ => Err(format!("files left: {:?}", left.keys())),
        }
    });
}

#[test]
fn crash_small_writes() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create(&service, "w");
    set_label(&*wallet, b"old", "before").expect("writes");
    with_ops(&*wallet, |ops| ops.set_dest_data(b"old", "rr0", Some(REQUEST))).expect("writes");
    let first = state(&*wallet);
    service.unload(wallet, None).expect("unloads");
    let mut scenario = Scenario::start(lab.files(), first);

    let wallet = load(&service, "w");
    set_label(&*wallet, b"a", "one").expect("writes");
    scenario.acked(state(&*wallet));
    with_ops(&*wallet, |ops| {
        ops.set_address_book(b"a", "two", Some(AddressPurpose::Send))?;
        ops.set_flag(flags::AVOID_REUSE, true)?;
        ops.set_dest_data(b"a", "rr0", Some(REQUEST))?;
        // More than one page.
        ops.ext_put(SALT, b"k", &[7; 10_000])
    })
    .expect("writes");
    scenario.acked(state(&*wallet));
    let failed = with_ops(&*wallet, |ops| {
        ops.set_address_book(b"never", "", None)?;
        Err::<(), _>(WalletError::Misc("the closure's own error".into()))
    });
    assert!(failed.is_err());
    with_ops(&*wallet, |ops| ops.del_address_book(b"old")).expect("writes");
    scenario.acked(state(&*wallet));
    with_ops(&*wallet, |ops| ops.ext_delete(SALT, b"k")).expect("writes");
    scenario.acked(state(&*wallet));
    with_ops(&*wallet, |ops| ops.set_flag(flags::AVOID_REUSE, false)).expect("writes");
    scenario.acked(state(&*wallet));
    service.unload(wallet, None).expect("unloads");
    assert_eq!(lab.files().into_keys().collect::<Vec<_>>(), ["wallet.dat"]);

    scenario.crash("small writes", |files| {
        Lab::of(files, ALL).state()?.ok_or_else(|| "the wallet is gone".to_owned())
    });
}

/// The next version of the `ext` tables: a new table, and a change to every row that shows when
/// it is made twice.
const NEXT: &[TableSet] = &[
    ALL[0],
    TableSet {
        owner: "ext",
        migrations: &[
            ALL[1].migrations[0],
            "CREATE TABLE more (id INTEGER PRIMARY KEY) STRICT;
             UPDATE ext_kv SET value = CAST(value || x'ff' AS BLOB);",
        ],
    },
];

const NEWER: &str = "Wallet loading failed. Wallet file was written by a newer version (owner ext, \
                     version 2)";

#[test]
fn crash_migrate() {
    let _serial = vfs::serial();
    let mut lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create(&service, "w");
    with_ops(&*wallet, |ops| (0..200u8).try_for_each(|key| ops.ext_put(SALT, &[key], &[key; 100])))
        .expect("writes");
    let old = state(&*wallet);
    service.unload(wallet, None).expect("unloads");

    lab.tables = NEXT;
    let service = lab.service();
    let mut scenario = Scenario::start(lab.files(), old.clone());
    let wallet = load(&service, "w");
    let new = state(&*wallet);
    assert_eq!(
        new.get("cj_salt [1]").map(String::as_str),
        Some(&*format!("{:?}", [&[1; 100][..], &[0xff]].concat())),
    );
    scenario.acked(new.clone());
    service.unload(wallet, None).expect("unloads");

    scenario.crash("migrate", |files| {
        // The version before tells whether the crash came first; the new one loads either way.
        let found = match Lab::of(files, ALL).state() {
            Err(e) if e == NEWER => new.clone(),
            found => found?.ok_or("the wallet is gone")?,
        };
        match Lab::of(files, NEXT).state()? {
            Some(state) if state == new => Ok(found),
            other => Err(format!("not migrated: {other:?}")),
        }
    });
}

/// Every call that changes the disk fails in turn, once or from there on.
#[test]
fn io_error_marks_failed() {
    let _serial = vfs::serial();
    let salt = format!("cj_salt {:?}", b"k");
    for times in [1, usize::MAX] {
        let mut outcomes = BTreeMap::new();
        for skip in 0.. {
            let lab = Lab::new(ALL);
            let service = lab.service();
            let wallet = create(&service, "w");
            let write = |value: &str| {
                with_ops(&*wallet, |ops| {
                    ops.set_address_book(b"a", value, None)?;
                    ops.ext_put(SALT, b"k", value.as_bytes())
                })
            };
            write("old").expect("writes");
            let old = state(&*wallet);

            vfs::fail(skip, times);
            let error = write("new").err();
            if let Some(error) = &error {
                assert!(matches!(error, WalletError::Database(_)), "{error}");
                assert_eq!(label(&*wallet, b"a").as_deref(), Some("old"), "memory can be read");
                let again = with_ops(&*wallet, |ops| ops.ext_put(SALT, b"k", b"v"));
                assert_eq!(again.as_ref(), Err(error), "writes fail until it is loaded again");
            }
            // The disk works again before the wallet closes.
            let failed = vfs::heal();
            let mut seen = state(&*wallet);
            let stored = seen.insert(salt.clone(), old[&salt].clone());
            if error.is_some() {
                assert_eq!(seen, old, "memory has nothing of the write");
            }
            service.unload(wallet, None).expect("unloads");
            if failed == 0 {
                break;
            }
            let wallet = load(&service, "w");
            let found = label(&*wallet, b"a").expect("a label");
            assert!(error.is_some() || found == "new", "a write that returned is there");
            let now = state(&*wallet);
            assert_eq!(now[&salt], format!("{:?}", found.as_bytes()), "all of the write or none");
            assert_eq!(stored.as_ref(), Some(&now[&salt]), "a read of the file told the same");
            *outcomes.entry((error.is_some(), found)).or_insert(0) += 1;
            with_ops(&*wallet, |ops| ops.ext_put(SALT, b"k", b"v")).expect("writes again");
        }
        println!("{times} faults: {outcomes:?}");
        assert!(outcomes.contains_key(&(true, "old".to_owned())));
    }
}

/// A wallet is not made in part when a call fails, and the name stays free.
#[test]
fn io_error_in_create() {
    let _serial = vfs::serial();
    for skip in 0.. {
        let lab = Lab::new(ALL);
        let service = lab.service();
        vfs::start();
        vfs::fail(skip, 1);
        let created = service.create("w", blank()).map(|created| created.wallet);
        if vfs::heal() == 0 {
            vfs::stop();
            created.expect("creates");
            assert!(skip > 10, "{skip} calls");
            break;
        }
        let wallet = created.unwrap_or_else(|_| create(&service, "w"));
        service.unload(wallet, None).expect("unloads");
        let log = vfs::stop();
        let point = Point::new(&Files::new(), &log, log.len());
        for choice in point.sampled(8, 8, ALONE, 0) {
            assert!(point.has_dir(&choice), "{skip} calls: the directory is durable");
            assert_eq!(point.image(&choice), lab.files(), "{skip} calls: so is the wallet");
        }
        set_label(&*load(&service, "w"), b"a", "one").expect("writes");
    }
}
