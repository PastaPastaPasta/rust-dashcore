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
use dash_args::ArgsManager;
use dash_coreimport::chainstate::CoreChainstate;
use dash_coreimport::evo_rows::{CoreEvoDb, EvoRow};
use dash_coreimport::source_report::SourceReport;
use dash_params::{BuriedDeployment, ChainParamsBuilder, ChainSetup, Network, Release};
use dashd_chainstate::chain::RecordingAbort;
use dashd_chainstate::evo::node::{node_codec, node_net_info};
use dashd_chainstate::import::CheckedImport;
use dashd_chainstate::import::compare::{block_tree, evo, exact};
use dashd_chainstate::store::{CHAINSTATE_SCHEMA, GlobalFailStop, GuardedEngine, Meta};
use dashd_node::fast_import::{FastImportError, transcode};
use dashd_node::init::params::select_params;
use dashd_node::init::setup_server_args;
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

/// The chain's parameters under the arguments of `fx`'s source.
fn params(fx: &Fixture) -> ChainSetup {
    let args = ArgsManager::new();
    setup_server_args(&args);
    let argv = [vec!["dashd".to_owned(), "-regtest".to_owned()], fx.our_args()].concat();
    args.parse_parameters(&argv).unwrap();
    select_params(&args, "regtest").unwrap().chain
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

/// A stopped source: its network directory and its report.
struct Source {
    home: RetainedHome,
    base: PathBuf,
    net: PathBuf,
    report: Vec<u8>,
}

/// Opens and closes a copy of `fx`'s source with the pinned dashd.
fn source(fx: &Fixture, case: &str) -> Source {
    let home = RetainedHome::new(&format!("ch6b-{case}-"));
    let base = home.path().join("src");
    copy_tree(&fx.base, &base);
    let source = core(home.path(), &base, &fx.core_args());
    assert_eq!(best(&source), fx.tip, "{case}: the source's tip");
    let report = collect(home.path(), source);
    Source {
        net: net(&base),
        home,
        base,
        report,
    }
}

impl Source {
    /// The chainstate of a safe import.
    fn safe(&self, fx: &Fixture) -> Db {
        let dest = self.home.path().join("dest");
        private_dir(&dest);
        // Regtest walks the whole block index at each block by default: most of a long import's
        // time.
        let options = ["-checkblockindex=0"];
        let home = self.home.path();
        stop(import_within(home, &dest, &self.base, fx, &options, &[], IMPORT_PATIENCE));
        open(&net(&dest).join("chainstate"))
    }

    /// The fast import of the source into `db`.
    fn transcode<'a>(
        &self,
        report: &SourceReport,
        params: &'a ChainSetup,
        db: &'a Db,
    ) -> Result<CheckedImport<'a, RocksEngine>, FastImportError> {
        let codec = node_codec(node_net_info(params, false).unwrap());
        transcode(&self.net, &self.net.join("blocks"), report, params, codec, db)
    }

    /// The fast import stops naming `needle`, and leaves nothing a start would use: what it began,
    /// a start empties.
    fn refuses(&self, case: &str, report: &Value, params: &ChainSetup, begun: bool, needle: &str) {
        let fast = open(&self.home.path().join(format!("fast-{case}")));
        let report = SourceReport::parse(&serde_json::to_vec(report).unwrap()).unwrap();
        let err = self.transcode(&report, params, &fast).err().expect(case).to_string();
        assert!(err.contains(needle), "{case}: {err}");
        let meta = Meta::read(&fast).unwrap();
        assert_eq!(meta.tip, None, "{case}");
        assert_eq!(meta.wiping_tree && meta.reindexing, begun, "{case}");
        assert_eq!(meta == Meta::default(), !begun, "{case}");
    }
}

/// The coins, the block tree and the evo state of a fast import of `fx`'s source and a safe one's.
fn assert_same(fx: &Fixture, case: &str) {
    let source = source(fx, case);
    let safe = source.safe(fx);
    let fast = open(&source.home.path().join("fast"));
    let report = SourceReport::parse(&source.report).unwrap();
    assert_eq!((report.chain.as_str(), report.subversion.as_str()), ("regtest", SUBVERSION));
    let params = params(fx);
    let import = source.transcode(&report, &params, &fast).unwrap();
    assert_eq!(import.tip().to_string(), fx.tip, "{case}");
    import.commit().unwrap();
    let coins = exact(&fast, &safe, &["coins"]).unwrap();
    let tree = block_tree(&fast, &safe).unwrap();
    let evo = evo(&fast, &safe).unwrap();
    assert!(
        coins.is_equal() && tree.is_equal() && evo.is_equal(),
        "{case}: {coins:#?} {tree:#?} {evo:#?}"
    );
    // The comparison is over rows, not two empty stores.
    assert_eq!(coins.compared, report.coins.txouts, "{case}");
    assert!(tree.compared > u64::from(report.coins.height), "{case}: {}", tree.compared);
    // Each DIP0003 block has a list diff and a credit data row, and each V20 one a pool and signals.
    let blocks = |deployment| {
        let from = params.consensus.deployment_height(deployment).to_u32().max(1);
        (u64::from(report.coins.height) + 1).saturating_sub(from.into())
    };
    let rows = 2 * (blocks(BuriedDeployment::Dip0003) + blocks(BuriedDeployment::V20));
    assert!(evo.compared >= rows, "{case}: {} of {rows}", evo.compared);
    eprintln!(
        "{case}: {} coins, {} block tree rows and {} evo rows equal",
        coins.compared, tree.compared, evo.compared
    );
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

/// A report that does not describe the source, or that was collected a block too early, and
/// another network's parameters: each refuses, and leaves nothing a start would use.
#[test]
fn a_source_its_report_does_not_describe_is_refused() {
    let fx = stale_forks();
    let source = source(fx, "refusals");
    let good: Value = serde_json::from_slice(&source.report).unwrap();
    let regtest = params(fx);
    let testnet = ChainParamsBuilder::new(Network::Testnet3, Release::V24_0).build().unwrap();
    let refuses = |case: &str, report: &Value, params: &ChainSetup, begun: bool, needle: &str| {
        source.refuses(case, report, params, begun, needle);
    };
    let mut coins = good.clone();
    let txouts = &mut coins["gettxoutsetinfo"]["txouts"];
    *txouts = json!(txouts.as_u64().unwrap() + 1);
    refuses("txouts", &coins, &regtest, true, "differ from the source report in txouts");
    let mut early = good.clone();
    for (section, field) in
        [("gettxoutsetinfo", "bestblock"), ("getblockchaininfo", "bestblockhash")]
    {
        early[section][field] = json!(fx.hash_at(5));
    }
    refuses("early", &early, &regtest, false, "collect the report again");
    refuses("network", &good, &testnet, true, "blk00000.dat, which holds no record");
    let (index, away) = (source.net.join("blocks/index"), source.net.join("blocks/away"));
    std::fs::rename(&index, &away).unwrap();
    refuses("index", &good, &regtest, false, "blocks/index");
    std::fs::rename(&away, &index).unwrap();
    let (evodb, away) = (source.net.join("evodb"), source.net.join("away"));
    std::fs::rename(&evodb, &away).unwrap();
    refuses("evodb", &good, &regtest, false, "evodb");
    std::fs::rename(&away, &evodb).unwrap();
    let snapshot = source.net.join("chainstate_snapshot");
    std::fs::create_dir(&snapshot).unwrap();
    refuses("snapshot", &good, &regtest, false, "a loaded UTXO snapshot");
    std::fs::remove_dir(&snapshot).unwrap();
    // The last block or undo file ends inside its last record.
    for undo in [false, true] {
        let name = if undo {
            "rev"
        } else {
            "blk"
        };
        let mut files: Vec<_> = std::fs::read_dir(source.net.join("blocks"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(name))
            .collect();
        files.sort();
        let path = files.last().unwrap();
        let whole = std::fs::read(path).unwrap();
        let end = records(&whole, undo).last().unwrap().end;
        std::fs::write(path, &whole[..end - 1]).unwrap();
        refuses(name, &good, &regtest, true, "a record cut short");
        std::fs::write(path, &whole).unwrap();
    }
}

/// Writes `edits` to the closed LevelDB database `dir` as a later write batch: each key with its
/// new value, or deleted.
fn edit(dir: &Path, edits: &[(Vec<u8>, Option<Vec<u8>>)]) -> PathBuf {
    let mut batch = (1_u64 << 40).to_le_bytes().to_vec();
    batch.extend(u32::try_from(edits.len()).unwrap().to_le_bytes());
    let string = |bytes: &[u8]| {
        let (mut out, mut len) = (Vec::new(), bytes.len());
        while len >= 0x80 {
            out.push(len as u8 | 0x80);
            len >>= 7;
        }
        out.push(len as u8);
        [&out[..], bytes].concat()
    };
    for (key, value) in edits {
        batch.push(u8::from(value.is_some()));
        batch.extend(string(key));
        batch.extend(value.iter().flat_map(|value| string(value)));
    }
    // One whole record: CRC-32C over the kind and the payload, masked, then the length.
    let len = u16::try_from(batch.len()).unwrap();
    assert!(len <= 32_768 - 7, "a record within its block");
    let crc = [&[1], &batch[..]].concat().iter().fold(!0_u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| (crc >> 1) ^ (0x82f6_3b78 * (crc & 1)))
    });
    let masked = (!crc).rotate_right(15).wrapping_add(0xa282_ead8);
    let record = [&masked.to_le_bytes()[..], &len.to_le_bytes(), &[1], &batch].concat();
    let log = dir.join("999999.log");
    std::fs::write(&log, record).unwrap();
    log
}

/// The key of a row of the evo database.
fn evo_key(name: &str, rest: &[u8]) -> Vec<u8> {
    [&[name.len() as u8], name.as_bytes(), rest].concat()
}

/// A row missing from one of the source's three databases, or another's in its place.
#[test]
fn a_source_with_a_missing_or_changed_row_is_refused() {
    let fx = rotation();
    let source = source(fx, "rows");
    let good: Value = serde_json::from_slice(&source.report).unwrap();
    let params = params(fx);
    let hash = |height: usize| {
        let mut hash = parse_hex(fx.hash_at(height));
        hash.reverse();
        hash
    };
    let tip = hash(fx.blocks.len() - 1);
    let refuses = |db: &str, case: &str, edits: &[(Vec<u8>, Option<Vec<u8>>)], needle: &str| {
        let log = edit(&source.net.join(db), edits);
        source.refuses(&case.replace(' ', "-"), &good, &params, case != "best block", needle);
        std::fs::remove_file(log).unwrap();
    };

    // The evo rows, by kind.
    let evodb = CoreEvoDb::open(&source.net.join("evodb")).unwrap();
    let (mut diffs, mut mined, mut mined_at, mut snapshots) = (vec![], vec![], vec![], vec![]);
    let mut signals = None;
    let mut rows = evodb.rows().unwrap();
    while let Some(row) = rows.next_row().unwrap() {
        match row {
            EvoRow::ListDiff {
                block,
                value,
            } => diffs.push((evo_key("dmn_D4", &block), value.to_vec())),
            EvoRow::Mined {
                llmq_type,
                quorum,
                value,
            } => {
                mined.push((evo_key("q_mc", &[&[llmq_type], &quorum[..]].concat()), value.to_vec()))
            }
            EvoRow::MinedAt {
                llmq_type,
                index,
                mined_height,
                base_height,
            } => {
                let mut rest = vec![llmq_type];
                rest.extend(index.iter().flat_map(|index| index.to_le_bytes()));
                rest.extend((!mined_height).to_be_bytes());
                let name = index.map_or("q_mcih", |_| "q_mcihi");
                mined_at.push((evo_key(name, &rest), base_height, hash(mined_height as usize)));
            }
            EvoRow::QuorumSnapshot {
                key,
                value,
            } => snapshots.push((evo_key("llmq_S", &key), value.to_vec())),
            EvoRow::Signals {
                block,
                legacy: false,
                value,
            } if block[..] == tip => signals = Some(value.to_vec()),
            _ => {}
        }
    }
    let diff = evo_key("dmn_D4", &hash(300));
    refuses("evodb", "diff", &[(diff, None)], "evodb has no masternode list diff");
    // The largest diff registers masternodes that later ones change; the smallest says nothing.
    let largest = diffs.iter().max_by_key(|(_, value)| value.len()).unwrap().0.clone();
    let empty = diffs.iter().min_by_key(|(_, value)| value.len()).unwrap().1.clone();
    refuses("evodb", "empty diff", &[(largest, Some(empty))], "its list diff does not apply");
    let list = evo_key("dmn_S3", &hash(2));
    refuses("evodb", "list", &[(list, Some(vec![0; 9]))], "at height 2: its list");

    let (row, base, block) = mined_at.last().unwrap().clone();
    let (commitment, value) = mined.iter().find(|(_, value)| value.ends_with(&block)).unwrap();
    refuses("evodb", "commitment", &[(commitment.clone(), None)], "rows with no commitment");
    refuses("evodb", "height row", &[(row.clone(), None)], "has the height row None");
    let other = Some((base + 1).to_le_bytes().to_vec());
    refuses("evodb", "other base", &[(row.clone(), other)], "has the height row Some(");
    let moved = [&value[..value.len() - 32], &hash(1)].concat();
    refuses("evodb", "moved", &[(commitment.clone(), Some(moved))], "its base is not in the best");
    // Every commitment of a block, with its height rows: only the block tells.
    let of_block = mined.iter().filter(|(_, value)| value.ends_with(&block)).map(|(key, _)| key);
    let at_block = mined_at.iter().filter(|(.., at)| *at == block).map(|(key, ..)| key);
    let both: Vec<_> = of_block.chain(at_block).map(|key| (key.clone(), None)).collect();
    refuses("evodb", "commitment and row", &both, "evodb has no commitment for its quorum");

    let none: Vec<_> = snapshots.iter().map(|(key, _)| (key.clone(), None)).collect();
    refuses("evodb", "snapshots", &none, "evodb has no quorum snapshot of type");
    let stray = (evo_key("llmq_S", &[7; 32]), Some(snapshots[0].1.clone()));
    refuses("evodb", "stray snapshot", &[stray], "are of no cycle of the block index");
    let pool = evo_key("cpm_S", &tip);
    refuses("evodb", "pool", &[(pool, Some(vec![0; 9]))], "credit pool is not the blocks'");
    let at_tip = evo_key("mnhf_s2", &tip);
    refuses("evodb", "signals", &[(at_tip.clone(), None)], "evodb has no hard-fork signals");
    assert_eq!(signals.as_deref(), Some(&[0][..]), "no signal on this chain");
    let signal = Some(vec![1, 3, 9, 0, 0, 0]);
    refuses("evodb", "signal", &[(at_tip, signal)], "hard-fork signals are not the blocks'");
    refuses("evodb", "unknown", &[(evo_key("dmn_S9", &tip), Some(vec![]))], "unknown record");
    let best = (evo_key("b_b4", &[]), Some(hash(5)));
    refuses("evodb", "best block", &[best], "at different blocks");
    refuses("evodb", "marker", &[(evo_key("b_dcs", &[]), Some(tip.clone()))], "UTXO snapshot");

    let chainstate = CoreChainstate::open(&source.net.join("chainstate")).unwrap();
    let mut coins = chainstate.coins().unwrap();
    let coin = [b"C", coins.next_coin().unwrap().unwrap().0].concat();
    refuses("chainstate", "coin", &[(coin, None)], "differ from the source report in");

    let block = |height: usize| [b"b", &hash(height)[..]].concat();
    refuses("blocks/index", "block", &[(block(9), None)], "which is not in the block index");
    refuses("blocks/index", "tip", &[([b"b", &tip[..]].concat(), None)], "the coins' tip");
    let file = [b"f", &0_u32.to_le_bytes()[..]].concat();
    refuses("blocks/index", "file", &[(file, None)], "the block file records are not those of");
    refuses("blocks/index", "last file", &[(b"l".to_vec(), None)], "no last block file record");

    // With no edit it imports.
    let fast = open(&source.home.path().join("whole"));
    let report = SourceReport::parse(&source.report).unwrap();
    source.transcode(&report, &params, &fast).unwrap().commit().unwrap();
}
