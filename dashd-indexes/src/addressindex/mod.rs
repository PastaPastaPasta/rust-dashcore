// SPDX-License-Identifier: MIT

//! Address-index types, their Core serialization and script classification.
//!
//! No store and no chainstate types, so the mempool can depend on this module later.

mod codec;
mod script;
mod types;

pub use script::address_bytes_from_script;
pub use types::{
    AddressHash, AddressIndexIteratorHeightKey, AddressIndexIteratorKey, AddressIndexKey,
    AddressType, AddressUnspentKey, AddressUnspentValue, MempoolAddressDelta,
    MempoolAddressDeltaKey,
};
