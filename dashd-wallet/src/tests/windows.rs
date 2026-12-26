//! What only Windows does with a wallet's files.

use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dashd_wallet_api::SecretBytes;
use rusqlite::Connection;

use super::{create, params, service};
use crate::db::fs::{WalletFs as _, open_sole};
use crate::db::tables::ALL;
use crate::db::{OsFs, Storage};

fn icacls(args: &[&str]) -> String {
    let done = Command::new("icacls").args(args).output().expect("runs");
    let text = String::from_utf8_lossy(&done.stdout).into_owned();
    format!("{text}{}", String::from_utf8_lossy(&done.stderr))
}

fn count(conn: &Connection) -> String {
    let check: rusqlite::Result<String> =
        conn.query_row("PRAGMA integrity_check", (), |r| r.get(0));
    let rows: rusqlite::Result<i64> =
        conn.query_row("SELECT count(*) FROM keystore", (), |r| r.get(0));
    format!("integrity {check:?}, keystore rows {rows:?}")
}

/// Another program has the wallet open with a transaction under way when its file is to be replaced.
#[test]
fn probe_replace_under_another_program() {
    for foreign in ["nothing", "transaction", "journal"] {
        let dir = tempfile::tempdir().expect("a directory");
        let w = dir.path().join("w");
        let storage = Storage::new(&params(), Arc::new(OsFs), ALL, false);
        let fill = |tx: &rusqlite::Transaction<'_>| {
            tx.execute_batch("CREATE TABLE more (v); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) INSERT INTO more SELECT randomblob(200) FROM n;")
        };
        let lock = storage.create(&w, fill).expect("creates").into_lock().expect("its lock");
        let (file, journal) = (w.join("wallet.dat"), w.join("wallet.dat-journal"));
        let before = fs::read(&file).expect("reads");
        storage
            .write_successor(&w, &lock, fill, |_| Ok(()))
            .unwrap_or_else(|e| panic!("{}", e.text));
        let other = Connection::open(&file).expect("opens");
        let mut kept = None;
        match foreign {
            "transaction" => {
                // Its pages go to the file before the commit, so the journal is needed.
                other.execute_batch("PRAGMA cache_size = 1; PRAGMA cache_spill = 1; BEGIN IMMEDIATE; UPDATE more SET v = randomblob(200);").expect("writes");
            }
            "journal" => {
                fs::write(&journal, b"notes of somebody").expect("writes");
                kept = Some(
                    OpenOptions::new().read(true).share_mode(3).open(&journal).expect("opens"),
                );
            }
            _ => {}
        }
        let read = || fs::read(&journal).map(|b| (b.len(), b.iter().filter(|b| **b != 0).count()));
        let was = read();
        let done = storage.replace(&w, &lock).map_err(|e| e.text);
        let now = read();
        // The machine stops here: what is on the disk is all there is.
        let left = dir.path().join("left");
        fs::create_dir(&left).expect("creates");
        fs::copy(&file, left.join("wallet.dat"))
            .map(drop)
            .unwrap_or_else(|e| println!("PROBE copy {e}"));
        if journal.exists() {
            fs::copy(&journal, left.join("wallet.dat-journal"))
                .map(drop)
                .unwrap_or_else(|e| println!("PROBE copy {e}"));
        }
        let after = Connection::open(left.join("wallet.dat")).map(|c| count(&c));
        println!(
            "PROBE H1 {foreign}: replace {done:?}; journal (len, nonzero) {was:?} -> {now:?}; file unchanged {}; after a stop: {after:?}",
            fs::read(&file).is_ok_and(|b| b == before)
        );
        drop((other, kept));
    }
}

/// Somebody puts a second name of a file that he may not write to, or a link to it, under a name that
/// is wiped.
#[test]
fn probe_race_of_a_reserved_name() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = |name: &str| dir.path().join(name);
    let (victim, name, own) = (path("victim"), path("wallet.dat-journal"), path("own"));
    let content = vec![7u8; 4096];
    fs::write(&victim, &content).expect("writes");
    let stop = AtomicBool::new(false);
    let (mut opened, mut refused, mut hurt) = (0, 0, 0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let _ = fs::write(&own, [1; 4096]);
                let _ = fs::rename(&own, &name);
                let _ = fs::remove_file(&name);
                let _ = fs::hard_link(&victim, &name);
                let _ = fs::remove_file(&name);
            }
        });
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            match open_sole(&name) {
                Ok(file) => {
                    opened += 1;
                    let _ = OsFs.overwrite_zero(&name, &file, u64::MAX);
                }
                Err(_) => refused += 1,
            }
            if fs::read(&victim).is_ok_and(|now| now != content) {
                hurt += 1;
                fs::write(&victim, &content).expect("writes");
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!(
        "PROBE H2: opened {opened}, refused {refused}, the other file was changed {hurt} times"
    );
}

#[test]
fn probe_access_lists() {
    let (dir, service) = service();
    let shown = |name: &str, path: &Path| {
        println!("PROBE M2 {name}:\n{}", icacls(&[path.to_str().expect("UTF-8")]));
    };
    icacls(&[dir.path().to_str().expect("UTF-8"), "/grant", "*S-1-1-0:(OI)(CI)R"]);
    shown("directory", dir.path());
    let wallet = create(&service, "w");
    let file = dir.path().join("w/wallet.dat");
    shown("new wallet", &file);
    let user = std::env::var("USERNAME").expect("a name");
    println!(
        "PROBE M2 set: {}",
        icacls(&[
            file.to_str().expect("UTF-8"),
            "/inheritance:r",
            "/grant:r",
            &format!("{user}:F")
        ])
    );
    shown("before encryptwallet", &file);
    wallet.encrypt(&SecretBytes::new(b"pass".to_vec())).expect("encrypts");
    shown("after encryptwallet", &file);
    let copy = dir.path().join("copy.dat");
    wallet.backup(&copy).expect("backs up");
    icacls(&[copy.to_str().expect("UTF-8"), "/inheritance:r", "/grant:r", &format!("{user}:F")]);
    shown("backup before", &copy);
    wallet.backup(&copy).expect("backs up");
    shown("backup again", &copy);
}
