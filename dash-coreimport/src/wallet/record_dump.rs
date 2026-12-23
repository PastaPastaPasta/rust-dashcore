//! The text `dash-wallet dump` writes: every record of a wallet file of either kind.
//!
//! ```text
//! BITCOIN_CORE_WALLET_DUMP,1
//! format,<bdb|sqlite>
//! <key>,<value>                          in hex
//! checksum,<double SHA-256 of the lines above, in hex>
//! ```

use super::crypter::hash256;
use super::dump::unhex;
use super::{MAX_RECORDS, RawRecord, RawWallet, TOO_MANY_RECORDS, WalletError};

pub(super) const MAGIC: &[u8] = b"BITCOIN_CORE_WALLET_DUMP,";

/// The network is not in the file, so [`RawWallet::network_magic`] is `None`.
// Core: wallet/dump.cpp CreateFromDump
pub(super) fn read(text: &[u8]) -> Result<RawWallet, WalletError> {
    let damaged = |reason: &str| WalletError::Container(reason.to_owned());
    let mut rest = text;
    let mut line = || {
        let end = rest.iter().position(|&b| b == b'\n')?;
        let line;
        (line, rest) = (&rest[..end], &rest[end + 1..]);
        let comma = line.iter().position(|&b| b == b',')?;
        // The line's place in the text, its key and its value.
        Some((text.len() - rest.len() - line.len() - 1, &line[..comma], &line[comma + 1..]))
    };
    let (Some((_, magic, version)), Some((_, b"format", format))) = (line(), line()) else {
        return Err(damaged("its first lines do not read"));
    };
    if !MAGIC.starts_with(magic) || MAGIC.len() != magic.len() + 1 {
        return Err(damaged("its first line is not of a dump"));
    }
    if version != b"1" {
        return Err(damaged("it is of a later version"));
    }
    if format != b"bdb" && format != b"sqlite" {
        return Err(damaged("its format is unknown"));
    }
    let mut records = Vec::new();
    while let Some((at, key, value)) = line() {
        if key == b"checksum" {
            let checksum = unhex(value).ok_or_else(|| damaged("its checksum does not read"))?;
            if checksum.expose() != hash256(&text[..at]) {
                return Err(damaged("its checksum is wrong"));
            }
            let mut keys: Vec<_> = records.iter().map(|(key, _): &RawRecord| key).collect();
            keys.sort_unstable_by(|a, b| a.expose().cmp(b.expose()));
            if !keys.is_sorted_by(|a, b| a.expose() < b.expose()) {
                return Err(damaged("a record is there twice"));
            }
            return Ok(RawWallet {
                network_magic: None,
                records,
            });
        }
        // Core passes over a record without a value too, and stores none that is empty.
        if key.is_empty() || value.is_empty() {
            continue;
        }
        let (Some(key), Some(value)) = (unhex(key), unhex(value)) else {
            return Err(damaged("a line is not a record"));
        };
        if records.len() == MAX_RECORDS {
            return Err(damaged(TOO_MANY_RECORDS));
        }
        records.push((key, value));
    }
    Err(damaged("it is cut short"))
}
