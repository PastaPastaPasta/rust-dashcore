//! `dumptxoutset`'s evo section on dashd's recorded chains: built off V over the evo state pinned
//! in a V turn, whatever of it a flush has written.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dash_chain::ChainReader;
use dash_consensus::BlockId;
use dash_consensus::primitives::Block;
use dash_dml::StoreError;
use dash_dml::snapshot::EvoSnapshot;
use dash_params::LlmqType;
use dash_primitives::BlockHash;
use dashd_store::Cf;

use super::evo_chain::{
    Kept, MN_CHAIN, QC_CHAIN, Source, decode, linked, node_config, qc_chain_params,
};
use super::support::{Mined, Rig, RigConfig};
use crate::chain::reply::reply;
use crate::connect::NodeHelper;
use crate::evo::cl::AttemptClVerifier;
use crate::evo::ev1::DmlChecks;
use crate::evo::node::{EvoBlocks, node_net_info};
use crate::evo::section::{EvoSection, EvoSectionError, EvoSectionFailure};

/// The section at V's tip, as a dump's flush turn starts it.
fn section(rig: &Rig) -> Result<EvoSection, EvoSectionError> {
    let (done, section) = reply();
    let start = move |q: &crate::chain::ChainQuery<'_>| {
        q.evo_view().start_section(Arc::new(|| false), None, done);
    };
    rig.v.view_handle().query(start).recv().expect("V");
    section.recv().expect("the section's thread")
}

/// `dumptxoutset`'s `evo.hash`, its first 16 digits, or `!` and its error, at each height of a
/// recorded chain.
const MN_ANSWERS: &str = include_str!("../../../tests/data/evo_section/mn.txt");
const QC_ANSWERS: &str = include_str!("../../../tests/data/evo_section/qc.txt");

/// The answers for `blocks`, from height 1.
fn answers(text: &str, blocks: &[Mined]) -> Vec<String> {
    let rows = text.lines().filter(|line| !line.starts_with('#'));
    let rows: Vec<_> = rows.map(|line| line.split_once(' ').expect("a height")).collect();
    assert_eq!(rows.len(), blocks.len() + 1);
    assert!(rows.iter().enumerate().all(|(at, (height, _))| *height == at.to_string()));
    rows[1..].iter().map(|(_, answer)| (*answer).to_owned()).collect()
}

/// Where the section at V's tip isn't `want`: over the layer's rows and, once they are flushed,
/// over the engine's. A section read back and encoded again must be the same bytes.
fn differs(rig: &Rig, kept: &Kept, m: &Mined, want: &str) -> Option<String> {
    let resident = section(rig);
    kept.flush_evo();
    let flushed = section(rig);
    if let (Ok(resident), Ok(flushed)) = (&resident, &flushed) {
        assert!(resident.bytes == flushed.bytes, "{}: the flush changed the section", m.height);
        let net = dash_dml::netinfo::CoreNetInfoValidity {
            rules: node_net_info(&rig.p, false).expect("rules"),
        };
        let mut rest = &flushed.bytes[..];
        let read = EvoSnapshot::decode(&mut rest, &net).expect("a snapshot");
        let mut again = Vec::new();
        read.encode(&mut again);
        assert!(rest.is_empty() && again == flushed.bytes, "{}: not re-encoded", m.height);
    }
    let answer = |section: Result<EvoSection, EvoSectionError>| match section {
        Ok(section) => section.facts.hash.to_string()[..16].to_owned(),
        Err(e) => format!("! {e}"),
    };
    let (resident, flushed) = (answer(resident), answer(flushed));
    assert_eq!(resident, flushed, "{}", m.height);
    (flushed != want).then(|| format!("{}: {flushed}, rc.3 {want}", m.height))
}

/// A rig on setup-dashd's masternode network, whose `llmq_test` quorums sign and whose
/// `llmq_test_dip0024` rotates, and the recorded blocks.
fn qc_rig(misread: &Misread) -> (Rig, Vec<Mined>, Kept) {
    let p = qc_chain_params();
    let blocks = decode(QC_CHAIN);
    let last = blocks.iter().map(|b| i64::from(b.header().time())).max().expect("blocks");
    let after_genesis = last - i64::from(Mined::genesis(&p).time()) + 86_400;
    let cl = Box::new(AttemptClVerifier::default());
    let (cfg, kept) = node_config(
        p,
        after_genesis,
        RigConfig::default(),
        DmlChecks,
        cl,
        Box::new(NodeHelper),
        misread.wrap(),
    );
    let rig = Rig::with(cfg);
    let main = linked(&rig.genesis, blocks);
    (rig, main, kept)
}

/// The evo state's block reads, of which one can be made to fail.
#[derive(Clone, Default)]
struct Misread {
    /// The blocks read, oldest first.
    reads: Arc<Mutex<Vec<BlockHash>>>,
    /// The read that fails, counted from the next one.
    fails: Arc<Mutex<Option<usize>>>,
}

struct MisreadBlocks(Misread, Box<dyn EvoBlocks>);

impl EvoBlocks for MisreadBlocks {
    fn read(&self, reader: &ChainReader, id: BlockId) -> Result<Option<Arc<Block>>, StoreError> {
        self.0.reads.lock().unwrap().push(reader.entry(id).expect("an entry").hash);
        let mut fails = self.0.fails.lock().unwrap();
        match fails.take() {
            Some(0) => return Err(StoreError::read("planted read fault")),
            left => *fails = left.map(|n| n - 1),
        }
        self.1.read(reader, id)
    }
}

impl Misread {
    fn wrap(&self) -> impl FnOnce(Box<dyn EvoBlocks>) -> Box<dyn EvoBlocks> + use<> {
        let misread = self.clone();
        |blocks| Box::new(MisreadBlocks(misread, blocks))
    }

    /// The section with its `at`th block read failing, and the blocks it read.
    fn section(
        &self,
        rig: &Rig,
        at: Option<usize>,
    ) -> (Result<EvoSection, EvoSectionError>, Vec<BlockHash>) {
        self.reads.lock().unwrap().clear();
        *self.fails.lock().unwrap() = at;
        let section = section(rig);
        *self.fails.lock().unwrap() = None;
        (section, std::mem::take(&mut *self.reads.lock().unwrap()))
    }
}

/// The rows of one column family.
fn rows(kept: &Kept, name: &str) -> (Cf, BTreeMap<Vec<u8>, Vec<u8>>) {
    let cf = crate::store::CHAINSTATE_SCHEMA.cfs.iter().position(|spec| spec.name == name);
    let rows = kept.stored().0.into_iter().filter(|(cf, ..)| *cf == name);
    (
        Cf::new(u16::try_from(cf.expect("the family")).expect("few families")),
        rows.map(|(_, key, value)| (key, value)).collect(),
    )
}

/// dashd's masternode chain (DIP0003 at 48, registrations at 116 and 117, no rotation) gives
/// rc.3's section, or its refusal, at every height.
#[test]
fn the_recorded_masternode_chain_gives_core_s_sections() {
    let (cfg, kept) = Source::Recorded.config(RigConfig::default());
    let rig = Rig::with(cfg);
    let main = linked(&rig.genesis, decode(MN_CHAIN));
    let mut wrong = Vec::new();
    for (m, want) in main.iter().zip(answers(MN_ANSWERS, &main)) {
        rig.accept(m);
        wrong.extend(differs(&rig, &kept, m, &want));
    }
    assert!(wrong.is_empty(), "{} differ: {:#?}", wrong.len(), &wrong[..wrong.len().min(8)]);
    kept.assert_no_abort(&rig);
}

/// The same on the network with quorums, whose sections carry signed commitments and rotation
/// quarters. A quarter whose row is lost or undecodable is computed again, as Core does. A lost or
/// undecodable commitment of the section is Core's refusal.
#[test]
fn the_recorded_quorum_chain_gives_core_s_sections_and_recomputes_a_lost_quarter() {
    let misread = Misread::default();
    let (rig, main, kept) = qc_rig(&misread);
    let mut wrong = Vec::new();
    for (m, want) in main.iter().zip(answers(QC_ANSWERS, &main)) {
        rig.accept(m);
        wrong.extend(differs(&rig, &kept, m, &want));
    }
    assert!(wrong.is_empty(), "{} differ: {:#?}", wrong.len(), &wrong[..wrong.len().min(8)]);
    kept.assert_no_abort(&rig);

    let whole = section(&rig).expect("a section");
    let test = whole.facts.quorums.iter().find(|q| q.llmq_type == LlmqType::LlmqTest);
    assert!(test.expect("llmq_test").active_commitments > 0);
    let cycles = whole.facts.quorums.iter().find_map(|q| q.rotation_cycles.as_ref());
    let newest = cycles.expect("a rotating type").iter().max().expect("a carried quarter");
    let newest = main[usize::try_from(*newest).expect("a height") - 1].hash();
    let (cf, quarters) = rows(&kept, "llmq_snapshot");
    let newest: Vec<_> = quarters
        .iter()
        .filter(|(key, _)| key.windows(32).any(|w| w == newest.as_bytes()))
        .collect();
    assert!(!newest.is_empty(), "the newest carried cycle's rows");
    for (key, value) in newest {
        kept.delete_row(cf, key);
        let (recomputed, reads) = misread.section(&rig, None);
        assert!(recomputed.expect("recomputed").bytes == whole.bytes, "a lost row");
        assert!(!rows(&kept, "llmq_snapshot").1.contains_key(key), "nothing is written");
        // Whichever read fails, there is no section with the wrong quarter. The base is read first, then the work blocks,
        // the credit-pool window, and the work blocks again for the checks.
        let mut steps = Vec::new();
        for (at, block) in reads.iter().enumerate() {
            let (refused, tried) = misread.section(&rig, Some(at));
            assert_eq!(tried[..=at], reads[..=at]);
            let work = format!("quorum work block {block} cannot be read");
            steps.push(match refused.map(|_| ()) {
                Err(EvoSectionError::Build {
                    failure: EvoSectionFailure::LocalCorruption,
                    why,
                }) if at == 0 || why == work => 0,
                Err(EvoSectionError::Build {
                    failure: EvoSectionFailure::LocalCorruption,
                    why,
                }) if why == format!("credit-pool window block {block} is unreadable") => 1,
                Err(EvoSectionError::Checks(why)) if why == work => 2,
                other => panic!("read {at} of {}: {other:?}", reads.len()),
            });
        }
        assert!(steps.is_sorted() && [0, 1, 2].iter().all(|step| steps.contains(step)));
        assert_eq!(steps[1], 0, "a work block");
        kept.put_row(cf, key, b"x");
        assert!(section(&rig).expect("recomputed").bytes == whole.bytes, "an undecodable row");
        assert_eq!(rows(&kept, "llmq_snapshot").1[key], b"x", "nothing is written");
        kept.put_row(cf, key, value);
    }

    let (cf, mined) = rows(&kept, "llmq_mined");
    let refusal = || match section(&rig).map(|_| ()) {
        Err(EvoSectionError::Build {
            failure,
            ..
        }) => Some(failure),
        Ok(()) => None,
        Err(e) => panic!("{e}"),
    };
    let mut carried = None;
    for (key, value) in &mined {
        kept.delete_row(cf, key);
        if let Some(failure) = refusal() {
            assert_eq!(failure, EvoSectionFailure::LocalCorruption);
            carried = Some(key);
        }
        kept.put_row(cf, key, value);
    }
    assert!(section(&rig).expect("whole again").bytes == whole.bytes);
    // An undecodable one also stops the store, as every read of it does (DEC-78).
    kept.put_row(cf, carried.expect("a commitment of the section"), b"x");
    assert!(!kept.stopped());
    assert_eq!(refusal(), Some(EvoSectionFailure::LocalCorruption));
    assert!(kept.stopped());
}

/// A section whose scan was interrupted says so, whatever it was doing.
#[test]
fn an_interrupted_section_is_no_refusal() {
    let (cfg, _kept) = Source::Recorded.config(RigConfig::default());
    let rig = Rig::with(cfg);
    for m in &linked(&rig.genesis, decode(MN_CHAIN))[..60] {
        rig.accept(m);
    }
    let (done, section) = reply();
    let start = move |q: &crate::chain::ChainQuery<'_>| {
        q.evo_view().start_section(Arc::new(|| true), None, done);
    };
    rig.v.view_handle().query(start).recv().expect("V");
    let got = section.recv().expect("the section's thread");
    assert_eq!(got.err(), Some(EvoSectionError::Interrupted));
}
