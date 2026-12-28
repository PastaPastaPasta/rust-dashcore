//! The directory of an older rdashd, for the runs that cut the first start of a newer one on it
//! (V-UPGRADE, `campaign --before`).

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;

use super::baseline::{Peer, node_args};
use super::devices::private_dir;
use super::fixture::Fixture;
use crate::{MockTime, NodeRpc, RustNode, RustNodeConfig, find_available_port};

/// How long the older node may take to reach the tip (W-40k: some minutes).
const PATIENCE: Duration = Duration::from_secs(1800);

/// The index every node from v24.1 on builds, and none before it did.
pub const NEW_INDEX: &str = "govcollateralindex";

/// Syncs the older `rdashd` in `datadir` to `tip` from `dashd` on a copy of the fixture's datadir
/// `serve`, made in `work`, and stops it cleanly.
#[allow(clippy::too_many_arguments)]
pub fn sync(
    rt: &Runtime,
    rdashd: &Path,
    dashd: &Path,
    fixture: &Fixture,
    serve: &Path,
    tip: &str,
    work: &Path,
    datadir: &Path,
) -> io::Result<()> {
    private_dir(work)?;
    let peer = Peer::start_from(
        dashd,
        serve,
        tip,
        fixture.mocktime,
        &fixture.chain_args,
        work,
        "peer",
        &[],
    )?;
    // A node from before v24.1 has no height for V24, which no fixture's chain activates.
    let args = node_args(fixture, &[]).into_iter().filter(|a| !a.contains("=v24@"));
    let config = RustNodeConfig::with_binary(rdashd, datadir)
        .with_mocktime(Some(MockTime::at(fixture.mocktime)))
        .with_connect(peer.p2p)
        .with_rpc(find_available_port())
        .with_args(args);
    rt.block_on(async {
        let node = RustNode::start(config).await.map_err(io::Error::other)?;
        let rpc = node.rpc().map_err(io::Error::other)?;
        let deadline = Instant::now() + PATIENCE;
        while !rpc.get_best_block_hash().is_ok_and(|h| h.to_string() == tip) {
            if Instant::now() > deadline {
                return Err(io::Error::other(format!("the older rdashd did not reach {tip}")));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let stopped = node.stop().await.map_err(io::Error::other)?;
        if stopped.is_clean() {
            Ok(())
        } else {
            Err(io::Error::other(format!("the older rdashd did not stop cleanly: {stopped:?}")))
        }
    })?;
    peer.stop()?;
    if datadir.join("regtest/indexes").join(NEW_INDEX).exists() {
        return Err(io::Error::other(format!("{} builds {NEW_INDEX} itself", rdashd.display())));
    }
    Ok(())
}
