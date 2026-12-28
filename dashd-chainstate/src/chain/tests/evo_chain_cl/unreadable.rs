use super::*;
use dash_primitives::SpecialPayload;

fn quorums(run: &Run) -> Vec<(u32, u8, u32, u32, bool)> {
    let mut out = Vec::new();
    for m in &run.blocks {
        for tx in m.block.txs() {
            let Some(Ok(d)) = tx.payload() else { continue };
            if !matches!(d.payload(), SpecialPayload::QuorumCommitment(_)) {
                continue;
            }
            let Some(qc) = d.commitment().filter(|qc| !qc.is_null()) else { continue };
            let raw = tx.to_mutable().extra_payload().clone();
            let hash: [u8; 32] = raw[9..41].try_into().expect("a hash");
            let base = run.blocks.iter().find(|b| b.hash() == BlockHash::from(hash)).expect("on the chain").height;
            let version = u16::from_le_bytes([raw[6], raw[7]]);
            let index = if version == 2 || version == 4 { u32::from(raw[41]) } else { 0 };
            let _ = qc;
            let work = base - index - 8;
            out.push((m.height, raw[8], base, work, cbtx_cl(run.at(work)).is_some_and(|c| c.1 != [0; 96])));
        }
    }
    out
}

#[test]
fn probe_an_unreadable_work_block() {
    let run = Run::new();
    let all = quorums(&run);
    eprintln!("blocks {} (mined, type, base, work, work has a ChainLock):", run.blocks.len());
    for q in &all {
        eprintln!("{q:?}");
    }
    let works: std::collections::BTreeSet<u32> = all.iter().filter(|q| q.4).map(|q| q.3).collect();
    for work in works {
        let mut run = Run::new();
        run.connect_to(work);
        run.unreadable(work);
        let last = run.blocks.len() as u32;
        let mut stopped = None;
        for h in work + 1..=last {
            let verdict = run.submit(&run.blocks[h as usize - 1]);
            if verdict != "ok" {
                stopped = Some((h, verdict));
                break;
            }
        }
        eprintln!("work {work}: {stopped:?}, reports {:?}", run.kept.reports());
        if let Some((h, _)) = stopped {
            eprintln!("  mark {:?}, tip {}", run.rig.status(run.at(h)), run.rig.v.reader().entry(tip(&run.rig)).unwrap().height);
            *run.watch.unreadable.lock().unwrap() = None;
            run.reopen(h - 1);
            eprintln!("  after a restart with a readable block: mark {:?}, tip {}", run.rig.status(run.at(h)), run.rig.v.reader().entry(tip(&run.rig)).unwrap().height);
        }
    }
}
