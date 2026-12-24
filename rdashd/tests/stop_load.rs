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
    s2000_rest10 "2000" "10";
    s2000_rest60 "2000" "60";
    s2000_rest90 "2000" "90";
}
