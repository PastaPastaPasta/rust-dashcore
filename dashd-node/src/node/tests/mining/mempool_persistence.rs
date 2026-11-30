use std::fs;

use dash_coreimport::netstate::mempool;
use dashd_mempool::api::MempoolHandle;
use dashd_mining::MiningSafety;

use super::*;

fn boot(dir: &Path, args: &[&str]) -> (Node, Lines) {
    let (mut node, lines, errors) = start(dir, args);
    assert!(node.app_init_early() && node.app_init_main(), "{:?}", errors.lock().unwrap());
    assert!(node.steps.join_import());
    (node, lines)
}

#[test]
fn mempool_round_trip_keeps_entry_time_deltas_and_initial_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("regtest/mempool.dat");
    let (mut first, table, coins) = matured(dir.path(), &["-mocktime=1800000000"]);
    let pooled = spend(coins[0], 5000);
    let old = spend(coins[1], 5000);
    accept(&first, &pooled);
    let absent = TxHash::from([7; 32]);
    let pool = first.mempool().unwrap().pool();
    pool.prioritise(&pooled.txid(), 17);
    pool.prioritise(&absent, -23);
    pool.add_unbroadcast_tx(pooled.txid());
    let time = pool.info(&pooled.txid()).unwrap().time;
    drop(table);
    first.shutdown();
    drop(first);
    assert!(!dir.path().join("mempool.dat").exists());
    let file = fs::read(&path).unwrap();
    let snapshot = mempool::parse(&file).unwrap();
    assert_eq!(snapshot.txs.len(), 1);
    assert_eq!(snapshot.deltas.len(), 1);
    assert_eq!(snapshot.deltas[absent.as_bytes()], -23);

    let restart_time = time + 600;
    let mocktime = format!("-mocktime={restart_time}");
    let args = ["-acceptnonstdtxn", &mocktime];
    let (mut node, lines) = boot(dir.path(), &args);
    let pool = node.mempool().unwrap().pool();
    let entry = pool.info(&pooled.txid()).unwrap();
    assert_eq!((entry.time, entry.fee_delta), (time, 17));
    assert_eq!(pool.read().deltas()[&absent], -23);
    assert!(pool.is_unbroadcast_tx(&pooled.txid()));
    let (signals, first_seen) = node.first_seen.as_ref().unwrap();
    signals.sync(&mut dashd_chainstate::chain::Blocking).unwrap();
    let mining = MiningFirstSeen::new(Arc::clone(first_seen));
    assert!(mining.is_tx_safe_for_mining(&pooled.txid()));
    node.clock.set_mocktime(restart_time - 1);
    assert!(!mining.is_tx_safe_for_mining(&pooled.txid()));
    node.clock.set_mocktime(restart_time);

    let below_relay_fee = spend(coins[2], 1);
    let records = [
        (pooled.core_serialize(), time, 0),
        (below_relay_fee.core_serialize(), time, 0),
        (old.core_serialize(), restart_time - pool.read().options().expiry_secs, 4),
    ];
    let mut bytes = Vec::new();
    mempool::write_records(&mut bytes, records.into_iter(), std::iter::empty()).unwrap();
    mempool::write_unbroadcast(&mut bytes, [*absent.as_bytes(), [8; 32]].into_iter()).unwrap();
    fs::write(&path, bytes).unwrap();
    node.mempool().unwrap().load(&path, &node.shutdown, node.ui.logger());
    assert!(!pool.read().exists(&below_relay_fee.txid()));
    assert!(!pool.read().exists(&old.txid()));
    assert_eq!(pool.read().deltas()[&old.txid()], 4);
    assert!(!pool.is_unbroadcast_tx(&absent));
    assert!(has(
        &lines,
        "Imported mempool transactions from disk: 0 succeeded, 1 failed, 1 expired, 1 already there, 2 waiting for initial broadcast\n"
    ));
    node.shutdown();
    drop(node);

    // Cut the original dump inside its delta map, after the complete transaction record.
    fs::write(&path, &file[..16 + snapshot.txs[0].raw.len() + 16 + 1 + 32]).unwrap();
    let (node, lines) = boot(dir.path(), &args);
    assert!(node.mempool().unwrap().load_tried());
    let pool = node.mempool().unwrap().pool();
    assert_eq!(pool.info(&pooled.txid()).unwrap().fee_delta, 17);
    assert!(!pool.read().deltas().contains_key(&absent));
    assert!(!pool.is_unbroadcast_tx(&pooled.txid()));
    assert!(has(&lines, "Failed to deserialize mempool data on disk:"));
    assert!(!has(&lines, "Imported mempool transactions from disk:"));
}

#[test]
fn missing_mempool_and_failed_dump_allow_start_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (mut node, lines) = boot(dir.path(), &[]);
    assert!(node.mempool().unwrap().load_tried());
    assert!(has(&lines, "Failed to open mempool file from disk. Continuing anyway.\n"));
    let net = dir.path().join("regtest");
    fs::write(net.join("mempool.dat"), b"previous").unwrap();
    fs::create_dir(net.join("mempool.dat.new")).unwrap();
    node.shutdown();
    assert_eq!(fs::read(net.join("mempool.dat")).unwrap(), b"previous");
    assert!(lines.lock().unwrap().iter().any(|s| s.contains("Failed to dump mempool:") && s.ends_with(". Continuing anyway.\n")));
    assert!(has(&lines, "Shutdown: done"));
}

#[test]
fn mempool_header_errors_and_versions_have_distinct_logs() {
    let dir = tempfile::tempdir().unwrap();
    let net = dir.path().join("regtest");
    fs::create_dir(&net).unwrap();
    for (word, malformed) in [(2_u64, false), (1, true)] {
        fs::write(net.join("mempool.dat"), word.to_le_bytes()).unwrap();
        let (node, lines) = boot(dir.path(), &[]);
        assert!(node.mempool().unwrap().load_tried());
        assert_eq!(has(&lines, "Failed to deserialize mempool data on disk:"), malformed);
        assert!(!has(&lines, "mempool transactions from disk"));
    }
}

#[test]
fn disabled_mempool_persistence_skips_both_io_slots() {
    let dir = tempfile::tempdir().unwrap();
    let net = dir.path().join("regtest");
    fs::create_dir(&net).unwrap();
    let path = net.join("mempool.dat");
    let mut bytes = Vec::new();
    mempool::write_records(
        &mut bytes,
        std::iter::empty::<(&[u8], i64, i64)>(),
        [([9; 32], 37)].into_iter(),
    )
    .unwrap();
    mempool::write_unbroadcast(&mut bytes, std::iter::empty()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let (mut node, lines) = boot(dir.path(), &["-persistmempool=0"]);
    assert!(node.mempool().unwrap().load_tried());
    assert!(node.mempool().unwrap().pool().read().deltas().is_empty());
    node.shutdown();
    assert!(!has(&lines, "mempool transactions from disk"));
    assert!(!has(&lines, "Dumped mempool:"));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn savemempool_dumps_the_network_file_with_or_without_persistence() {
    for args in [&[][..], &["-persistmempool=0"][..]] {
        let dir = tempfile::tempdir().unwrap();
        let (mut node, table, coins) = matured(dir.path(), args);
        let tx = spend(coins[0], 5_000);
        accept(&node, &tx);
        let path = dir.path().join("regtest/mempool.dat");
        let reply = crate::chain::tests::rpc(&table, "savemempool", "[]").expect("saved");
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply, serde_json::json!({ "filename": path.to_str().unwrap() }));
        let bytes = fs::read(&path).unwrap();
        let dump = mempool::parse(&bytes).unwrap();
        assert_eq!(dump.txs[0].txid, *tx.txid().as_bytes());
        node.shutdown();
    }
}

#[test]
fn savemempool_refuses_before_the_load_is_tried_and_on_dump_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (mut node, _) = boot(dir.path(), &[]);
    let table = command_table(&node, dir.path());
    let path = dir.path().join("regtest/mempool.dat.new");
    fs::create_dir(&path).unwrap();
    let answer = crate::chain::tests::rpc(&table, "savemempool", "[]");
    assert_eq!(
        answer,
        Err((-1, r#"{"code":-1,"message":"Unable to dump mempool to disk"}"#.into()))
    );
    node.shutdown();
}

#[test]
fn shutdown_during_mempool_load_preserves_the_previous_dump() {
    let dir = tempfile::tempdir().unwrap();
    let net = dir.path().join("regtest");
    fs::create_dir(&net).unwrap();
    let path = net.join("mempool.dat");
    let raw = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut bytes = Vec::new();
    mempool::write_records(&mut bytes, [(raw, 0, 3); 3].into_iter(), [([8; 32], 2)].into_iter())
        .unwrap();
    mempool::write_unbroadcast(&mut bytes, std::iter::empty()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let (mut node, lines, _) = start(dir.path(), &[]);
    let shutdown = Arc::clone(&node.shutdown);
    node.ui.logger().push_back_callback(move |s| {
        if s.contains("33% (tried 1, 2 remaining)") {
            shutdown.start_shutdown();
        }
    });
    assert!(node.app_init_early());
    node.app_init_main();
    assert!(node.steps.join_import());
    let pool = node.mempool().unwrap();
    assert!(node.shutdown.shutdown_requested());
    assert!(!pool.load_tried());
    let id = TxHash::from(mempool::parse(&bytes).unwrap().txs[0].txid);
    assert_eq!(pool.pool().read().deltas()[&id], 6);
    assert!(!has(&lines, "Imported mempool transactions from disk:"));
    node.shutdown();
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert!(!has(&lines, "Dumped mempool:"));
}

#[test]
fn an_assert_after_the_load_keeps_the_previous_dump() {
    let dir = tempfile::tempdir().unwrap();
    let (mut node, lines) = boot(dir.path(), &[]);
    let path = dir.path().join("regtest/mempool.dat");
    fs::write(&path, b"previous").unwrap();
    node.mempool().unwrap().pool().prioritise(&TxHash::from([5; 32]), 11);
    node.steps.chainstate().trip_latch(V_PANIC_SITE, "the chain actor panicked");
    node.abort.abort_node("V panicked: x", None);
    node.shutdown();
    assert_eq!(fs::read(&path).unwrap(), b"previous");
    assert!(!has(&lines, "Dumped mempool:"));
}

#[test]
fn a_dump_larger_than_the_load_reads_keeps_the_previous_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut node, lines) = boot(dir.path(), &[]);
    let path = dir.path().join("regtest/mempool.dat");
    let pool = node.mempool().unwrap();
    pool.pool().prioritise(&TxHash::from([6; 32]), 9);
    let size = 8 + 8 + 1 + 32 + 8 + 1;
    fs::write(&path, b"previous").unwrap();
    assert!(!pool.dump_within(&path, node.ui.logger(), size - 1));
    assert_eq!(fs::read(&path).unwrap(), b"previous");
    assert!(lines.lock().unwrap().iter().any(|s| s.contains("Failed to dump mempool:")
        && s.contains(&format!("{size} bytes"))
        && s.ends_with(". Continuing anyway.\n")));
    assert!(pool.dump_within(&path, node.ui.logger(), size));
    assert_eq!(mempool::parse(&fs::read(&path).unwrap()).unwrap().deltas.len(), 1);
    node.shutdown();
}

#[test]
fn the_shutdown_dump_follows_the_callback_drain_and_precedes_the_first_flush() {
    let dir = tempfile::tempdir().unwrap();
    let (mut node, _) = boot(dir.path(), &[]);
    let path = dir.path().join("regtest/mempool.dat");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    node.steps.probe = Some(Box::new(move |point| {
        let point = match point {
            crate::steps::Point::VStopped => "stopped",
            crate::steps::Point::Flush {
                ..
            } => "flush",
            crate::steps::Point::Import => "import",
        };
        record.lock().unwrap().push((point, path.exists()));
    }));
    node.shutdown();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], ("stopped", false));
    assert_eq!(seen[1], ("flush", true));
}
