//! Synchronization management for the Dash SPV client.

mod block_headers;
mod blocks;
mod chain_input;
mod chainlock;
mod events;
mod filter_headers;
mod filters;
mod header_completion;
mod identifier;
mod instantsend;
mod masternodes;
mod mempool;
mod progress;
mod sync_coordinator;
mod sync_manager;

pub use block_headers::{BlockHeadersManager, BlockHeadersProgress};
pub use blocks::{BlocksManager, BlocksProgress};
#[cfg(test)]
pub(crate) use chainlock::ClOwner;
pub use chainlock::{ChainLockManager, ChainLockProgress};
pub use filter_headers::{FilterHeadersManager, FilterHeadersProgress};
pub use filters::{FiltersManager, FiltersProgress};
pub use instantsend::{InstantSendManager, InstantSendProgress};
pub use masternodes::{MasternodesManager, MasternodesProgress};
pub(crate) use mempool::MempoolManager;
pub use mempool::{BroadcastConfig, BroadcastHoldout, BroadcastResult, MempoolProgress};

pub use events::{InitialSyncPhase, MnDiagnostic, SyncEvent};
pub(crate) use header_completion::HeaderCompletionGate;
pub use identifier::ManagerIdentifier;
pub use progress::{ProgressPercentage, SyncProgress, SyncState};
#[cfg(all(test, feature = "__fault-hooks"))]
pub(crate) use sync_coordinator::sync_event_bus;
pub use sync_coordinator::{Managers, SyncCoordinator};
pub use sync_manager::{SyncManager, SyncManagerProgress, SyncManagerTaskContext};

pub(crate) const BEST_CHAINLOCK_METADATA_STORAGE_KEY: &str = "best_chainlock";
