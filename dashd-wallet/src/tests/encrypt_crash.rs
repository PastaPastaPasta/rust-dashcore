//! A power loss and an I/O error at every point of `encryptwallet` and of what an unlock and a new
//! passphrase write (WL2 design §17.3).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::sync::Arc;

use dash_sqlite_crash::image::{Files, Point, fingerprint};
use dash_sqlite_crash::vfs::{self, Event};
use dashd_wallet_api::{
    CreateOptions, LockState, SecretBytes, Wallet, WalletError, WalletLoader as _,
};
use rusqlite::Connection;

use super::crash::{Lab, Scenario};
use super::encrypt::{FIRST, SECOND, has, import_some, keystore, lock_state, needles, secret};
use super::{State, blank, create, create_keyed, encrypt_legacy, label, load, set_label, state};
use crate::WalletService;
use crate::db::tables::ALL;
use crate::keys::Kdf;

/// What [`opened`] says of a wallet that is not encrypted.
const NONE: &str = "none";

const NEW: &str = "wallet.dat.rdashd-new";
const OLD: &str = "wallet.dat.rdashd-old";

/// All that a wallet has once it is unlocked, and which passphrase opens it: exactly one.
fn opened(wallet: &dyn Wallet) -> Result<State, String> {
    let opens = match lock_state(wallet) {
        LockState::Unencrypted => vec![NONE],
        _ => [FIRST, SECOND]
            .into_iter()
            .filter(|passphrase| wallet.unlock(&secret(passphrase), 100, false).is_ok())
            .collect(),
    };
    let [opens] = opens[..] else {
        return Err(format!("opened by {opens:?}"));
    };
    let mut state = state(wallet);
    state.insert("passphrase".into(), opens.into());
    Ok(state)
}

/// `state` once `passphrase` opens the wallet.
fn opened_by(state: &State, passphrase: &str) -> State {
    let mut state = state.clone();
    state.insert("passphrase".into(), passphrase.into());
    state
}

/// The first file with one of `needles`.
fn leak<'a>(files: &'a Files, needles: &[Vec<u8>]) -> Option<&'a String> {
    let leaks = |bytes: &[u8]| needles.iter().any(|needle| has(bytes, needle));
    files.iter().find(|(_, bytes)| leaks(bytes)).map(|(name, _)| name)
}

/// Loads the wallet. No other file than its own and a journal that does not count may stay, and no
/// secret in clear when it is encrypted.
fn recover(lab: &Lab, needles: &[Vec<u8>]) -> Result<State, String> {
    let service = lab.service();
    let wallet = service.load("w", None).map_err(|e| e.to_string())?.wallet;
    let state = opened(&*wallet)?;
    service.unload(wallet, None).map_err(|e| e.to_string())?;
    let files = lab.files();
    if files.contains_key(NEW) || files.contains_key(OLD) {
        return Err(format!("files left: {:?}", files.keys()));
    }
    match leak(&files, needles) {
        Some(name) if state["passphrase"] != NONE => Err(format!("{name} has a secret")),
        _ => Ok(state),
    }
}

/// Makes a wallet that has all kinds of keys. It returns their secrets too.
type Make = fn(&WalletService) -> (Arc<dyn Wallet>, Vec<Vec<u8>>);

fn descriptors(service: &WalletService) -> (Arc<dyn Wallet>, Vec<Vec<u8>>) {
    let wallet = create_keyed(service, "w");
    import_some(&*wallet);
    (wallet, needles(&service.loaded("w")))
}

fn legacy(service: &WalletService) -> (Arc<dyn Wallet>, Vec<Vec<u8>>) {
    let wallet = encrypt_legacy::create_seeded(service);
    let needles = encrypt_legacy::needles(&*wallet);
    (wallet, needles)
}

fn chainless(service: &WalletService) -> (Arc<dyn Wallet>, Vec<Vec<u8>>) {
    let wallet = encrypt_legacy::create_chainless(service);
    let needles = encrypt_legacy::needles(&*wallet);
    (wallet, needles)
}

/// `encryptwallet` on a wallet, and a write after it.
fn encrypting(make: Make) -> (Scenario, Vec<Event>, Vec<Vec<u8>>) {
    let lab = Lab::new(ALL);
    let service = lab.service();
    let (wallet, needles) = make(&service);
    set_label(&*wallet, b"a", "one").expect("writes");
    let plain = opened(&*wallet).expect("reads");
    service.unload(wallet, None).expect("unloads");
    assert!(leak(&lab.files(), &needles).is_some());

    let mut scenario = Scenario::start(lab.files(), plain.clone());
    let wallet = load(&service, "w");
    wallet.encrypt(&secret(FIRST)).expect("encrypts");
    scenario.acked(opened_by(&plain, FIRST));
    assert_eq!(opened(&*wallet).as_ref(), scenario.states.last().ok_or(&String::new()));
    set_label(&*wallet, b"a", "two").expect("writes");
    scenario.acked(opened(&*wallet).expect("reads"));
    service.unload(wallet, None).expect("unloads");
    let log = vfs::stop();
    assert_eq!(lab.files().into_keys().collect::<Vec<_>>(), ["wallet.dat"]);
    (scenario, log, needles)
}

#[test]
fn crash_encrypt() {
    crash_while_encrypting("encrypt", descriptors);
}

#[test]
fn crash_encrypt_legacy() {
    crash_while_encrypting("encrypt legacy", legacy);
}

fn crash_while_encrypting(name: &str, make: Make) {
    let _serial = vfs::serial();
    let (scenario, log, needles) = encrypting(make);
    let is_ack = |event: &Event| matches!(event, Event::Acked { .. });
    let returned = log.iter().position(is_ack).expect("it returned") + 1;
    for (at, event) in log.iter().enumerate() {
        if let Event::Write {
            file,
            data,
            ..
        } = event
        {
            let clean = !needles.iter().any(|needle| has(data, needle));
            assert!(clean || !(file.starts_with(NEW) || at >= returned), "event {at}: {file}");
        }
    }
    let removed = |event: &Event| matches!(event, Event::Delete { file } if file == OLD);
    let removed = log.iter().position(removed).expect("the old file goes");
    let point = Point::new(&scenario.base, &log, removed);
    let without_unsynced = point.choice_where(|_, sector| sector.is_none());
    let old = &point.image(&without_unsynced)[OLD];
    assert!(old.iter().all(|byte| *byte == 0), "it is overwritten for good first");
    for at in returned..=log.len() {
        let point = Point::new(&scenario.base, &log, at);
        for choice in point.sampled(16, 16, 16, at as u64) {
            assert_eq!(leak(&point.image(&choice), &needles), None, "a crash after event {at}");
        }
    }
    scenario.crash_log(name, log, |files| recover(&Lab::of(files, ALL), &needles));
}

/// The rollback journal has old pages of the file, and goes with it.
#[test]
fn the_journal_is_overwritten() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    import_some(&*wallet);
    let needles = needles(&service.loaded("w"));
    let base = lab.files();
    let journal = "wallet.dat-journal";
    assert!(needles.iter().any(|needle| has(&base[journal], needle)));
    vfs::start();
    wallet.encrypt(&secret(FIRST)).expect("encrypts");
    let log = vfs::stop();
    let removed = |event: &Event| matches!(event, Event::Delete { file } if file == journal);
    let removed = log.iter().position(removed).expect("it goes");
    let point = Point::new(&base, &log, removed);
    let without_unsynced = point.choice_where(|_, sector| sector.is_none());
    assert!(point.image(&without_unsynced)[journal].iter().all(|byte| *byte == 0));
    set_label(&*wallet, b"a", "after").expect("writes");
    service.unload(wallet, None).expect("unloads");
    assert_eq!(label(&*load(&lab.service(), "w"), b"a").as_deref(), Some("after"));
}

/// A crash while a load finishes what a crash of `encryptwallet` left.
#[test]
fn crash_double() {
    let _serial = vfs::serial();
    let (scenario, log, needles) = encrypting(descriptors);
    let (mut kinds, mut outcomes, mut loads) = (HashSet::new(), BTreeMap::new(), 0);
    for at in 0..=log.len() {
        let point = Point::new(&scenario.base, &log, at);
        for choice in point.sampled(2, 0, 0, 0) {
            let files = point.image(&choice);
            // One of each set of files of some length whose start is there or not.
            let kind = |(name, bytes): (&String, &Vec<u8>)| {
                (name.clone(), bytes.len(), bytes.iter().take(16).all(|byte| *byte == 0))
            };
            let kind: Vec<_> = files.iter().map(kind).collect();
            let left = files.keys().any(|name| name == NEW || name == OLD);
            if !left || !kinds.insert(kind) {
                continue;
            }
            vfs::start();
            let state = recover(&Lab::of(Some(&files), ALL), &needles);
            let log = vfs::stop();
            let state = state.unwrap_or_else(|e| panic!("a crash after event {at}: {e}"));
            let names: Vec<_> = files.keys().cloned().collect();
            *outcomes.entry((names, state["passphrase"].clone())).or_insert(0) += 1;
            let mut known = HashSet::new();
            for again in 0..=log.len() {
                let point = Point::new(&files, &log, again);
                for choice in point.sampled(2, 2, 2, again as u64) {
                    let files = point.image(&choice);
                    if known.insert(fingerprint(&files)) {
                        let found = recover(&Lab::of(Some(&files), ALL), &needles);
                        assert_eq!(found.as_ref(), Ok(&state), "crashes after {at} and {again}");
                        loads += 1;
                    }
                }
            }
        }
    }
    println!("{loads} loads after a second crash; {outcomes:?}");
    let old = |names: &[&str], passphrase: &str| {
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        outcomes.contains_key(&(names, passphrase.to_owned()))
    };
    assert!(old(&["wallet.dat", NEW], NONE));
    assert!(old(&[NEW, OLD], FIRST));
    assert!(old(&["wallet.dat", OLD], FIRST));
}

/// An encrypted wallet on disk, and what it has.
fn encrypted_lab() -> (Lab, State) {
    let lab = Lab::new(ALL);
    let service = lab.service();
    let wallet = create_keyed(&service, "w");
    import_some(&*wallet);
    wallet.encrypt(&secret(FIRST)).expect("encrypts");
    let state = opened(&*wallet).expect("opens");
    service.unload(wallet, None).expect("unloads");
    (lab, state)
}

#[test]
fn crash_change_passphrase() {
    let _serial = vfs::serial();
    let (lab, first) = encrypted_lab();
    let service = lab.service();
    let mut scenario = Scenario::start(lab.files(), first.clone());
    let wallet = load(&service, "w");
    wallet.change_passphrase(&secret(FIRST), &secret(SECOND)).expect("changes");
    scenario.acked(opened_by(&first, SECOND));
    wallet.unlock(&secret(SECOND), 100, false).expect("unlocks");
    wallet.change_passphrase(&secret(SECOND), &secret(FIRST)).expect("changes it back");
    let mut last = first;
    last.insert("changed".into(), "twice".into());
    scenario.acked(last.clone());
    service.unload(wallet, None).expect("unloads");
    // The two states that the first one opens are told apart by the row, which has a new salt.
    let rows = [scenario.base["wallet.dat"].clone(), lab.files()["wallet.dat"].clone()];
    assert_ne!(rows[0], rows[1]);
    let first_row = {
        let lab = Lab::of(Some(&scenario.base), ALL);
        keystore(lab.root.path())
    };
    scenario.crash("a new passphrase", |files| {
        let lab = Lab::of(files, ALL);
        let mut state = recover(&lab, &[])?;
        if state["passphrase"] == FIRST && keystore(lab.root.path()) != first_row {
            state.insert("changed".into(), "twice".into());
        }
        Ok(state)
    });
}

#[test]
fn crash_kdf_upgrade() {
    let _serial = vfs::serial();
    let (mut lab, state) = encrypted_lab();
    lab.kdf = Kdf::stronger;
    let with_row = |lab: &Lab, mut state: State| {
        state.insert("keystore".into(), format!("{:?}", keystore(lab.root.path())));
        state
    };
    let service = lab.service();
    let first = with_row(&lab, state.clone());
    let mut scenario = Scenario::start(lab.files(), first);
    let wallet = load(&service, "w");
    wallet.unlock(&secret(FIRST), 100, false).expect("unlocks");
    vfs::acked(1, true);
    service.unload(wallet, None).expect("unloads");
    scenario.states.push(with_row(&lab, state));
    assert_ne!(scenario.states[0], scenario.states[1]);
    scenario.crash("an upgrade of the derivation", |files| {
        let lab = Lab::of(files, ALL);
        let state = recover(&lab, &[])?;
        Ok(with_row(&lab, state))
    });
}

/// What `files` becomes, and the passphrase that opens it.
#[test]
fn recovery_with_an_old_file() {
    recover_with_an_old_file(descriptors, &[("sealed", "source, key_id")]);
}

#[test]
fn recovery_with_an_old_file_of_a_legacy_wallet() {
    recover_with_an_old_file(legacy, &[("sealed", "source, key_id"), ("imported", "script")]);
}

/// `tables`: those with its secret keys.
fn recover_with_an_old_file(make: Make, tables: &[(&str, &str)]) {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let (wallet, needles) = make(&service);
    let state = opened(&*wallet).expect("reads");
    service.unload(wallet, None).expect("unloads");
    let plain = lab.files().remove("wallet.dat").expect("a wallet");
    let journal = hot_journal(&lab);
    assert!(needles.iter().any(|needle| has(&journal, needle)));
    let wallet = load(&service, "w");
    wallet.encrypt(&secret(FIRST)).expect("encrypts");
    service.unload(wallet, None).expect("unloads");
    let encrypted = lab.files().remove("wallet.dat").expect("a wallet");
    let other = {
        let lab = Lab::new(ALL);
        let service = lab.service();
        let wallet = create(&service, "w");
        wallet.encrypt(&secret(FIRST)).expect("encrypts");
        service.unload(wallet, None).expect("unloads");
        lab.files().remove("wallet.dat").expect("a wallet")
    };
    let zero = vec![0; plain.len()];
    let mut damaged = encrypted.clone();
    damaged[4096..].fill(0);
    let mut old_damaged = plain.clone();
    old_damaged[4096..].fill(0);
    // Its wipe had begun.
    let mut old_begun = plain.clone();
    old_begun[..512].fill(0);
    let without_one = |(table, key): &(&str, &str)| {
        let file = lab.root.path().join("fewer");
        fs::write(&file, &encrypted).expect("writes");
        let conn = Connection::open(&file).expect("opens");
        let first = format!("(SELECT {key} FROM {table} LIMIT 1)");
        let deleted = conn.execute(&format!("DELETE FROM {table} WHERE ({key}) = {first}"), ());
        assert_eq!(deleted, Ok(1), "{table}");
        drop(conn);
        fs::read(&file).expect("reads")
    };
    let fewer: Vec<_> = tables.iter().map(without_one).collect();
    let mut foreign = encrypted.clone();
    foreign[68..72].fill(0);

    let files = |parts: &[(&str, &Vec<u8>)]| -> Files {
        parts.iter().map(|(name, bytes)| ((*name).to_owned(), (*bytes).clone())).collect()
    };
    for (left, passphrase) in [
        (files(&[(OLD, &plain)]), NONE),
        (files(&[(OLD, &plain), (NEW, &encrypted)]), FIRST),
        (files(&[(OLD, &plain), (NEW, &encrypted), ("wallet.dat-journal", &journal)]), FIRST),
        (files(&[(OLD, &plain), ("wallet.dat", &encrypted)]), FIRST),
        (files(&[(OLD, &zero), ("wallet.dat", &encrypted)]), FIRST),
        (files(&[(OLD, &old_begun), ("wallet.dat", &encrypted)]), FIRST),
        (files(&[(OLD, &plain), ("wallet.dat", &encrypted), (NEW, &zero)]), FIRST),
        (files(&[(NEW, &encrypted), ("wallet.dat", &plain)]), NONE),
        (files(&[(NEW, &zero), ("wallet.dat", &plain)]), NONE),
    ] {
        let names: Vec<_> = left.keys().collect();
        let found = recover(&Lab::of(Some(&left), ALL), &needles);
        assert_eq!(found, Ok(opened_by(&state, passphrase)), "{names:?}");
    }
    // The old file has the only copy of the keys then.
    let bad = [&damaged, &Vec::new(), &zero, &other, &plain, &foreign];
    let bad = bad.into_iter().chain(&fewer).map(|bad| (&plain, bad));
    for (old, bad) in bad.chain([(&old_damaged, &encrypted)]) {
        for name in [NEW, "wallet.dat"] {
            let lab = Lab::of(Some(&files(&[(OLD, old), (name, bad)])), ALL);
            for _ in 0..2 {
                lab.service().load("w", None).map(drop).expect_err("is not the wallet");
                assert_eq!(lab.files().get(OLD), Some(old));
            }
        }
    }
}

/// A journal that would put pages of the wallet in `lab` back.
fn hot_journal(lab: &Lab) -> Vec<u8> {
    let dir = lab.root.path().join("w");
    let conn = Connection::open(dir.join("wallet.dat")).expect("opens");
    conn.execute_batch(
        "PRAGMA cache_size = 1;
         BEGIN;
         UPDATE keystore SET core = zeroblob(length(core));
         UPDATE sealed SET pubkey = x'';
         UPDATE imported SET birth = birth + 1;
         CREATE TABLE more (value BLOB);
         INSERT INTO more VALUES (zeroblob(1000000));",
    )
    .expect("writes");
    let journal = fs::read(dir.join("wallet.dat-journal")).expect("a journal");
    assert!(!journal[..8].iter().all(|byte| *byte == 0), "it counts");
    conn.execute_batch("ROLLBACK").expect("rolls back");
    journal
}

/// A wallet that is made with a passphrase is never on the disk without it.
#[test]
fn no_secret_is_written_with_a_passphrase() {
    let _serial = vfs::serial();
    let lab = Lab::new(ALL);
    let service = lab.service();
    let options = |options| CreateOptions {
        passphrase: Some(secret(FIRST)),
        ..options
    };
    vfs::start();
    let keyed = service.create("w", options(CreateOptions::default())).expect("creates").wallet;
    keyed.unlock(&secret(FIRST), 100, false).expect("unlocks");
    import_some(&*keyed);
    keyed.change_passphrase(&secret(FIRST), &secret(SECOND)).expect("changes");
    let needles = needles(&service.loaded("w"));
    service.unload(keyed, None).expect("unloads");
    let written = |event: &Event| match event {
        Event::Write {
            data,
            ..
        } => needles.iter().any(|needle| has(data, needle)),
        _ => false,
    };
    let log = vfs::stop();
    assert!(log.iter().any(|event| matches!(event, Event::Write { .. })));
    assert!(!log.iter().any(written));
}

fn sorted(outcomes: &mut BTreeMap<String, u32>, outcome: String) {
    *outcomes.entry(outcome).or_insert(0) += 1;
}

/// Every call that changes the disk fails in turn, once or from there on: the wallet that goes on
/// is the one that a load finds.
#[test]
fn io_error_encrypt() {
    faults_while_encrypting(descriptors, false);
}

#[test]
fn io_error_encrypt_legacy() {
    faults_while_encrypting(legacy, false);
}

#[test]
fn io_error_encrypt_and_replace_the_pool() {
    faults_while_encrypting(chainless, true);
}

fn faults_while_encrypting(make: Make, new_pool: bool) {
    let _serial = vfs::serial();
    for times in [1, usize::MAX] {
        let mut outcomes = BTreeMap::new();
        for skip in 0.. {
            let lab = Lab::new(ALL);
            let service = lab.service();
            let (wallet, needles) = make(&service);
            let plain = opened(&*wallet).expect("reads");
            vfs::fail(skip, times);
            let done = wallet.encrypt(&secret(FIRST));
            let failed = vfs::heal();
            let encrypted = lock_state(&*wallet) != LockState::Unencrypted;
            assert_ne!(lock_state(&*wallet), LockState::Unlocked);
            let write = set_label(&*wallet, b"b", "after");
            let lost = match &done {
                Ok(()) => {
                    assert!(encrypted);
                    false
                }
                Err(WalletError::EncryptionFailed(text)) => {
                    let text_says = text.contains("The wallet is encrypted, but its file from");
                    assert_eq!(encrypted, text_says, "{text}");
                    false
                }
                Err(e) => {
                    assert!(matches!(e, WalletError::Database(_)), "{e}");
                    assert_eq!(write.as_ref(), Err(e), "nothing works until it is loaded again");
                    true
                }
            };
            service.unload(wallet, None).expect("unloads");
            let found = recover(&lab, &needles).expect("loads");
            let by = found["passphrase"].clone();
            if !lost {
                write.expect("it goes on");
                assert_eq!(by == FIRST, encrypted, "{skip}: {done:?}");
                assert_eq!(label(&*load(&lab.service(), "w"), b"b").as_deref(), Some("after"));
            } else if !new_pool {
                assert_eq!(found, opened_by(&plain, &by));
            }
            let outcome = done.err().map_or("done".to_owned(), |e| e.code().to_string());
            // One fault is made good, but in the write that fills the new pool.
            assert!(times > 1 || !lost || new_pool && by == FIRST, "{skip}: {outcome}");
            sorted(&mut outcomes, format!("{outcome}, then {by}"));
            if failed == 0 {
                break;
            }
        }
        println!("{times} faults: {outcomes:?}");
        assert!(outcomes.len() > 2, "{outcomes:?}");
    }
}

#[test]
fn io_error_change_passphrase() {
    let _serial = vfs::serial();
    let try_both = |wallet: &dyn Wallet| {
        let opens = |passphrase: &SecretBytes| wallet.unlock(passphrase, 100, false);
        [FIRST, SECOND].map(|passphrase| opens(&secret(passphrase)).is_ok())
    };
    for times in [1, usize::MAX] {
        let mut outcomes = BTreeMap::new();
        for skip in 0.. {
            let (lab, _) = encrypted_lab();
            let service = lab.service();
            let wallet = load(&service, "w");
            vfs::fail(skip, times);
            let changed = wallet.change_passphrase(&secret(FIRST), &secret(SECOND));
            let failed = vfs::heal();
            let in_memory = try_both(&*wallet);
            service.unload(wallet, None).expect("unloads");
            let on_disk = try_both(&*load(&service, "w"));
            match changed {
                Ok(()) => assert_eq!((in_memory, on_disk), ([false, true], [false, true])),
                Err(e) => {
                    assert!(matches!(e, WalletError::Database(_)), "{e}");
                    assert_eq!(in_memory, [false, false], "it has to be loaded again");
                    assert_ne!(on_disk[0], on_disk[1], "exactly one opens it");
                }
            }
            sorted(&mut outcomes, format!("{on_disk:?}"));
            if failed == 0 {
                break;
            }
        }
        println!("{times} faults: {outcomes:?}");
        assert!(outcomes.contains_key("[true, false]"));
    }
}

/// A wallet that cannot be made with a passphrase is not made without one.
#[test]
fn io_error_create_with_a_passphrase() {
    let _serial = vfs::serial();
    for skip in 0.. {
        let lab = Lab::new(ALL);
        let service = lab.service();
        let options = CreateOptions {
            passphrase: Some(secret(FIRST)),
            ..blank()
        };
        vfs::fail(skip, 1);
        let created = service.create("w", options);
        if vfs::heal() == 0 {
            created.expect("creates");
            break;
        }
        if let Ok(created) = created {
            assert_eq!(lock_state(&*created.wallet), LockState::Locked);
        }
    }
}
