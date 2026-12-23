use std::path::Path;

use super::*;

/// Every case of `schedule` on both sides, after each of its builders' controls; the misses are
/// reported together.
#[allow(clippy::print_stdout)]
fn refuse_alike(schedule: Schedule) {
    let Some(mut session) = Session::open(schedule).expect("both sides open") else {
        println!("evo-v24 images not present: skipped");
        return;
    };
    let mut misses = Vec::new();
    for builder in Builder::controls(schedule) {
        misses.extend(session.control(*builder).err());
    }
    for case in CASES.iter().filter(|c| c.schedule == schedule) {
        misses.extend(session.run(case).err().map(|e| format!("{}: {e}", case.name)));
    }
    assert!(misses.is_empty(), "{} misses: {misses:#?}", misses.len());
}

#[test]
fn both_sides_refuse_each_broken_payload_under_v24() {
    refuse_alike(Schedule::S3);
}

#[test]
fn both_sides_refuse_each_broken_payload_before_v24() {
    refuse_alike(Schedule::S5);
}

/// Each S3 builder has a case under V24, so none of its controls runs for nothing.
#[test]
fn every_builder_has_a_case() {
    let used: BTreeSet<_> =
        CASES.iter().filter(|c| c.schedule == Schedule::S3).map(|c| c.builder).collect();
    assert!(used.iter().eq(Builder::ALL.iter()));
}

#[test]
fn each_case_has_its_own_name() {
    let names: BTreeSet<_> = CASES.iter().map(|c| c.name).collect();
    assert_eq!(names.len(), CASES.len());
}

/// `census/payload-rejects.json`, which `l3-census.py` binds the M4 and M5 claims to, lists every
/// case.
#[test]
fn payload_rejects_are_listed() {
    let want = format!("{}\n", serde_json::to_string_pretty(&listed()).expect("JSON"));
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("census/payload-rejects.json");
    if std::env::var_os("NODE_L1_WRITE_PAYLOAD_REJECTS").is_some() {
        std::fs::write(&path, &want).expect("written");
    }
    let got = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(got == want, "{} is stale: NODE_L1_WRITE_PAYLOAD_REJECTS=1 writes it", path.display());
}
