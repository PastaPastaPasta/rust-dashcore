//! CH6b against the pinned dashd: the chainstate transcoded from a stopped dashd's databases is
//! what the safe `-importcoredatadir` rebuilds from the same source's block files, and its coins
//! are what the source reported (`dash-coreimport/scripts/source-report.py`).
//!
//! The sources are CH6a-4's fixtures and setup-dashd's regtest chains (`DASHD_TEST_DATA`, else its
//! cache). The latter are of an older dashd, which the pinned one opens and closes for the report.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::core_cache::copy_tree;
use common::datadir_import::*;
use common::*;
use dash_consensus::primitives::BlockHash;
use dash_coreimport::source_report::SourceReport;
use dash_params::{ChainParamsBuilder, Network, Release};
use dashd_chainstate::chain::RecordingAbort;
use dashd_chainstate::import::compare::{block_tree, exact};
use dashd_chainstate::store::{CHAINSTATE_SCHEMA, GlobalFailStop, GuardedEngine, Meta};
use dashd_node::fast_import::transcode;
use dashd_store::{RocksConfig, RocksEngine};
use serde_json::{Value, json};

const REPORT: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../dash-coreimport/scripts/source-report.py");

/// How long the safe import of a chain may take.
const IMPORT_PATIENCE: Duration = Duration::from_secs(1_200);

type Db = GuardedEngine<RocksEngine>;

fn open(path: &Path) -> Db {
    let (engine, _) = RocksEngine::open(path, &CHAINSTATE_SCHEMA, &RocksConfig::default()).unwrap();
    GuardedEngine::new(engine, GlobalFailStop::default(), Arc::new(RecordingAbort::default()))
}

fn genesis() -> BlockHash {
    let params = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    BlockHash::from(*params.consensus.hash_genesis_block.as_bytes())
}

/// The report the script collects from `source`, which it then stops.
fn collect(home: &Path, source: RpcNode) -> Vec<u8> {
    let out = home.join("source-report.json");
    let run = Command::new("python3")
        .args(["-I", REPORT, "--stop", "--out"])
        .arg(&out)
        .arg("--")
        .arg(pinned().with_file_name("dash-cli"))
        .arg("-regtest")
        .arg(format!("-datadir={}", source.datadir.display()))
        .arg(format!("-rpcport={}", source.port))
        .output()
        .unwrap();
    assert!(run.status.success(), "source-report.py: {}", stderr(&run));
    let stopped = source.node.wait();
    assert_eq!(stopped.status.code(), Some(0), "{}", stderr(&stopped));
    std::fs::read(out).unwrap()
}

/// A stopped source's network directory, its report, and a safe import's chainstate.
struct Pair {
    home: RetainedHome,
    source: PathBuf,
    report: Vec<u8>,
    safe: Db,
}

/// Opens and closes a copy of `fx`'s source with the pinned dashd, and imports it safely.
fn pair(fx: &Fixture, case: &str) -> Pair {
    let home = RetainedHome::new(&format!("ch6b-{case}-"));
    let (base, dest) = (home.path().join("src"), home.path().join("dest"));
    copy_tree(&fx.base, &base);
    private_dir(&dest);
    let source = core(home.path(), &base, &fx.core_args());
    assert_eq!(best(&source), fx.tip, "{case}: the source's tip");
    let report = collect(home.path(), source);
    // Regtest walks the whole block index at each block by default: most of a long import's time.
    let options = ["-checkblockindex=0"];
    stop(import_within(home.path(), &dest, &base, fx, &options, &[], IMPORT_PATIENCE));
    let safe = open(&net(&dest).join("chainstate"));
    Pair {
        source: net(&base),
        report,
        safe,
        home,
    }
}

/// The coins and the block tree of a fast import of `fx`'s source and a safe one's.
fn assert_same(fx: &Fixture, case: &str) {
    let pair = pair(fx, case);
    let fast = open(&pair.home.path().join("fast"));
    let report = SourceReport::parse(&pair.report).unwrap();
    assert_eq!((report.chain.as_str(), report.subversion.as_str()), ("regtest", SUBVERSION));
    let import = transcode(&pair.source, &report, &genesis(), &fast).unwrap();
    assert_eq!(import.tip().to_string(), fx.tip, "{case}");
    import.commit().unwrap();
    let coins = exact(&fast, &pair.safe, &["coins"]).unwrap();
    let tree = block_tree(&fast, &pair.safe).unwrap();
    assert!(coins.is_equal() && tree.is_equal(), "{case}: {coins:#?} {tree:#?}");
    // The comparison is over rows, not two empty stores.
    assert_eq!(coins.compared, report.coins.txouts, "{case}");
    assert!(tree.compared > u64::from(report.coins.height), "{case}: {}", tree.compared);
    eprintln!("{case}: {} coins and {} block tree rows equal", coins.compared, tree.compared);
}

const SUBVERSION: &str = "/Dash Core:24.0.7/";

#[test]
fn a_chain_with_stale_forks_is_what_the_safe_import_rebuilds() {
    assert_same(stale_forks(), "stale-forks");
}

#[test]
fn an_evo_chain_is_what_the_safe_import_rebuilds() {
    assert_same(mnehf(), "mnehf");
}

#[test]
fn a_rotation_chain_is_what_the_safe_import_rebuilds() {
    assert_same(rotation(), "rotation");
}

/// setup-dashd's regtest chains.
fn setup_dashd() -> PathBuf {
    let data = std::env::var_os("DASHD_TEST_DATA").map(PathBuf::from).unwrap_or_else(|| {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        home.join(".rust-dashcore-test/regtest-blockchain-v0.0.4")
    });
    assert!(data.is_dir(), "no {} (contrib/setup-dashd.py)", data.display());
    data
}

#[test]
fn setup_dashds_short_chain_is_what_the_safe_import_rebuilds() {
    assert_same(
        &opened("regtest-200", &setup_dashd().join("regtest-200"), Vec::new()),
        "regtest-200",
    );
}

#[test]
fn setup_dashds_masternode_chain_is_what_the_safe_import_rebuilds() {
    let dir = setup_dashd().join("regtest-mn");
    let network: Value = serde_json::from_str(&read(&dir.join("network.json"))).unwrap();
    let args = network["dashd_extra_args"].as_array().unwrap();
    let args = args.iter().map(|a| a.as_str().unwrap().to_owned()).collect();
    assert_same(&opened("regtest-mn", &dir.join("controller"), args), "regtest-mn");
}

/// V's own checks go over every candidate after each block in a debug build, so this one is for
/// `cargo test --release -p rdashd --test fast_import -- --ignored`.
#[test]
#[ignore = "quadratic in a debug build"]
fn setup_dashds_long_chain_is_what_the_safe_import_rebuilds() {
    assert_same(
        &opened("regtest-40000", &setup_dashd().join("regtest-40000"), Vec::new()),
        "regtest-40000",
    );
}

/// A report that does not describe the source, or that was collected a block too early, and a
/// network whose genesis is another: each refuses, and leaves nothing a start would use.
#[test]
fn a_source_its_report_does_not_describe_is_refused() {
    let fx = stale_forks();
    let pair = pair(fx, "refusals");
    let good: Value = serde_json::from_slice(&pair.report).unwrap();
    let refuses = |case: &str, report: &Value, genesis: BlockHash, begun: bool, needle: &str| {
        let fast = open(&pair.home.path().join(case));
        let report = SourceReport::parse(&serde_json::to_vec(report).unwrap()).unwrap();
        let err = transcode(&pair.source, &report, &genesis, &fast).err().unwrap().to_string();
        assert!(err.contains(needle), "{case}: {err}");
        let meta = Meta::read(&fast).unwrap();
        assert_eq!(meta.tip, None, "{case}");
        assert_eq!(meta.wiping_tree && meta.reindexing, begun, "{case}");
        assert_eq!(meta == Meta::default(), !begun, "{case}");
    };
    let mut coins = good.clone();
    let txouts = &mut coins["gettxoutsetinfo"]["txouts"];
    *txouts = json!(txouts.as_u64().unwrap() + 1);
    refuses("txouts", &coins, genesis(), true, "differ from the source report in txouts");
    let mut early = good.clone();
    for (section, field) in
        [("gettxoutsetinfo", "bestblock"), ("getblockchaininfo", "bestblockhash")]
    {
        early[section][field] = json!(fx.hash_at(5));
    }
    refuses("early", &early, genesis(), false, "collect the report again");
    refuses("network", &good, BlockHash::from([9; 32]), true, "which is not in the block index");
    let (index, away) = (pair.source.join("blocks/index"), pair.source.join("blocks/away"));
    std::fs::rename(&index, &away).unwrap();
    refuses("index", &good, genesis(), false, "blocks/index");
    std::fs::rename(&away, &index).unwrap();
    let snapshot = pair.source.join("chainstate_snapshot");
    std::fs::create_dir(&snapshot).unwrap();
    refuses("snapshot", &good, genesis(), false, "a loaded UTXO snapshot");
    std::fs::remove_dir(&snapshot).unwrap();
    // And the safe import's store differs from an empty one in every coin.
    let empty = open(&pair.home.path().join("empty"));
    let diff = exact(&empty, &pair.safe, &["coins"]).unwrap();
    assert_eq!(diff.differences, good["gettxoutsetinfo"]["txouts"].as_u64().unwrap());
}
