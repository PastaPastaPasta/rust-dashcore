//! GV1b-S5a's node wiring: the three load cases, the disabled node, the shutdown store and the
//! order of the binding, the registrations and the init callback.

use std::sync::{Mutex, PoisonError};

/// A wiring step, in the order it happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// V was bound to the executor.
    Bound,
    /// The listener registered; whether SP1's mnsync listener and the DSTX listener already
    /// were.
    Registered {
        after_sync: bool,
        after_dstx: bool,
    },
    /// `LoadCache(true)` read the store, after its effects reached the worker.
    Loaded,
    /// A command's effects reached the worker.
    Effects,
}

#[derive(Default)]
pub(crate) struct Log(Mutex<Vec<Event>>);

impl Log {
    pub(crate) fn note(&self, event: Event) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(event);
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// The late index refuses a read before step 8 binds it (fatal in debug builds), has no index when
/// step 8 binds none, and once bound answers through the node's index. Only a bound index that has
/// not caught up is behind.
#[test]
fn the_late_index_refuses_an_unbound_read_then_reads_the_node_s() {
    use std::sync::Arc;

    use dash_governance::collateral::CollateralInfo;
    use dashd_governance::CollateralSource as _;
    use dashd_indexes::testing::MemGovCollateral;
    use dashd_indexes::{GovCollateralReader, Txid};

    use super::LateIndex;

    let txid = Txid::from_hex(&"07".repeat(32)).unwrap();
    let info = CollateralInfo {
        block_hash: [8; 32],
        outputs_standard: true,
        burns: vec![([9; 32], 100_000_000)],
    };
    let mut mem = MemGovCollateral::default();
    mem.entries.insert(txid, info.clone());

    let unbound = LateIndex::default();
    assert!(!unbound.is_behind(), "nothing waits for it yet");
    let read = std::panic::AssertUnwindSafe(|| assert!(unbound.index().is_none()));
    assert_eq!(std::panic::catch_unwind(read).is_err(), cfg!(debug_assertions), "unbound");
    let none = LateIndex::default();
    assert!(none.0.set(None).is_ok());
    assert!(none.index().is_none() && !none.is_behind());
    for synced in [false, true] {
        mem.status.synced = synced;
        let mem = MemGovCollateral {
            status: mem.status.clone(),
            entries: mem.entries.clone(),
        };
        let bound = LateIndex::default();
        assert!(bound.0.set(Some(Arc::new(mem) as Arc<dyn GovCollateralReader>)).is_ok());
        assert_eq!(bound.is_behind(), !synced);
        let index = bound.index().expect("bound");
        assert_eq!(index.find_collateral(&txid).unwrap().as_ref(), Some(&info));
    }
}

/// The governance signer's operator is halted from the moment the tripwire's flag is set.
#[test]
fn the_signer_s_operator_reads_the_tripwire_s_halt() {
    use std::sync::Arc;

    use dashd_governance::GovOperator;
    use dashd_masternode::active::{ActiveMasternode, parse};

    use super::HaltingOperator;
    use crate::tripwire::SigningHalt;

    let args = dash_args::ArgsManager::new();
    args.force_set_arg("-masternodeblsprivkey", &"01".repeat(32));
    let halt = SigningHalt::default();
    let operator = HaltingOperator {
        active: Arc::new(ActiveMasternode::new(parse(&args).unwrap().unwrap())),
        halt: halt.clone(),
    };
    assert!(!operator.halted());
    halt.halt();
    assert!(operator.halted());
}
