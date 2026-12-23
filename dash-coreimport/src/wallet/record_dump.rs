//! The text `dash-wallet dump` writes: every record of a wallet file of either kind.
//!
//! ```text
//! BITCOIN_CORE_WALLET_DUMP,1
//! format,<bdb|sqlite>
//! <key>,<value>                          in hex
//! checksum,<double SHA-256 of the lines above, in hex>
//! ```

use std::io::{self, Write};

use bitcoin_hashes::{HashEngine as _, sha256d};
use zeroize::Zeroizing;

use super::crypter::hash256;
use super::dump::unhex;
use super::{MAX_RECORDS, RawRecord, RawWallet, TOO_MANY_RECORDS, WalletError};

pub(super) const MAGIC: &[u8] = b"BITCOIN_CORE_WALLET_DUMP,";

/// Written once there is this much of it.
const CHUNK: usize = 64 << 10;
/// More than the first two lines and the last take.
const OTHER_LINES: usize = 128;

impl RawWallet {
    /// `bdb` or `sqlite`: Core's names for the two kinds of wallet file.
    pub fn format(&self) -> &'static str {
        match self.network_magic {
            Some(_) => "sqlite",
            None => "bdb",
        }
    }

    /// Writes the records, with their secrets, as `dash-wallet dump` writes them.
    // Core: wallet/dump.cpp DumpWallet
    pub fn write_dump(&self, out: &mut dyn Write) -> io::Result<()> {
        let line = |(key, value): &RawRecord| 2 * (key.len() + value.len()) + 2;
        let longest = self.records.iter().map(line).max().unwrap_or(0);
        // Never grows, so it leaves no copy behind.
        let mut text = Zeroizing::new(Vec::with_capacity(CHUNK + longest + OTHER_LINES));
        let mut hash = sha256d::Hash::engine();
        write!(text, "BITCOIN_CORE_WALLET_DUMP,1\nformat,{}\n", self.format())?;
        for (key, value) in &self.records {
            if text.len() >= CHUNK {
                hash.input(&text);
                out.write_all(&text)?;
                text.clear();
            }
            put_hex(&mut text, key.expose());
            text.push(b',');
            put_hex(&mut text, value.expose());
            text.push(b'\n');
        }
        hash.input(&text);
        text.extend_from_slice(b"checksum,");
        put_hex(&mut text, &sha256d::Hash::from_engine(hash).to_byte_array());
        text.push(b'\n');
        out.write_all(&text)
    }
}

fn put_hex(text: &mut Vec<u8>, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    text.extend(bytes.iter().flat_map(|b| [b >> 4, b & 15]).map(|d| DIGITS[usize::from(d)]));
}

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

#[cfg(test)]
mod tests {
    use super::super::SecretBytes;
    use super::*;

    /// More than one chunk, with a line that is longer than a chunk.
    #[test]
    fn a_long_dump_is_written_in_pieces() {
        let mut records: Vec<_> = (0..3000u32)
            .map(|i| (SecretBytes::new(i.to_be_bytes().to_vec()), SecretBytes::new(vec![0xa5; 40])))
            .collect();
        records.push((SecretBytes::new(vec![0x0f]), SecretBytes::new(vec![0x10; CHUNK])));
        let mut expected = String::from("BITCOIN_CORE_WALLET_DUMP,1\nformat,bdb\n");
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        for (key, value) in &records {
            expected += &format!("{},{}\n", hex(key.expose()), hex(value.expose()));
        }
        expected += &format!("checksum,{}\n", hex(&hash256(expected.as_bytes())));
        let raw = RawWallet {
            network_magic: None,
            records,
        };
        let mut text = Vec::new();
        raw.write_dump(&mut text).unwrap();
        assert!(text == expected.as_bytes());
    }
}
