//! What v24.1 makes of the recordings under `test-vectors/statedigest/regtest-v24`. v24.0.7 made
//! all but `feature_llmq_simplepose`. There `v24` is a versionbits deployment that a masternode
//! signal starts; v24.1 buries it, so its height is an argument, and adds the deployments
//! `relay_fee` and `pqai`. It also takes the limits off the asset unlocks below that height.
//! [`Adapted`] translates a run's arguments and its golden with nothing but the golden's own `dep`
//! and `cp` rows, and leaves v24.1's own recording as it is.

use std::path::{Path, PathBuf};

use dash_statedigest::Record;
use dash_statedigest::v24_0::translate;
pub(crate) use dash_statedigest::v24_0::args_at;

use super::state_hash::read_records;

/// A golden as v24.1 has it, and `v24`'s height in it.
pub(crate) struct Adapted {
    dir: tempfile::TempDir,
    pub(crate) height: i64,
}

impl Adapted {
    /// `dir`'s `golden.jsonl.zst` and, where there is one, `replay-golden.jsonl.zst`.
    pub(crate) fn of(dir: &Path) -> Adapted {
        let out = tempfile::tempdir().unwrap();
        let mut height = None;
        for name in ["golden.jsonl", "replay-golden.jsonl"] {
            let path = dir.join(format!("{name}.zst"));
            if name.starts_with("replay") && !path.exists() {
                continue;
            }
            let mut records = read_records(&path);
            let at = translate(&mut records);
            assert_eq!(*height.get_or_insert(at), at, "one height");
            let lines: Vec<u8> = records.iter().flat_map(Record::to_line).collect();
            std::fs::write(out.path().join(name), lines).unwrap();
        }
        Adapted {
            dir: out,
            height: height.expect("a golden"),
        }
    }

    pub(crate) fn golden(&self) -> PathBuf {
        self.dir.path().join("golden.jsonl")
    }

    pub(crate) fn replay_golden(&self) -> PathBuf {
        self.dir.path().join("replay-golden.jsonl")
    }
}
