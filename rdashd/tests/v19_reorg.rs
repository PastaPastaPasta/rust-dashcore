//! BL-648 T3: a reorg across V19 on rdashd and dashd side by side, over R1
//! (`dashd-chainstate/tests/data/v19-window/r1`, PROVENANCE.md): V19 at 212, so 211 (B) is the
//! last block under the legacy scheme. Both nodes take M to 215, `invalidateblock 209`, S
//! (209-214), a restart on S's 214, `reconsiderblock 209` and the rest of M, the steps dashd's
//! probe ran. After each step the tips are equal, and neither node logged a line that names a
//! BLS scheme: since dashpay/dash#8145 none is kept for the process.
//!
//! The restart runs the default startup check (level 3, six blocks), whose walk from S's 214
//! undoes B on both nodes. rdashd's walks undo and reconnect evo blocks (DEC-1601), so VerifyDB
//! across V19 with DIP0003 is compared here too (B2, B3): `verifychain`
//! at (3,6), (4,6), (3,0) and (4,0) on S's 214 and M's 259, each window equal on both nodes but
//! for the ruled exclusions; and after each depth-0 walk, on S's 214 and at M's 249 and 253 (the
//! pool's observation tips), the tips and the UTXO set unchanged and equal, then M's next blocks
//! connecting on both. dashd's pool and template answers at 249 and 253 are compared with
//! rdashd's in `dashd-node`'s `recorded.rs` (no RPC on rdashd serves them). It cannot be skipped:
//! with `SKIP_DASHD_TESTS` set it fails (`common::require_dashd`).
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};

use common::mine::parse_hex;
use common::verifydb::*;
use common::*;

const DATA: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../dashd-chainstate/tests/data/v19-window/r1");

/// R1's fork point P (S starts at P + 1) and M's tip when S was mined.
const P: usize = 208;
const M_AT_FORK: usize = 215;

/// M's observation tips (CH5-1b R3-1): 249 inside cycle 240's mining window with nothing mined;
/// 253 after 251 mined its commitments.
const OBSERVED: [usize; 2] = [249, 253];

/// One node under test: its binary, home and datadir, and the RPC node while it runs.
struct Side {
    binary: PathBuf,
    home: tempfile::TempDir,
    datadir: PathBuf,
    args: Vec<String>,
    rpc: Option<RpcNode>,
}

impl Side {
    fn new(binary: PathBuf, args: Vec<String>) -> Side {
        let (home, datadir) = home_and_datadir();
        Side {
            binary,
            home,
            datadir,
            args,
            rpc: None,
        }
    }

    fn start(&mut self, more: &[&str]) {
        let args: Vec<&str> =
            self.args.iter().map(String::as_str).chain(more.iter().copied()).collect();
        self.rpc = Some(RpcNode::start_on(&self.binary, self.home.path(), &self.datadir, &args));
    }

    fn stop(&mut self) {
        let rpc = self.rpc.take().expect("running");
        assert!(rpc.call("stop", "[]").result().contains("stopping"));
        let out = rpc.node.wait();
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    }

    fn call(&self, method: &str, params: &str) -> String {
        self.rpc.as_ref().expect("running").call(method, params).result().to_owned()
    }

    fn submit(&self, blocks: &[String]) {
        for block in blocks {
            assert_eq!(self.call("submitblock", &format!(r#"["{block}"]"#)), "null");
        }
    }

    fn log_len(&self) -> usize {
        read(&debug_log(&self.datadir)).len()
    }

    fn walker(&self) -> &RpcNode {
        self.rpc.as_ref().expect("running")
    }

    /// The lines logged since `before` that name a BLS scheme.
    fn scheme_lines(&self, before: usize) -> Vec<String> {
        let log = read(&debug_log(&self.datadir));
        log[before..]
            .lines()
            .filter(|l| l.contains("bls_legacy_scheme"))
            .map(str::to_owned)
            .collect()
    }
}

/// A fixture file's blocks: one hex per line after its `#` lines.
fn blocks(name: &str) -> Vec<String> {
    let text = read(&Path::new(DATA).join(name));
    text.lines().filter(|l| !l.starts_with('#')).map(str::to_owned).collect()
}

/// R1's chain arguments, and a clock a minute after M's last block.
fn r1_args(last: &str) -> Vec<String> {
    let summary = read(&Path::new(DATA).join("summary.json"));
    let summary: serde_json::Value = serde_json::from_str(&summary).expect("summary.json");
    let mut args: Vec<String> = summary["chain_args"]
        .as_array()
        .expect("chain_args")
        .iter()
        .map(|a| a.as_str().expect("an arg").to_owned())
        .collect();
    let header = parse_hex(&last[..160]);
    let time = u32::from_le_bytes(header[68..72].try_into().unwrap());
    args.push(format!("-mocktime={}", i64::from(time) + 60));
    // No seed threads: nothing but the steps logs.
    args.extend(["-dnsseed=0", "-fixedseeds=0"].map(str::to_owned));
    args
}

/// `step` on both nodes: their tips after it are equal, and neither logged a BLS scheme.
fn step(nodes: &mut [Side; 2], what: &str, run: impl Fn(&mut Side)) {
    let [ours, core] = nodes.each_mut().map(|n| {
        let before = n.log_len();
        run(n);
        assert_eq!(n.scheme_lines(before), Vec::<String>::new(), "{what}");
        n.call("getbestblockhash", "[]")
    });
    assert_eq!(ours, core, "{what}: the tips");
}

/// The probe's walks at the observation tips: the whole chain at each level, and at 253 a level-3
/// walk that reaches 251's commitments.
const AT_249: [(i32, i32); 2] = [(3, 0), (4, 0)];
const AT_253: [(i32, i32); 3] = [(3, 0), (3, 3), (4, 0)];

#[test]
fn a_reorg_across_v19_matches_dashd() {
    let (m, s) = (blocks("chain.txt"), blocks("fork.txt"));
    assert_eq!((m.len(), s.len()), (259, 6));
    let args = r1_args(m.last().unwrap());
    let mut nodes = [
        Side::new(PathBuf::from(RDASHD), args.clone()),
        Side::new(require_dashd(), [&args[..], &["-disablewallet".to_owned()]].concat()),
    ];
    for n in &mut nodes {
        n.start(&[]);
    }

    step(&mut nodes, "M to 215", |n| n.submit(&m[..M_AT_FORK]));
    let [cut, core_cut] = nodes.each_ref().map(|n| n.call("getblockhash", &format!("[{}]", P + 1)));
    assert_eq!(cut, core_cut);

    let invalidate = format!("[{cut}]");
    step(&mut nodes, "invalidateblock 209", |n| {
        assert_eq!(n.call("invalidateblock", &invalidate), "null");
    });

    step(&mut nodes, "S", |n| n.submit(&s));

    // B1: the default walk, 214 to 209, undoes B (211) and no commitment block.
    step(&mut nodes, "the restart on S's 214", |n| {
        n.stop();
        n.start(&[]);
    });
    let mut exclusions = Exclusions::new(&[&WROTE_SNAPSHOT, &APPLY_TX_TO_LIST, &INITIAL_SNAPSHOT]);
    walks(nodes.each_ref().map(Side::walker), "S's 214", &EVO_CELLS, &mut exclusions);

    step(&mut nodes, "reconsiderblock 209", |n| {
        assert_eq!(n.call("reconsiderblock", &invalidate), "null");
    });

    // M's next blocks after each observation tip's walks connect on both nodes.
    let mut at = M_AT_FORK;
    for (tip, cells) in [(OBSERVED[0], &AT_249[..]), (OBSERVED[1], &AT_253[..])] {
        step(&mut nodes, &format!("M to {tip}"), |n| n.submit(&m[at..tip]));
        walks(nodes.each_ref().map(Side::walker), &format!("M's {tip}"), cells, &mut exclusions);
        at = tip;
    }
    step(&mut nodes, "M to 259", |n| n.submit(&m[at..]));
    walks(nodes.each_ref().map(Side::walker), "M's 259", &EVO_CELLS, &mut exclusions);
    exclusions.assert_matched();
    for n in &mut nodes {
        n.stop();
    }
}
