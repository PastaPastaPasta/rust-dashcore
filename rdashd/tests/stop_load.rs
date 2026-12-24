//! Throwaway: the clean stop with a full coins cache, timed on a quiet runner.

use std::process::Command;

fn measure(size: &str, rest: &str) {
    let work = tempfile::tempdir().unwrap();
    let status = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../contrib/node/coins_load.py"))
        .args([
            "--dashd",
            &std::env::var("ST2_DASHD").unwrap(),
            "--rdashd",
            env!("CARGO_BIN_EXE_rdashd"),
        ])
        .arg("--work")
        .arg(work.path())
        .args(["--rounds", "5", "--sizes", size, "--rest", rest])
        .status()
        .unwrap();
    assert!(status.success());
}

macro_rules! cases {
    ($($name:ident $size:literal $rest:literal;)*) => {
        $(#[test] fn $name() { measure($size, $rest); })*
    };
}

cases! {
    s4_now "4" "0";
    s100_now "100" "0";
    s450_now "450" "0";
    s2000_now "2000" "0";
    s4_rest "4" "30";
    s100_rest "100" "30";
    s450_rest "450" "30";
    s2000_rest "2000" "30";
}
