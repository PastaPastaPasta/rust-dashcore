//! `dumptxoutset`'s evo section through V's own turn: the flush, the coins' snapshot, the pinned
//! evo state and the prune hold.

use super::super::ehf_faults::node_evo;
use super::super::evo_chain::{QC_CHAIN, decode, linked, qc_chain_params};
use super::*;
use crate::coins::CoinsStatsError;
use crate::evo::RocksEvoStore;
use crate::evo::node::{FileBlocks, SharedEvoLayer, node_codec, node_net_info};
use crate::evo::section::EvoSectionError;

/// A file the test reads back once the dump is done.
#[derive(Clone, Default)]
struct SharedFile(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A pruned node on the recorded quorum chain. While a dump's section is being made V serves, but
/// a manual prune waits for it; the section goes into the file, or the dump says that it was
/// interrupted, and then the prune runs.
#[test]
fn a_dump_holds_pruning_only_while_its_section_is_made() {
    for stop in [false, true] {
        let mut s = Stores::pruned();
        s.p = qc_chain_params();
        let blocks = decode(QC_CHAIN);
        let last = blocks.iter().map(|b| i64::from(b.header().time())).max().expect("blocks");
        let genesis = Mined::genesis(&s.p);
        let net_info = node_net_info(&s.p, false).expect("rules");
        let store =
            Arc::new(RocksEvoStore::new(s.db.clone(), node_codec(net_info), genesis.hash()));
        let layer = SharedEvoLayer::new(store.resume_layer().expect("a fresh meta row"));
        let files = Box::new(FileBlocks(s.block_files()));
        let (hooks, facade) = node_evo(&s.p, &store, &layer, &s.latch, files);
        let mut rig = Rig::with(RigConfig {
            after_genesis: Some(last - i64::from(genesis.time()) + 86_400),
            facade: Some(Arc::clone(&facade)),
            ..s.config_with_hooks(Seams::default(), hooks, facade)
        });
        let main = linked(&rig.genesis, blocks);
        for m in &main {
            rig.accept(m);
        }

        let (at_section, go) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (reached, released) = (at_section.clone(), go.clone());
        // Only the section's thread waits here: the statistics are done long before it.
        let interrupted = move || {
            if std::thread::current().name() != Some("evodb-pin") {
                return false;
            }
            reached.store(true, Ordering::SeqCst);
            while !released.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            stop
        };
        let file = SharedFile::default();
        let dump = CoinsDump::new(Box::new(file.clone()), [0; 4], Box::new(|_| {}));
        let hash_type = CoinStatsHashType::HashSerialized;
        let job = rig.v.coins_stats(hash_type, Arc::new(interrupted), Some(dump));
        let job = job.recv().expect("V answers").expect("a scan");
        while !at_section.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(tip(&rig), rig.id(main.last().expect("a tip")), "V serves");
        let prune = rig.v.prune_block_files_manual(u32::try_from(main.len()).expect("a height"));
        assert!(prune.recv_timeout(Duration::from_millis(200)).is_none(), "the prune waits");
        go.store(true, Ordering::SeqCst);
        assert_eq!(prune.recv_timeout(PROMPT), Some(Ok(())));
        assert!(!s.hub.prune_held());

        let bytes = || file.0.lock().unwrap().clone();
        match job.wait() {
            Ok(stats) => {
                assert!(!stop);
                assert_eq!(stats.best_block, main.last().expect("a tip").hash());
                assert!(stats.evo.expect("the section's facts").masternodes > 0);
                let (done, section) = crate::chain::reply::reply();
                let start = move |q: &crate::chain::ChainQuery<'_>| {
                    q.evo_view().start_section(Arc::new(|| false), None, done);
                };
                rig.v.view_handle().query(start).recv().expect("V");
                let section = section.recv().expect("the section's thread").expect("a section");
                let mut tail = b"DASHEVO\0".to_vec();
                tail.extend_from_slice(&section.bytes);
                assert!(bytes().ends_with(&tail));
            }
            Err(e) => {
                assert!(stop, "{e}");
                assert!(matches!(e, CoinsStatsError::Evo(EvoSectionError::Interrupted)));
                assert!(bytes().is_empty());
            }
        }
        let exit = rig.stop();
        assert!(exit.fatal.is_none(), "{:?}", exit.fatal);
        rig.assert_no_abort();
    }
}
