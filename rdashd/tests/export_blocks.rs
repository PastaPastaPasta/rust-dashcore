//! `rdash-wallet exportblocks` (IM2, FR-IMP-05, US-IMP-09): a stopped dashd's datadir imported by
//! rdashd, exported as one linearized file, and that file loaded by a fresh dashd v24 with
//! `-loadblock`, which reaches the first dashd's tip state. The sources are CH6a-4's
//! (`common::datadir_import`).
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};

use common::datadir_import::*;
use common::*;

const MAGIC: [u8; 4] = [0xfc, 0xc1, 0xb7, 0xdc];

/// The tool's arguments to export `heights` of `datadir`.
fn argv(datadir: &Path, heights: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "rdash-wallet".to_owned(),
        "-regtest".to_owned(),
        format!("-datadir={}", datadir.display()),
        "exportblocks".to_owned(),
    ];
    argv.extend(heights.iter().map(|h| (*h).to_owned()));
    argv
}

/// Runs the tool on `datadir`: its exit status and output.
fn export(datadir: &Path, heights: &[&str]) -> (i32, Vec<u8>) {
    let mut out = Vec::new();
    (rdash_wallet::main_with(&argv(datadir, heights), &mut out, false), out)
}

/// [`export`] of the whole chain to `home/bootstrap.dat`.
fn exported(datadir: &Path, home: &Path) -> PathBuf {
    let (status, blocks) = export(datadir, &[]);
    assert_eq!(status, 0);
    let out = home.join("bootstrap.dat");
    std::fs::write(&out, blocks).unwrap();
    out
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect()
}

/// `raw` blocks as a linearized file.
fn linearized<'a>(raw: impl Iterator<Item = &'a str>) -> Vec<u8> {
    raw.flat_map(|raw| {
        let block = unhex(raw);
        [&MAGIC[..], &u32::try_from(block.len()).unwrap().to_le_bytes(), &block].concat()
    })
    .collect()
}

/// The raw blocks of `node`'s active chain, from genesis.
fn active_chain(node: &RpcNode) -> Vec<String> {
    (0..=height(node))
        .map(|h| {
            let hash = call(node, "getblockhash", &format!("[{h}]"));
            raw_block(node, hash.as_str().unwrap())
        })
        .collect()
}

/// rdashd stopped at `fx`'s tip after importing a copy of its source, and its active chain.
fn imported(fx: &Fixture, home: &Path) -> (PathBuf, Vec<String>) {
    let dest = home.join("dest");
    private_dir(&dest);
    let node = import(home, &dest, &source_copy(fx, home), fx, &[], &[]);
    let chain = active_chain(&node);
    stop(node);
    (dest, chain)
}

/// A fresh node on `binary` that loads `files`: its tip state once it reaches `fx`'s tip.
fn loaded(binary: &Path, home: &Path, name: &str, fx: &Fixture, files: &[&Path]) {
    let datadir = home.join(name);
    private_dir(&datadir);
    let ours = binary == Path::new(RDASHD);
    let mut args = if ours {
        fx.our_args()
    } else {
        fx.core_args()
    };
    args.extend(files.iter().map(|f| format!("-loadblock={}", f.display())));
    let node = launch(binary, home, &datadir, &args, &[]);
    wait_until("the loaded file's tip", || best(&node) == fx.tip);
    let diff = json_diff(&tip_state(&node), &fx.state);
    assert!(diff.is_empty(), "{name}'s tip state after -loadblock: {diff:?}");
    stop(node);
}

/// The whole round trip on a chain with stale forks: the file holds the active chain alone, in
/// height order, in two parts as in one, and the export changes nothing in the node's blocks.
#[test]
fn an_exported_chain_loads_into_dashd_v24_with_the_source_s_state() {
    let fx = stale_forks();
    let home = RetainedHome::new("im2-export-");
    let (dest, chain) = imported(fx, home.path());
    let blocks = net(&dest).join("blocks");
    let before = tree(&blocks);
    let out = exported(&dest, home.path());
    assert!(
        std::fs::read(&out).unwrap() == linearized(chain.iter().map(String::as_str)),
        "the file is the active chain, linearized"
    );
    loaded(&pinned(), home.path(), "core", fx, &[&out]);
    loaded(Path::new(RDASHD), home.path(), "ours", fx, &[&out]);

    // A disk with room for 1,000 bytes.
    assert_eq!(rdash_wallet::main_with(&argv(&dest, &[]), &mut &mut [0u8; 1000][..], false), 1);

    let parts = [&["0", "499"][..], &["500"]].map(|heights| export(&dest, heights));
    assert_eq!([parts[0].0, parts[1].0], [0, 0]);
    let parts = parts.map(|(_, blocks)| blocks).concat();
    assert!(parts == std::fs::read(&out).unwrap(), "two ranges are the whole");
    assert_eq!(tree(&blocks), before, "the node's block files are untouched");

    // The same blocks in a `-blocksdir`.
    let elsewhere = home.path().join("elsewhere");
    std::fs::create_dir_all(net(&elsewhere)).unwrap();
    std::fs::rename(&blocks, net(&elsewhere).join("blocks")).unwrap();
    let from = |dir: &Path| {
        let mut argv = argv(&dest, &[]);
        argv.insert(1, format!("-blocksdir={}", dir.display()));
        let mut file = Vec::new();
        (rdash_wallet::main_with(&argv, &mut file, false), file)
    };
    assert!(from(&elsewhere) == (0, std::fs::read(&out).unwrap()), "the blocks of -blocksdir");
    let empty = home.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(from(&empty), (1, Vec::new()));
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0, "a refused export creates nothing");
}

/// The same for an evo chain: masternodes, quorum commitments and an EHF signal.
#[test]
fn an_exported_evo_chain_loads_into_dashd_v24_with_the_source_s_state() {
    let fx = mnehf();
    let home = RetainedHome::new("im2-export-evo-");
    let (dest, _) = imported(fx, home.path());
    let out = exported(&dest, home.path());
    loaded(&pinned(), home.path(), "core", fx, &[&out]);
}

/// A refused export writes nothing, and nothing into a Core datadir; one that meets a damaged
/// block fails.
#[test]
fn a_refused_export_writes_nothing() {
    let fx = stale_forks();
    let home = RetainedHome::new("im2-export-refused-");
    let (dest, _) = imported(fx, home.path());
    let refused = |datadir: &Path, heights: &[&str]| {
        assert_eq!(export(datadir, heights), (1, Vec::new()), "{heights:?}");
    };
    refused(&dest, &["x"]);
    refused(&dest, &["2", "1"]);
    refused(&dest, &["0", "1000000"]);

    let src = home.path().join("src");
    let before = tree(&src);
    refused(&src, &[]);
    // A Core network beside the chosen one.
    std::fs::rename(net(&src), src.join("testnet3")).unwrap();
    refused(&src, &[]);
    std::fs::rename(src.join("testnet3"), net(&src)).unwrap();
    assert_eq!(tree(&src), before);

    let running = launch(Path::new(RDASHD), home.path(), &dest, &fx.our_args(), &[]);
    refused(&dest, &[]);
    stop(running);

    let blk = net(&dest).join("blocks/blk00000.dat");
    let mut bytes = std::fs::read(&blk).unwrap();
    // A byte of the coinbase at height 1, after genesis's record.
    let genesis = 8 + u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    bytes[genesis + 8 + 80 + 10] ^= 1;
    std::fs::write(&blk, &bytes).unwrap();
    let (status, blocks) = export(&dest, &[]);
    assert_eq!(status, 1);
    assert!(blocks == bytes[..genesis], "whole blocks alone, up to the damaged one");
}
