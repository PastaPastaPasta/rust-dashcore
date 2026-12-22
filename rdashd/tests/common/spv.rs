//! `-spv` against the pinned dashd: the dashd that serves an SPV client, and rdashd's command and
//! log lines for one.

use std::path::Path;
use std::process::Command;

use super::net::{Binary, NODE_ADDRESSES, Node};
use super::{RetainedHome, read, regtest, wait_until};

/// A regtest dashd with `blocks` blocks that serves compact filters.
pub fn filter_server(home: &RetainedHome, blocks: u32) -> Node {
    let filters = ["-blockfilterindex=1", "-peerblockfilters=1", "-peerbloomfilters=1"];
    let mut node = Node::new(&Binary::dashd(), home, 0, &filters);
    node.blocksonly = false;
    node.start_with(None, &[]);
    if blocks > 0 {
        node.generate(blocks);
    }
    node
}

/// Replaces `server`'s blocks from `height` on with five others, mined to another address.
pub fn reorg(server: &Node, height: i64) {
    server.invalidate(&server.block_hash(height));
    server.generate_to(5, NODE_ADDRESSES[1]);
}

/// `rdashd -spv` in `datadir`, its log with the client's events.
pub fn spv(home: &Path, datadir: &Path, extra: &[&str]) -> Command {
    regtest(home, datadir, &[&["-spv", "-debug=net", "-printtoconsole=0"], extra].concat())
}

/// `-connect` to `server`.
pub fn connect(server: &Node) -> String {
    format!("-connect=127.0.0.1:{}", server.p2p_port)
}

/// Waits until `log`, from byte `from` on, says that the client has all headers and filters up to
/// `height`.
pub fn wait_synced(log: &Path, from: usize, height: i64) {
    let done = format!("FiltersSyncComplete(tip={height})");
    wait_until(&done, || read(log).get(from..).is_some_and(|new| new.contains(&done)));
}

/// How long `log` is: the start of the next run's part.
pub fn end(log: &Path) -> usize {
    read(log).len()
}
