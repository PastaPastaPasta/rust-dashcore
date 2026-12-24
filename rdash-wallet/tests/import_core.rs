//! `import-core` and `import-mnemonic` over wallets that Dash Core made: what the new wallet
//! holds is what `getbalances` and `listtransactions` said of the old one.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dash_params::{ChainParamsBuilder, Network, Release};
use dashd_wallet::{HdDefaults, Options, ServiceConfig, WalletService};
use dashd_wallet_api::{AddressInfo, IsMine, SecretBytes, Wallet, WalletLoader as _};
use rustix::termios::{InputModes, LocalModes, OptionalActions, tcgetattr, tcsetattr};
use serde_json::{Value, json};

/// As `sha256sum` prints it.
const BDB_WATCH_SHA256: &str = "8102fd797b182315629d030bbdce05a6fdb8d43fa4e945a8c7fce9e4ed19b82e";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../dash-coreimport/tests/data/wallet").join(name)
}

fn truth(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixture(&format!("{name}.json"))).unwrap()).unwrap()
}

fn start(home: &Path, args: &[&str], input: Stdio) -> Child {
    Command::new(env!("CARGO_BIN_EXE_rdash-wallet"))
        .arg(format!("-datadir={}", home.display()))
        .arg("-regtest")
        .args(args)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn tool(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = start(home, args, Stdio::piped());
    // One that refuses its arguments does not read this.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn done(output: Output) -> String {
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

fn refused(output: Output) -> String {
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "");
    assert_eq!(output.status.code(), Some(1));
    String::from_utf8(output.stderr).unwrap()
}

/// All that `getbalances` counts of the wallet's own coins and of the watch-only ones, in duffs.
fn balances(truth: &Value) -> [i64; 2] {
    let balances = &truth["rpc"]["getbalances"];
    ["mine", "watchonly"].map(|owner| {
        ["trusted", "untrusted_pending", "immature"]
            .iter()
            // Core leaves out what is watched where there is none.
            .map(|part| match &balances[owner] {
                Value::Null if owner == "watchonly" => 0,
                of_owner => of_owner[part].as_str().unwrap().replace('.', "").parse().unwrap(),
            })
            .sum()
    })
}

/// The same of a report.
fn unspent(report: &str) -> [i64; 2] {
    ["Unspent coins: ", "Unspent coins that are only watched: "].map(|label| {
        let line = report.lines().find_map(|line| line.strip_prefix(label));
        let Some(line) = line else {
            assert_ne!(label, "Unspent coins: ", "{report}");
            return 0;
        };
        let amount = line.split_once(", ").unwrap().1.strip_suffix(" DASH").unwrap();
        let (whole, part) = amount.split_once('.').unwrap();
        format!("{whole}{part:0<8}").parse().unwrap()
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn bytes(hex: &Value) -> Vec<u8> {
    let hex = hex.as_str().unwrap();
    (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap()).collect()
}

/// The part of `getaddressinfo` that is the wallet's own.
fn address_info(info: AddressInfo) -> Value {
    let mut shown = json!({
        "ismine": info.is_mine.contains(IsMine::SPENDABLE),
        "iswatchonly": info.is_mine.contains(IsMine::WATCH_ONLY),
        "solvable": info.solvable,
        "ischange": info.is_change,
        "labels": Vec::from_iter(info.label),
    });
    let mut add = |name: &str, value: Option<Value>| {
        if let Some(value) = value {
            shown[name] = value;
        }
    };
    add("timestamp", info.timestamp.map(Value::from));
    add(
        "hdchainid",
        info.hd_chain_id.map(|mut id| {
            id.reverse();
            hex(&id).into()
        }),
    );
    add("parent_desc", info.parent_descriptor.map(Value::from));
    shown
}

/// The new wallet, as a node without a chain loads it.
fn load(home: &Path, name: &str) -> Arc<dyn Wallet> {
    let params = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    let loader = WalletService::offline(ServiceConfig {
        params: Arc::new(params),
        datadir: home.join("regtest"),
        wallet_dir: None,
        wallet_arg_set: true,
        unsafe_sync: false,
        cross_chain: false,
        options: Arc::new(|_| Ok(Options::default())),
        backups: Arc::default(),
        keypool: 1000,
        hd: HdDefaults::default(),
        hd_later: None,
        signer: String::new(),
        coinjoin_enabled: false,
        coinjoin_rounds: Arc::default(),
    });
    let loaded = loader.load(name, None).unwrap();
    assert_eq!(loaded.warnings, Vec::<String>::new(), "{name}");
    loaded.wallet
}

/// The descriptor of an address, and since when it is watched. Where that is not known, Core wrote
/// 0 before v18, and has written 1 since.
fn source(info: &Value) -> (Option<&str>, Option<i64>) {
    (info["parent_desc"].as_str(), info["timestamp"].as_i64().map(|time| time.max(1)))
}

/// Every fact of the old wallet that dashd told, asked of the new one.
fn holds_what_core_said(home: &Path, name: &str, truth: &Value) {
    let rpc = &truth["rpc"];
    let outpoints = |coins: &Value| -> BTreeSet<(String, u64)> {
        let coins = coins.as_array().unwrap().iter();
        coins
            .map(|c| (c["txid"].as_str().unwrap().to_owned(), c["vout"].as_u64().unwrap()))
            .collect()
    };
    load(home, name)
        .with(&mut |ops| {
            for of_core in rpc["getaddressinfo"].as_array().unwrap() {
                let info = address_info(ops.address_info(&bytes(&of_core["scriptPubKey"])));
                for field in
                    ["ismine", "iswatchonly", "solvable", "ischange", "labels", "hdchainid"]
                {
                    assert_eq!(info.get(field), of_core.get(field), "{name}: {field} of {of_core}");
                }
                let (ours, cores) = (source(&info), source(of_core));
                match name {
                    // Two descriptors make each script, `combo()` and `pkh()` of the same keys.
                    // Core tells of the one that comes first in memory.
                    "desc-migrated" => {
                        let listed = rpc["listdescriptors"]["descriptors"].as_array().unwrap();
                        let known =
                            |d: &Value| ours == (d["desc"].as_str(), d["timestamp"].as_i64());
                        assert!(listed.iter().any(known), "{name}: {ours:?} of {of_core}");
                    }
                    // v23.1.0 wrote `'` where later versions write `h`.
                    "desc-weak" => {
                        let plain = |(text, time): (Option<&str>, _)| {
                            let text = text.unwrap().replace('\'', "h");
                            (text.split('#').next().unwrap().to_owned(), time)
                        };
                        assert_eq!(plain(ours), plain(cores), "{name}: {of_core}");
                    }
                    _ => assert_eq!(ours, cores, "{name}: {of_core}"),
                }
            }
            let mut labels = BTreeSet::new();
            ops.address_book(&mut |entry| labels.extend(entry.label.clone()));
            let of_core = rpc["listlabels"].as_array().unwrap().iter();
            assert_eq!(labels, of_core.map(|l| l.as_str().unwrap().to_owned()).collect(), "{name}");

            let locked: BTreeSet<_> = ops
                .locked_coins()
                .iter()
                .map(|c| (c.txid().to_string(), u64::from(c.index())))
                .collect();
            assert_eq!(locked, outpoints(&rpc["listlockunspent"]), "{name}");
            let mut unspent = BTreeSet::new();
            ops.unspent_outpoints(&mut |tx, vout| {
                unspent.insert((tx.txid().to_string(), u64::from(vout)));
            });
            assert!(unspent.is_superset(&outpoints(&rpc["listunspent"])), "{name}");
            assert!(unspent.is_superset(&locked), "{name}");

            assert_eq!(rpc["getwalletinfo"]["txcount"], ops.tx_count(), "{name}");
            let mut txs = BTreeSet::new();
            ops.txs_ordered(&mut |tx| txs.insert(tx.tx.txid().to_string()) || true);
            for tx in rpc["listtransactions"].as_array().unwrap() {
                assert!(txs.contains(tx["txid"].as_str().unwrap()), "{name}: {tx}");
            }
            Ok(())
        })
        .unwrap();
}

fn imports_as_core_tells_it(name: &str) {
    let home = tempfile::tempdir().unwrap();
    let truth = truth(name);
    let passphrase = truth["wallet_passphrase"].as_str().unwrap_or_default();
    let file = fixture(&format!("{name}.dat"));
    let before = std::fs::read(&file).unwrap();
    let wallet = format!("-wallet={name}");
    let args = [&wallet, "import-core", file.to_str().unwrap()];
    let report = done(tool(home.path(), &args, &format!("{passphrase}\n")));
    assert!(report.contains(&format!("\nWallet \"{name}\" is written.\n")), "{report}");
    assert_eq!(unspent(&report), balances(&truth), "{report}");
    holds_what_core_said(home.path(), name, &truth);
    if !passphrase.is_empty() {
        let wallet = load(home.path(), name);
        assert!(wallet.unlock(&SecretBytes::new(b"wrong".to_vec()), 60, false).is_err());
        wallet.unlock(&SecretBytes::new(passphrase.into()), 60, false).unwrap();
    }
    assert!(before == std::fs::read(&file).unwrap());
    assert_eq!(
        refused(tool(home.path(), &args, "")),
        format!("Error: there is a wallet \"{name}\" already\n")
    );
}

macro_rules! imports {
    ($($test:ident: $name:literal,)*) => {
        $(#[test]
        fn $test() {
            imports_as_core_tells_it($name);
        })*
    };
}

imports! {
    bdb_encrypted: "bdb-encrypted",
    bdb_hd: "bdb-hd",
    bdb_hdseed: "bdb-hdseed",
    bdb_mixed: "bdb-mixed",
    bdb_nonhd: "bdb-nonhd",
    bdb_nonhd_encrypted: "bdb-nonhd-encrypted",
    bdb_undone: "bdb-undone",
    bdb_watch: "bdb-watch",
    bdb_weak: "bdb-weak",
    desc_encrypted: "desc-encrypted",
    desc_migrated: "desc-migrated",
    desc_mixed: "desc-mixed",
    desc_mnemonic: "desc-mnemonic",
    desc_nomnemonic: "desc-nomnemonic",
    desc_watch: "desc-watch",
    desc_weak: "desc-weak",
    bdb_v16_hd: "bdb-v16-hd",
    bdb_v16_loose: "bdb-v16-loose",
    bdb_v17_hd: "bdb-v17-hd",
    bdb_v17_loose: "bdb-v17-loose",
    bdb_v18_hd: "bdb-v18-hd",
    bdb_v18_loose: "bdb-v18-loose",
    bdb_v19_hd: "bdb-v19-hd",
    bdb_v19_loose: "bdb-v19-loose",
    bdb_v20_hd: "bdb-v20-hd",
    bdb_v20_loose: "bdb-v20-loose",
    bdb_v21_hd: "bdb-v21-hd",
    bdb_v21_loose: "bdb-v21-loose",
    bdb_v22_hd: "bdb-v22-hd",
    bdb_v22_loose: "bdb-v22-loose",
    desc_v21_encrypted: "desc-v21-encrypted",
    desc_v21_open: "desc-v21-open",
    desc_v22_encrypted: "desc-v22-encrypted",
    desc_v22_open: "desc-v22-open",
}

/// What the tool says when `typed` is typed at its first prompt, and what the terminal showed.
/// `meanwhile` runs before the typing.
fn typed_at_a_prompt(
    home: &Path,
    args: &[&str],
    typed: &[u8],
    meanwhile: impl FnOnce(),
) -> (Output, String) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&screen).unwrap();
    unlockpt(&screen).unwrap();
    let name = ptsname(&screen, Vec::new()).unwrap().into_string().unwrap();
    let terminal = OpenOptions::new().read(true).write(true).open(name).unwrap();
    // As a terminal that shows UTF-8 sets it.
    let mut utf8 = tcgetattr(&terminal).unwrap();
    utf8.input_modes |= InputModes::IUTF8;
    tcsetattr(&terminal, OptionalActions::Now, &utf8).unwrap();
    let modes = || {
        let modes = tcgetattr(&terminal).unwrap();
        (modes.local_modes, modes.input_modes, format!("{:?}", modes.special_codes))
    };
    let before = modes();
    assert!(before.0.contains(LocalModes::ECHO));

    let mut screen = File::from(screen);
    let child = start(home, args, terminal.try_clone().unwrap().into());
    let begun = Instant::now();
    while modes().0.contains(LocalModes::ECHO) {
        assert!(begun.elapsed() < Duration::from_secs(60), "no prompt");
        std::thread::sleep(Duration::from_millis(5));
    }
    meanwhile();
    screen.write_all(typed).unwrap();
    let said = child.wait_with_output().unwrap();
    assert_eq!(modes(), before, "the terminal is as it was");
    // So that there is something to read.
    (&terminal).write_all(b"$").unwrap();
    let mut shown = Vec::new();
    while !shown.contains(&b'$') {
        assert!(begun.elapsed() < Duration::from_secs(120), "{shown:?}");
        let mut part = [0; 4096];
        let length = screen.read(&mut part).unwrap();
        shown.extend_from_slice(&part[..length]);
    }
    (said, String::from_utf8(shown).unwrap())
}

#[test]
fn a_terminal_shows_no_secret_and_is_left_as_it_was() {
    let home = tempfile::tempdir().unwrap();
    let args = ["-wallet=new", "-encrypt", "import-mnemonic"];
    let typed = |typed: &[u8]| {
        let (said, shown) = typed_at_a_prompt(home.path(), &args, typed, || ());
        assert_eq!(shown, "$");
        refused(said)
    };
    // Ctrl-C, Ctrl-\ and Ctrl-Z, none with the end of the line; and Ctrl-D.
    for key in [b"\x03", b"\x1c", b"\x1a"] {
        let said = typed(&[b"abandon ability", &key[..]].concat());
        assert_eq!(said, "Recovery phrase: \nError: interrupted\n");
    }
    assert_eq!(typed(b"\x04"), "Recovery phrase: \nError: no input for: Recovery phrase\n");
    let end = "Passphrase for the new wallet: \nThe same again: \nError: the passphrases differ\n";
    let phrase = "abandon ".repeat(11);
    let said = typed(format!("{phrase}about\n\nfirst\nsecond\n").as_bytes());
    assert!(said.ends_with(end), "{said}");
    // A line, a word and characters that are taken back.
    let said = typed(
        format!("wrong\x15{phrase}wrong \x17abou\u{e9}x\x7f\x7ft\r\rfirst\rfirst\u{e9}\r")
            .as_bytes(),
    );
    assert!(said.ends_with(end), "{said}");
}

#[test]
fn a_wallet_that_changes_meanwhile_is_not_imported() {
    let home = tempfile::tempdir().unwrap();
    let truth = truth("bdb-encrypted");
    let file = home.path().join("wallet.dat");
    std::fs::copy(fixture("bdb-encrypted.dat"), &file).unwrap();
    let args = ["-wallet=new", "import-core", file.to_str().unwrap()];
    let typed = format!("{}\n", truth["wallet_passphrase"].as_str().unwrap());
    let (said, _) = typed_at_a_prompt(home.path(), &args, typed.as_bytes(), || {
        let mut file = OpenOptions::new().append(true).open(&file).unwrap();
        file.write_all(&[0]).unwrap();
    });
    let said = refused(said);
    assert!(said.ends_with("wallet.dat changed while it was read\n"), "{said}");
    assert!(!home.path().join("regtest").exists());
}

/// How many of the addresses that Core made from the phrase the new wallet can spend from.
fn has_the_addresses_of_the_phrase(home: &Path, name: &str, truth: &Value) -> usize {
    let of_core = truth["rpc"]["getaddressinfo"].as_array().unwrap();
    let from_phrase = of_core.iter().filter(|info| info.get("hdkeypath").is_some());
    let mut count = 0;
    load(home, name)
        .with(&mut |ops| {
            for info in from_phrase.clone() {
                let script = bytes(&info["scriptPubKey"]);
                assert_eq!(ops.is_mine(&script), IsMine::SPENDABLE, "{info}");
                count += 1;
            }
            Ok(())
        })
        .unwrap();
    count
}

#[test]
fn a_phrase_imports_as_the_wallet_it_is_of() {
    let home = tempfile::tempdir().unwrap();
    for name in ["bdb-hd", "desc-mnemonic"] {
        let truth = truth(name);
        let text = |field: &str| truth[field].as_str().unwrap();
        let typed = format!("{}\n{}\n", text("mnemonic"), text("mnemonic_passphrase"));
        let wallet = format!("-wallet={name}");
        let args = [&wallet, "-birth=2014-12-01", "import-mnemonic"];
        let report = done(tool(home.path(), &args, &typed));
        assert!(report.starts_with(&format!("Wallet \"{name}\" is written.\n")), "{report}");
        assert_eq!(unspent(&report), [0, 0]);
        assert!(has_the_addresses_of_the_phrase(home.path(), name, &truth) > 6);
    }
}

#[test]
fn the_text_and_the_directory_of_a_wallet_import_too() {
    let home = tempfile::tempdir().unwrap();
    let truth = truth("bdb-hd");
    // `dash-wallet dump` writes all of a wallet, and `dumpwallet` its keys.
    let import = |name: &str, file: &Path| {
        let wallet = format!("-wallet={name}");
        let args = [&wallet, "import-core", file.to_str().unwrap()].map(str::to_owned);
        done(tool(home.path(), &args.each_ref().map(String::as_str), ""))
    };
    import("records", &fixture("bdb-hd.records"));
    holds_what_core_said(home.path(), "records", &truth);
    assert_eq!(unspent(&import("dump", &fixture("bdb-hd.dump"))), [0, 0]);
    has_the_addresses_of_the_phrase(home.path(), "dump", &truth);

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("wallet.dat");
    std::fs::copy(fixture("bdb-hd.dat"), &file).unwrap();
    let report = import("directory", directory.path());
    assert!(report.starts_with(&format!("Read {} (", file.display())), "{report}");
}

#[test]
fn a_new_passphrase_locks_the_wallet() {
    let home = tempfile::tempdir().unwrap();
    let file = fixture("bdb-nonhd.dat");
    let args = ["-wallet=new", "-encrypt", "import-core", file.to_str().unwrap()];
    done(tool(home.path(), &args, "first and second\n"));
    let wallet = load(home.path(), "new");
    let unlock = |passphrase: &str| wallet.unlock(&SecretBytes::new(passphrase.into()), 60, false);
    assert!(unlock("first").is_err());
    unlock("first and second").unwrap();

    let truth = truth("bdb-nonhd-encrypted");
    let file = fixture("bdb-nonhd-encrypted.dat");
    let args = ["-wallet=open", "-encrypt=0", "import-core", file.to_str().unwrap()];
    let old = format!("{}\n", truth["wallet_passphrase"].as_str().unwrap());
    let report = done(tool(home.path(), &args, &old));
    assert!(
        report.contains("  the wallet: it was encrypted, and the new one is not\n"),
        "{report}"
    );
    let wallet = load(home.path(), "open");
    let mut locks = Some(0);
    wallet
        .with(&mut |ops| {
            locks = ops.info().unlocked_until;
            Ok(())
        })
        .unwrap();
    assert_eq!(locks, None);
}

#[test]
fn a_report_says_what_is_imported_and_what_is_not() {
    let home = tempfile::tempdir().unwrap();
    let file = fixture("bdb-watch.dat");
    let args = ["-wallet=new", "import-core", file.to_str().unwrap()];
    let expected = format!(
        "Read {} (SHA-256 {BDB_WATCH_SHA256}), and left it as it was.\n\
         Wallet \"new\" is written.\n  \
         addresses: 2\n  \
         transactions: 10\n  \
         watched scripts: 3\n\
         Unspent coins: 0, 0.00 DASH\n\
         Unspent coins that are only watched: 8, 2502.25002925 DASH\n\
         The wallet has no secret keys: it watches these coins, and can spend none.\n\
         The node finds what is newer once it loads the wallet.\n",
        file.display()
    );
    assert_eq!(done(tool(home.path(), &args, "")), expected);
}

#[test]
fn what_cannot_be_imported_is_refused_before_anything_is_written() {
    let home = tempfile::tempdir().unwrap();
    let file = fixture("bdb-encrypted.dat");
    let file = file.to_str().unwrap();
    let watch = fixture("bdb-watch.dat");
    let watch = watch.to_str().unwrap();
    let missing = home.path().join("nothing");
    let cases: [(&[&str], &str); 15] = [
        (&["import-core", file], "name the new wallet with -wallet=<name>"),
        (&["-wallet=w", "import-core"], "import-core takes one argument: the wallet's file"),
        (&["-wallet=w", "import-core", file, file], "import-core takes one argument"),
        (&["-wallet=w", "import-mnemonic", "abandon"], "import-mnemonic takes no argument"),
        (&["-wallet=w", "-weakchecksum", "import-core", file], "-weakchecksum can only be used"),
        (&["-wallet=w", "-birth=today", "import-mnemonic"], "-birth=today: it is not YYYY-MM-DD"),
        (&["-wallet=w", "-mnemonicrules=x", "import-mnemonic"], "it is core or bip39"),
        (&["-wallet=w", "-birth=today", "import-core", file], "-birth can only be used"),
        (&["-wallet=w", "-encrypt=yes", "import-core", file], "-encrypt=yes: it is 0 or 1"),
        (&["-wallet=../w", "import-core", file], "leads out of the wallets' directory"),
        (&["-wallet=/w", "import-core", file], "leads out of the wallets' directory"),
        (&["-wallet=w", "-encrypt", "import-core", watch], "has no secret keys to encrypt"),
        (&["-wallet=w", "import-core", missing.to_str().unwrap()], "nothing: "),
        (&["-wallet=w", "import-core", file], "the passphrase is wrong"),
        (&["-wallet=w", "import-mnemonic"], "the phrase's checksum is wrong"),
    ];
    let typed = format!("{}\n\n", ["abandon"; 12].join(" "));
    for (args, text) in cases {
        let refusal = refused(tool(home.path(), args, &typed));
        assert!(refusal.starts_with("Error: ") && refusal.contains(text), "{refusal}");
        assert!(!refusal.contains("abandon"), "{refusal}");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0, "{refusal}");
    }

    // A directory of Dash Core's is not written to.
    std::fs::create_dir_all(home.path().join("regtest/evodb")).unwrap();
    let refusal = refused(tool(home.path(), &["-wallet=w", "import-core", file], ""));
    assert!(refusal.contains("Dash Core data directory"), "{refusal}");
    assert_eq!(std::fs::read_dir(home.path().join("regtest")).unwrap().count(), 1);
}
