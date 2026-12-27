//! What V pays for one idle wait (BL-1475's probe): queries sent one by one, each finding V parked.

use std::time::Instant;

use super::support::{Rig, RigConfig};

const QUERIES: u32 = 20_000;

/// (CPU time in ns, voluntary context switches) of the thread at `/proc/<task>`.
fn used(task: &str) -> (u64, u64) {
    let read = |file: &str| std::fs::read_to_string(format!("/proc/{task}/{file}")).expect(file);
    let cpu = read("schedstat").split(' ').next().and_then(|n| n.parse().ok()).expect("ns");
    let status = read("status");
    let switches = status.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"));
    (cpu, switches.and_then(|n| n.trim().parse().ok()).expect("switches"))
}

#[test]
#[ignore = "a measurement: run it alone, in release, once per setting of M7_LEND"]
fn idle_park_cost() {
    let rig = Rig::with(RigConfig {
        no_check_block_index: true,
        ..RigConfig::default()
    });
    let task = rig.v.query(|_| std::fs::read_link("/proc/thread-self")).recv().expect("V");
    let task = task.expect("procfs").to_str().expect("a path").to_owned();
    for round in 0..6 {
        let (before, t) = (used(&task), Instant::now());
        for _ in 0..QUERIES {
            rig.v.query(|_| ()).recv().expect("V");
        }
        let (wall, after) = (t.elapsed().as_nanos() as u64, used(&task));
        let each = |n: u64| n as f64 / f64::from(QUERIES);
        println!(
            "PARK lend={} round {round}: V {:.0} ns, wall {:.0} ns, {:.3} switches a query",
            u8::from(crate::chain::lend::enabled()),
            each(after.0 - before.0),
            each(wall),
            each(after.1 - before.1),
        );
    }
}
