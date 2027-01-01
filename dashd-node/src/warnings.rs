//! The node's warnings (`warnings.cpp`): the text `getnetworkinfo`, `getblockchaininfo` and
//! `getmininginfo` show, which the RPC commands read through
//! [`NodeWarnings`](dashd_rpc::warnings::NodeWarnings).

use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use dash_p2p::NetCore;

use crate::version::{KIND, Kind};

/// Core's `CLIENT_VERSION_IS_RELEASE` for a build of this kind.
const fn is_release(kind: Kind) -> bool {
    !matches!(kind, Kind::PreRelease)
}

const PRE_RELEASE: &str = "This is a pre-release test build - use at your own risk - do not use for mining or merchant applications";
const LARGE_WORK_INVALID_CHAIN: &str = "Warning: We do not appear to fully agree with our peers! You may need to upgrade, or other nodes may need to upgrade.";

#[derive(Debug, Default)]
struct State {
    misc: String,
    large_work_invalid_chain: bool,
    /// The ChainLock divergence tripwire's text: set once, never overwritten.
    tripwire: Option<String>,
}

/// Core's warning globals (`g_misc_warnings`, `fLargeWorkInvalidChainFound`,
/// `g_timeoffset_warning`), and rdashd's ChainLock divergence slot after them.
#[derive(Debug, Default)]
pub struct Warnings {
    state: Mutex<State>,
    /// Holds the peers' time offsets, which the clock warning follows.
    network: OnceLock<Weak<NetCore>>,
}

impl Warnings {
    pub fn new() -> Warnings {
        Warnings::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Core's `SetMiscWarning`.
    pub fn set_misc_warning(&self, warning: &str) {
        self.state().misc = warning.to_owned();
    }

    /// Core's `SetfLargeWorkInvalidChainFound`.
    pub fn set_large_work_invalid_chain_found(&self, found: bool) {
        self.state().large_work_invalid_chain = found;
    }

    /// The network core whose clock warning is reported from now on.
    pub fn attach_network(&self, core: &Arc<NetCore>) {
        self.network.get_or_init(|| Arc::downgrade(core));
    }

    /// The ChainLock divergence tripwire's warning. Only the first text is kept.
    pub fn set_tripwire(&self, text: &str) {
        self.state().tripwire.get_or_insert_with(|| text.to_owned());
    }

    /// Core's `GetWarnings`. The tripwire's comes after Core's, so it is the last once set.
    // Core: v24.1.0-rc.3 src/warnings.cpp:42-67
    pub fn all(&self) -> Vec<String> {
        let clock =
            self.network.get().and_then(Weak::upgrade).and_then(|core| core.clock_warning());
        let state = self.state();
        let mut all = Vec::new();
        if !is_release(KIND) {
            all.push(PRE_RELEASE);
        }
        if !state.misc.is_empty() {
            all.push(state.misc.as_str());
        }
        if state.large_work_invalid_chain {
            all.push(LARGE_WORK_INVALID_CHAIN);
        }
        all.extend(clock);
        if let Some(tripwire) = &state.tripwire {
            all.push(tripwire);
        }
        all.into_iter().map(str::to_owned).collect()
    }

    /// The last warning that applies.
    pub fn last(&self) -> String {
        self.all().pop().unwrap_or_default()
    }
}

impl dashd_rpc::warnings::NodeWarnings for Warnings {
    fn get_warnings(&self) -> Vec<String> {
        self.all()
    }
}

#[cfg(test)]
mod tests {
    use dash_params::{ChainParamsBuilder, Network, Release};
    use dashd_p2p::fingerprint::{IdentityOptions, local_identity};
    use dashd_p2p::sim::Sim;

    use super::*;

    #[test]
    fn only_a_pre_release_build_warns_of_itself() {
        assert!(!is_release(Kind::PreRelease));
        assert!(is_release(Kind::Release) && is_release(Kind::Unlabelled));
        let expected: &[&str] = if KIND == Kind::PreRelease {
            &[PRE_RELEASE]
        } else {
            &[]
        };
        assert_eq!(Warnings::new().all(), expected);
    }

    #[test]
    fn the_warnings_are_in_cores_order() {
        let w = Warnings::new();
        assert_eq!(w.last(), "");
        w.set_misc_warning("Disk space is low!");
        assert_eq!(w.last(), "Disk space is low!");
        w.set_large_work_invalid_chain_found(true);
        assert_eq!(w.last(), LARGE_WORK_INVALID_CHAIN);
        assert_eq!(w.all(), ["Disk space is low!", LARGE_WORK_INVALID_CHAIN]);
    }

    /// The clock warning comes after the large-work one and goes once the peers' clocks agree.
    #[test]
    fn the_clock_warning_follows_the_outbound_peers() {
        let params = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
        let id = local_identity(&params, &IdentityOptions::new()).unwrap();
        let sim = Sim::new(Arc::new(params), id);
        let w = Warnings::new();
        w.set_large_work_invalid_chain_found(true);
        w.set_tripwire("tripped");
        w.attach_network(&sim.core);
        (0..5).for_each(|_| sim.core.add_time_offset(601));
        let clock = sim.core.clock_warning().expect("the median is out of sync");
        assert_eq!(w.all(), [LARGE_WORK_INVALID_CHAIN, clock, "tripped"]);
        (0..5).for_each(|_| sim.core.add_time_offset(600));
        assert_eq!(sim.core.time_offset(), 601);
        sim.core.add_time_offset(600);
        assert_eq!(w.all(), [LARGE_WORK_INVALID_CHAIN, "tripped"]);
    }

    #[test]
    fn a_trip_after_large_work_is_the_last_warning() {
        let w = Warnings::new();
        w.set_large_work_invalid_chain_found(true);
        w.set_tripwire("tripped");
        assert_eq!(w.last(), "tripped");
        assert_eq!(w.all(), [LARGE_WORK_INVALID_CHAIN, "tripped"]);
    }

    #[test]
    fn a_later_misc_warning_never_replaces_the_trip() {
        let w = Warnings::new();
        w.set_tripwire("tripped");
        w.set_misc_warning("Warning: Found invalid chain at least ~6 blocks longer");
        w.set_tripwire("a second trip");
        assert_eq!(w.last(), "tripped");
        assert_eq!(w.all(), ["Warning: Found invalid chain at least ~6 blocks longer", "tripped"]);
    }
}
