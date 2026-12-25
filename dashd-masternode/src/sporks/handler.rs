//! The `spork` and `getsporks` branches of Core's `ProcessMessage`, `MSG_SPORK` in
//! `AlreadyHave` and `ProcessGetData`, and the sporks the `verack` branch announces, as
//! P2a-core's registry handler for SP0's rows.

use std::sync::Arc;

use dash_evo::spork::{SporkHash, spork_hash};
use dash_num::Hash256;
use dash_p2p::CommandString;
use dash_p2p::policy::Throw;
use dash_p2p_core::{InvType, Inventory, Spork};
use dash_types::Numeric;
use dashd_p2p::processing::logic::out_msg;
use dashd_p2p::{HandlerCx, NetHandler};

use super::SporkManager;

const COMMANDS: [CommandString; 2] = [CommandString::SPORK, CommandString::GETSPORKS];

/// SP0's registry handler. The object-request completions and the relay go through the
/// handler context, which P2a-core applies when the handler returns (P5a D13).
pub struct SporkHandler {
    sporks: Arc<SporkManager>,
}

fn spork_inv(hash: SporkHash) -> Inventory {
    Inventory::new(InvType::Spork, Hash256::from_lendian(hash))
}

impl SporkHandler {
    pub fn new(sporks: Arc<SporkManager>) -> SporkHandler {
        SporkHandler {
            sporks,
        }
    }

    // Core: v24.1.0-rc.3 src/net_processing.cpp:5964-5988
    fn on_spork(&mut self, cx: &mut HandlerCx<'_>, payload: &[u8]) {
        let id = cx.id();
        let mut data = payload;
        let msg: Spork = match cx.read(&mut data) {
            Ok(msg) => msg,
            Err(e) => {
                cx.misbehaving(
                    100,
                    &format!("malformed spork received. peer={id} error={}", e.what),
                );
                return;
            }
        };
        let inv = spork_inv(spork_hash(&msg));
        cx.received_response(inv);
        if self.sporks.is_valid_spork(&msg).is_err() {
            cx.misbehaving(100, &format!("invalid spork received. peer={id}"));
            return;
        }
        if self.sporks.process_spork(msg, Some(id)).relays() {
            cx.relay_inv(inv);
        }
    }

    /// v24 answers a peer's repeated `getsporks` only when the active set changed since its last
    /// reply (P2P-14).
    // Core: v24.1.0-rc.3 src/net_processing.cpp:5990-6016
    fn on_getsporks(&mut self, cx: &mut HandlerCx<'_>) {
        let active = self.sporks.active_sporks();
        // Core sorts the `uint256`s, which compare as their bytes.
        let mut hashes: Vec<SporkHash> = active.iter().map(spork_hash).collect();
        hashes.sort_unstable();
        if cx.state.getsporks_last_response.as_ref() == Some(&hashes) {
            tracing::debug!(target: "net", "Ignoring repeated \"getsporks\". peer={}", cx.id());
            return;
        }
        cx.state.getsporks_last_response = Some(hashes);
        for msg in &active {
            cx.push(out_msg(CommandString::SPORK, msg));
        }
    }
}

impl NetHandler for SporkHandler {
    fn commands(&self) -> &'static [CommandString] {
        &COMMANDS
    }

    fn process_message(
        &mut self,
        cx: &mut HandlerCx<'_>,
        cmd: &CommandString,
        payload: &[u8],
    ) -> Result<(), Throw> {
        if !self.sporks.in_use() {
            return Ok(());
        }
        match *cmd {
            CommandString::SPORK => self.on_spork(cx, payload),
            CommandString::GETSPORKS => self.on_getsporks(cx),
            _ => unreachable!("the registry routes only {COMMANDS:?} here"),
        }
        Ok(())
    }

    /// A spork is never requested on mainnet.
    // Core: v24.1.0-rc.3 src/net_processing.cpp:2631-2635 AlreadyHave
    fn already_have(&self, inv: &Inventory) -> bool {
        inv.inv_type() == InvType::Spork
            && (!self.sporks.in_use()
                || self.sporks.spork_by_hash(&inv.inv_hash().to_lendian()).is_some())
    }

    // Core: v24.1.0-rc.3 src/net_processing.cpp:3222-3227 ProcessGetData
    fn process_getdata(&mut self, cx: &mut HandlerCx<'_>, inv: &Inventory) -> bool {
        if inv.inv_type() != InvType::Spork {
            return false;
        }
        match self.sporks.spork_by_hash(&inv.inv_hash().to_lendian()) {
            Some(msg) => {
                cx.push(out_msg(CommandString::SPORK, &msg));
                true
            }
            None => false,
        }
    }

    // Core: v24.1.0-rc.3 src/net_processing.cpp:4450-4457, src/spork.cpp:128 ActiveSporks
    fn verack_invs(&self) -> Vec<Inventory> {
        self.sporks.active_sporks().iter().map(|s| spork_inv(spork_hash(s))).collect()
    }
}
