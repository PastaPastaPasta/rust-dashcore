//! Power loss at every point, and I/O errors (WL2 design §17.3). A scenario is recorded once.
//! Then, for a crash after each event, the files it may leave are loaded by a new service, which
//! has to find the state after some prefix of the commits, with every one that was acknowledged.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;

use dash_consensus::TxRef;
use dash_sqlite_crash::image::{Files, Point, fingerprint, prefix_of, required};
use dash_sqlite_crash::vfs::{self, Event};
use dashd_wallet_api::fake::FakeChain;
use dashd_wallet_api::{
    AddressPurpose, Pool, Script, Wallet, WalletChain as _, WalletError, WalletLoader as _, flags,
    with_ops,
};
use tempfile::TempDir;

use super::ledger::{CHANGE, OURS, THEIRS, info, pay, spend};
use super::recording::RecordingFs;
use super::{
    KEYPOOL, REQUEST, SALT, State, ahead, blank, config, create, create_keyed, label, load, open,
    params, set_label, state,
};
use crate::db::Storage;
use crate::db::tables::{ALL, TableSet};
use crate::wallet::LoadedWallet;
use crate::{WalletService, lock};

/// The images of one point up to which all are tried; above it, a sample.
const EXHAUSTIVE: u64 = 64;

/// The unsynced writes that a sample keeps alone and loses alone, per point at most.
const ALONE: usize = 32;

/// The images that are looked at at a time. Most of that time is spent waiting for threads.
const RECOVERIES: usize = 4;

/// A directory with the wallet `w`, whose files go through the recording.
struct Lab {
    root: TempDir,
    fs: Arc<RecordingFs>,
    chain: Arc<FakeChain>,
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
            chain: FakeChain::new(),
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
        WalletService::with_storage(config(self.root.path()), storage, self.chain.clone())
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
    /// image, which may be missing. Several images are looked at at a time.
    fn crash(self, name: &str, recover: impl Fn(Option<&Files>) -> Result<State, String> + Sync) {
        let log = vfs::stop();
        let mut ids = HashMap::new();
        let mut images = Vec::new();
        let mut lost_dirs = 0;
        let (mut alone, mut unsynced) = (0, 0);
        let commits = Mutex::new(HashMap::new());
        thread::scope(|scope| {
            let (give, take) = sync_channel::<(usize, Option<Files>)>(RECOVERIES);
            let take = Arc::new(Mutex::new(take));
            for _ in 0..RECOVERIES {
                let take = take.clone();
                let (recover, states, commits) = (&recover, &self.states, &commits);
                scope.spawn(move || {
                    loop {
                        let Ok((id, files)) = lock(&take).recv() else {
                            return;
                        };
                        let found = recover(files.as_ref());
                        let commit = found.and_then(|state| prefix_of(states, 0, &state));
                        lock(commits).insert(id, commit);
                    }
                });
            }
            // Only the recoveries have it, so that a send fails once all have panicked.
            drop(take);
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
                    let has_dir = point.has_dir(&choice);
                    lost_dirs += usize::from(!has_dir);
                    let files = point.image(&choice);
                    let next = ids.len();
                    let id = *ids.entry((has_dir, fingerprint(&files))).or_insert(next);
                    if id == next && give.send((id, has_dir.then_some(files))).is_err() {
                        return;
                    }
                    images.push((at, id));
                }
            }
        });
        let commits = commits.into_inner().expect("no recovery panicked");
        for (at, id) in &images {
            let after = at.checked_sub(1).map(|last| event_name(&log[last]));
            match &commits[id] {
                Ok(commit) => assert!(
                    *commit >= required(&log, *at),
                    "{name}, a crash after event {at} ({after:?}): only {commit} commits"
                ),
                Err(e) => panic!("{name}, a crash after event {at} ({after:?}): {e}"),
            }
        }
        println!(
            "{name}: {} events, {} images, {} distinct, {lost_dirs} without the directory; \
             the samples have {alone} of {unsynced} unsynced writes alone",
            log.len(),
            images.len(),
            ids.len()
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
    crash_create_with("create", create);
}

#[test]
fn crash_create_with_a_seed() {
    crash_create_with("create with a seed", create_keyed);
}

fn crash_create_with(name: &str, create: fn(&WalletService, &str) -> Arc<dyn Wallet>) {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let mut scenario = Scenario::start(Files::new(), State::new());
    let wallet = create(&service, "w");
    scenario.acked(state(&*wallet));
    service.unload(wallet, None).expect("unloads");
    assert_eq!(lab.files().into_keys().collect::<Vec<_>>(), ["wallet.dat"]);

    scenario.crash(name, |files| {
        let lab = Lab::of(files, ALL);
        let found = lab.state()?;
        if found.is_none() {
            // The name is free again.
            let service = lab.service();
            service.unload(create(&service, "w"), None).map_err(|e| e.to_string())?;
        }
        let left = lab.files();
        match left.len() {
            1 => Ok(found.unwrap_or_default()),
            _ => Err(format!("files left: {:?}", left.keys())),
        }
    });
}

/// The state of the wallet in the file `copy` of an image.
fn in_copy(files: Option<&Files>, copy: &str) -> Result<State, String> {
    let files = files.ok_or("the directory is gone")?;
    if Lab::of(Some(files), ALL).state()?.is_none() {
        return Err("the wallet itself is gone".into());
    }
    let Some(copy) = files.get(copy) else {
        return Ok(State::new());
    };
    let files = Files::from([("wallet.dat".to_owned(), copy.clone())]);
    Ok(Lab::of(Some(&files), ALL).state()?.expect("a wallet"))
}

#[test]
fn crash_backup() {
    let _serial = vfs::serial();
    for replaces in [false, true] {
        let lab = Lab::new(ALL);
        let service = lab.service();
        let wallet = create(&service, "w");
        // Beside the wallet, since the recording is about one directory.
        let copy = lab.dir().join("copy");
        let mut before = State::new();
        if replaces {
            wallet.backup(&copy).expect("backs up");
            before = state(&*wallet);
        }
        set_label(&*wallet, b"a", "one").expect("writes");
        let mut scenario = Scenario::start(lab.files(), before);
        wallet.backup(&copy).expect("backs up");
        scenario.acked(state(&*wallet));
        scenario.crash("backup", |files| in_copy(files, "copy"));
    }
}

/// A call that fails leaves the old backup or the whole new one, and the wallet as it was.
#[test]
fn io_error_in_backup() {
    let _serial = vfs::serial();
    for skip in 0.. {
        let lab = Lab::new(ALL);
        let service = lab.service();
        let wallet = create(&service, "w");
        wallet.backup(&lab.dir().join("copy")).expect("backs up");
        let old = state(&*wallet);
        set_label(&*wallet, b"a", "one").expect("writes");
        let before = state(&*wallet);
        vfs::fail(skip, 1);
        let done = wallet.backup(&lab.dir().join("copy"));
        let failed = vfs::heal();
        service.unload(wallet, None).expect("unloads");
        let files = lab.files();
        assert!(files.keys().all(|name| ["copy", "wallet.dat"].contains(&&**name)), "{files:?}");
        assert_eq!(state(&*load(&service, "w")), before);
        let found = in_copy(Some(&files), "copy").expect("loads");
        if failed == 0 {
            done.expect("backs up");
            assert_eq!(found, before);
            assert!(skip > 10, "{skip} calls");
            break;
        }
        assert!(found == old || found == before);
        assert!(done.is_err() || found == before);
    }
}

/// A wallet `w` that was backed up, with a label, and is gone; the backup and what it has.
fn backed_up(lab: &Lab) -> (PathBuf, State) {
    let service = lab.service();
    let wallet = create(&service, "w");
    set_label(&*wallet, b"a", "one").expect("writes");
    let backup = lab.root.path().join("backup");
    wallet.backup(&backup).expect("backs up");
    let has = state(&*wallet);
    service.unload(wallet, None).expect("unloads");
    fs::remove_dir_all(lab.dir()).expect("removes");
    (backup, has)
}

#[test]
fn crash_restore() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let (backup, has) = backed_up(&lab);
    let service = lab.service();
    let mut scenario = Scenario::start(Files::new(), State::new());
    let wallet = service.restore(&backup, "w", None).expect("restores").wallet;
    scenario.acked(state(&*wallet));
    assert_eq!(scenario.states[1], has);
    service.unload(wallet, None).expect("unloads");
    scenario.crash("restore", |files| {
        let lab = Lab::of(files, ALL);
        let found = lab.state()?;
        if found.is_none() {
            // The name is free again.
            let service = lab.service();
            let restored = service.restore(&backup, "w", None).map_err(|e| e.to_string())?;
            service.unload(restored.wallet, None).map_err(|e| e.to_string())?;
        }
        let left = lab.files();
        match left.len() {
            1 => Ok(found.unwrap_or_default()),
            _ => Err(format!("files left: {:?}", left.keys())),
        }
    });
}

/// A restore that fails leaves nothing.
#[test]
fn io_error_in_restore() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let (backup, has) = backed_up(&lab);
    for skip in 0.. {
        let service = lab.service();
        vfs::fail(skip, 1);
        let restored = service.restore(&backup, "w", None).map(|restored| restored.wallet);
        let failed = vfs::heal();
        if restored.is_err() {
            assert!(!lab.dir().exists(), "{skip} calls");
        }
        let wallet = restored
            .unwrap_or_else(|_| service.restore(&backup, "w", None).expect("restores").wallet);
        assert_eq!(state(&*wallet), has);
        service.unload(wallet, None).expect("unloads");
        fs::remove_dir_all(lab.dir()).expect("removes");
        if failed == 0 {
            assert!(skip > 5, "{skip} calls");
            break;
        }
    }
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

/// An address that a call returned is not returned again, whatever the crash.
#[test]
fn crash_address_handout() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    let first = state(&*wallet);
    service.unload(wallet, None).expect("unloads");
    let mut scenario = Scenario::start(lab.files(), first.clone());
    // Each state, with what was returned by then.
    let mut returned: Vec<(State, Vec<Script>)> = vec![(first, Vec::new())];
    let mut acked = |wallet: &dyn Wallet, script: Option<&Script>| {
        let mut all = returned.last().expect("the first").1.clone();
        all.extend(script.cloned());
        returned.push((state(wallet), all));
        scenario.acked(state(wallet));
    };

    // Loading tops up nothing: the pools are full.
    let wallet = load(&service, "w");
    let wallet = &*wallet;
    for label in ["", "a"] {
        let script = with_ops(wallet, |ops| ops.new_destination(label, None)).expect("an address");
        acked(wallet, Some(&script));
    }
    let change = with_ops(wallet, |ops| ops.new_change_destination()).expect("an address");
    acked(wallet, Some(&change));
    let failed = with_ops(wallet, |ops| {
        ops.new_destination("never", None)?;
        Err::<(), _>(WalletError::Misc("the closure's own error".into()))
    });
    assert!(failed.is_err());
    let (kept, given_back) = with_ops(wallet, |ops| {
        Ok((ops.reserve_destination(Pool::CoinJoin)?, ops.reserve_destination(Pool::Internal)?))
    })
    .expect("two addresses");
    // The other one is given back, and may be given out again.
    acked(wallet, Some(&kept.script));
    with_ops(wallet, |ops| {
        ops.return_destination(given_back);
        ops.keep_destination(kept)
    })
    .expect("writes");
    acked(wallet, None);
    let refill = with_ops(wallet, |ops| ops.top_up(Some(KEYPOOL + 2)));
    refill.expect("writes");
    let last = with_ops(wallet, |ops| ops.new_destination("last", None)).expect("an address");
    acked(wallet, Some(&last));

    scenario.crash("address hand-out", |files| {
        let lab = Lab::of(files, ALL);
        let service = lab.service();
        let wallet = service.load("w", None).map_err(|e| e.to_string())?.wallet;
        let found = state(&*wallet);
        // What the wallet gives next, from each pool.
        let next: Vec<Script> = with_ops(&*wallet, |ops| {
            let pools = [Pool::External, Pool::Internal, Pool::CoinJoin];
            pools.map(|pool| Ok(ops.reserve_destination(pool)?.script)).into_iter().collect()
        })
        .map_err(|e| e.to_string())?;
        let before = returned.iter().rfind(|(state, _)| *state == found);
        match before.and_then(|(_, before)| before.iter().find(|script| next.contains(script))) {
            Some(script) => Err(format!("{script:?} is handed out again")),
            None => Ok(found),
        }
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
            let wallet = create_keyed(&service, "w");
            let write = |value: &str| {
                with_ops(&*wallet, |ops| {
                    ops.new_change_destination()?;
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

/// A wallet whose file fails while it applies an event gets no more of them. Waiting for it gives
/// its error, and the next load goes on from what is stored.
#[test]
fn a_file_that_fails_ends_the_events() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create(&service, "w");
    let stored = state(&*wallet);
    let events = service.notifications_for("w").expect("is loaded");
    lab.chain.mine(Vec::new());
    wallet.sync_with_chain().expect("syncs");
    let before = state(&*wallet);
    vfs::fail(0, usize::MAX);
    events.chain_state_flushed(&lab.chain.tip_locator());
    let error = wallet.sync_with_chain().expect_err("its own error");
    assert!(matches!(error, WalletError::Database(_)), "{error}");
    service.drain().expect("waits for nobody");
    assert_ne!(vfs::heal(), 0);
    assert_eq!(state(&*wallet), before);
    service.unload(wallet, None).expect("unloads");
    assert_eq!(state(&*load(&service, "w")), stored);
}

/// Loads the wallet, has the chain tell it again of the blocks it lacks, as a load's scan will
/// (WL2a slice 6), and gives what it has at the tip.
fn caught_up(lab: &Lab) -> Result<State, String> {
    let service = lab.service();
    let wallet = service.load("w", None).map_err(|e| e.to_string())?.wallet;
    let events = service.notifications_for("w").expect("is loaded");
    let last = with_ops(&*wallet, |ops| Ok(ops.last_block())).expect("reads");
    let tip = lab.chain.tip().expect("a tip");
    for height in last.expect("a last block").height + 1..=tip.height {
        let hash = lab.chain.block_hash(height).expect("is active");
        events.block_connected(&info(&lab.chain, &hash));
    }
    events.chain_state_flushed(&[]);
    wallet.sync_with_chain().map_err(|e| e.to_string())?;
    let found = state(&*wallet);
    service.unload(wallet, None).map_err(|e| e.to_string())?;
    Ok(found)
}

/// A crash while the chain does `then`: once it has caught up, the wallet is as one that did not
/// crash. It had what `before` does.
fn crash_chain(name: &str, before: impl FnOnce(&FakeChain), then: impl FnOnce(&FakeChain)) {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    before(&lab.chain);
    service.unload(wallet, None).expect("unloads");

    let mut scenario = Scenario::start(lab.files(), State::new());
    let wallet = load(&service, "w");
    then(&lab.chain);
    wallet.sync_with_chain().expect("syncs");
    let mut live = state(&*wallet);
    service.unload(wallet, None).expect("unloads");
    let loaded = caught_up(&lab).expect("loads");
    // The unload wrote a later one.
    live.insert("locator".into(), loaded["locator"].clone());
    assert_eq!(live, loaded);
    scenario.states = vec![loaded];
    // What a crash has undone would be broadcast.
    lab.chain.refuse_broadcasts(Some("not now"));
    scenario.crash(name, |files| {
        let mut copy = Lab::of(files, ALL);
        copy.chain = lab.chain.clone();
        caught_up(&copy)
    });
}

#[test]
fn crash_block_connect() {
    let first = pay(1, &[(OURS, 100)]);
    let before = |chain: &FakeChain| {
        chain.mine(vec![first.clone()]);
    };
    crash_chain("connected blocks", before, |chain| {
        let paid = pay(2, &[(OURS, 7), (THEIRS, 1)]);
        let sent = spend(&[(&first, 0), (&paid, 0)], &[(CHANGE, 90)]);
        chain.add_to_mempool(paid.clone());
        chain.mine(vec![pay(3, &[(THEIRS, 1)]), paid]);
        chain.mine(vec![sent.clone(), spend(&[(&sent, 0)], &[(THEIRS, 80)])]);
    });
}

#[test]
fn crash_reorg() {
    let first = pay(1, &[(OURS, 100), (OURS, 50)]);
    let sent = spend(&[(&first, 0)], &[(CHANGE, 90)]);
    let next = spend(&[(&sent, 0), (&first, 1)], &[(CHANGE, 80)]);
    let double = spend(&[(&first, 0), (&first, 1)], &[(THEIRS, 95), (CHANGE, 1)]);
    let kept = pay(2, &[(OURS, 7)]);
    let before = |chain: &FakeChain| {
        chain.mine(vec![first.clone()]);
        chain.mine(vec![sent, kept.clone()]);
        chain.mine(vec![next]);
    };
    crash_chain("a reorg", before, |chain| {
        chain.reorg(2, vec![vec![kept.clone()], vec![double], vec![]]);
    });
}

/// A payment whose commit fails is not sent, and a wallet whose file failed sends nothing more.
#[test]
fn a_file_that_fails_sends_nothing() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    let commit = |tx: TxRef| {
        with_ops(&*wallet, |ops| ops.commit_transaction(tx.clone(), BTreeMap::new(), vec![]))
    };
    lab.chain.refuse_broadcasts(Some("not now"));
    commit(pay(1, &[(OURS, 1)])).expect("commits");
    lab.chain.refuse_broadcasts(None);
    let before = lab.chain.broadcasts().len();
    vfs::fail(0, usize::MAX);
    commit(pay(2, &[(OURS, 2)])).expect_err("is not stored");
    assert_ne!(vfs::heal(), 0);
    let resent = with_ops(&*wallet, |ops| Ok(ops.resubmit(true, true))).expect("reads");
    assert_eq!((resent.len(), lab.chain.broadcasts().len()), (0, before));
}

/// What a payment changes, but for the state of the transactions, which depends on the chain.
fn kept(wallet: &LoadedWallet) -> State {
    let mut kept = state(wallet);
    kept.retain(|name, _| !matches!(name.as_str(), "last block" | "locator"));
    for (name, value) in &mut kept {
        if name.starts_with("tx ") {
            value.clear();
        }
    }
    let scripts = wallet.monitor_set().scripts.len();
    kept.insert("scripts".to_owned(), scripts.to_string());
    kept
}

/// A payment to an address that was not given out: the transaction, the moved pool, its new scripts
/// and the address book entries are there together or not at all.
#[test]
fn crash_a_block_that_moves_a_pool() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    let receive = ahead(&*wallet, Pool::External, KEYPOOL as usize);
    let change = ahead(&*wallet, Pool::Internal, KEYPOOL as usize);
    let first = kept(&service.loaded("w"));
    service.unload(wallet, None).expect("unloads");

    let mut scenario = Scenario::start(lab.files(), first);
    let wallet = load(&service, "w");
    for paid in [pay(1, &[(&receive[1], 7), (&change[2], 1)]), pay(2, &[(&receive[2], 8)])] {
        lab.chain.mine(vec![paid]);
        wallet.sync_with_chain().expect("syncs");
        scenario.acked(kept(&service.loaded("w")));
    }
    service.unload(wallet, None).expect("unloads");
    assert_eq!(
        scenario.states.iter().map(|state| &state["scripts"]).collect::<Vec<_>>(),
        ["9", "14", "15"]
    );

    scenario.crash("a block that moves a pool", |files| {
        let lab = Lab::of(files, ALL);
        // Without a service, whose load would top up.
        Ok(kept(&open(lab.root.path(), "w", KEYPOOL)))
    });
}
