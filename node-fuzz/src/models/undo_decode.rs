//! `undo_decode` (CH3 §7.1; CH3a a5): the undo read's stream (`read_undo_stream`, ST2's
//! `read_undo_record` over an open file) over arbitrary bytes. Its paths, a first read of the size
//! field's length, the doubling read when the field does not fit, and the compressed record, never
//! panic. Whatever the first read, the outcome is the reference's, the shape of Core's stream
//! (`verifier >> blockundo; filein >> hashChecksum`, `node/blockstorage.cpp:1080-1093` at
//! v24.1.0-rc.3) over the whole file: the decode from the record's position within the size field's
//! bytes, then 32 checksum bytes right after what it consumed, or after the stored payload if the
//! field says that it is a zstd frame. The reference decodes with the same `BlockUndoRef`, and
//! decompresses with the same `unpack`, so this checks the read, not the decoder: the decoder's
//! parity with Core's is `diff_undo_decode`'s, and the log lines are D107's oracle's. The buffer
//! never outgrows the file of a plain record, and a decoded record round-trips.
//!
//! The input is `flags (1) ‖ first (1) ‖ size A (4, LE) ‖ size B (4, LE) ‖ tail`. The file is
//! `magic ‖ size field ‖ tail` with the record at byte 8, or, with flags bit 2, two bytes then the
//! tail with the record at byte 2, which leaves no room for a header. Bit 0 writes the right
//! checksum after the reference's decode, so that the checksum passes; bit 1 makes size A the
//! reference's consumed length (an honest field). The stream runs twice: with size A and a first
//! read of `first` bytes (64 KiB for 0), and with size B and 64 KiB. With bit 3 it runs once more,
//! over the reference's record stored compressed, and gives what the plain record gives. With bit 4
//! the tail is a payload for `unpack` alone, under a limit from size A: what zstd's streaming decoder
//! reads, it reads too, to the same length. The bytes can differ, and only it may succeed, when the
//! frame names a smaller window than it uses; a record's checksum decides those. The buffer stays in
//! proportion to what came out, or to what the blocks that went in can give, whatever the frame's
//! header names.
//!
//! The round trip is checked where Core's compression keeps every amount, as in
//! `packed_coin_roundtrip`: `DecompressAmount(CompressAmount(v)) == v` fails only past
//! `MAX_MONEY`, once the arithmetic wraps, so no record Core writes is left out.

use std::io;

use dash_consensus::coins::compress::{compress_amount, decompress_amount};
use dash_consensus::coins::{BlockUndo, BlockUndoRef};
use dash_consensus::primitives::ReadErrorKind;
use dashd_store::flatfile::{
    FlatRead, MAX_UNDO_RECORD_SIZE, RecordSize, UNDO_CHECKSUM_SIZE, UNDO_STREAM_FIRST_READ,
    read_undo_stream, undo_checksum, unpack,
};
use node_l1::Divergence;

const PREV: [u8; 32] = [0x5a; 32];
const MAGIC: [u8; 4] = [0xbf, 0x0c, 0x6b, 0xbd];
const CHECKSUM: usize = UNDO_CHECKSUM_SIZE as usize;
/// A size field's bit for a compressed payload.
const COMPRESSED: u32 = 1 << 31;
/// The most that one zstd block gives.
const BLOCK: usize = 128 * 1024;

/// A file in memory.
struct Mem(Vec<u8>);

impl FlatRead for Mem {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let at =
            usize::try_from(offset).map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let bytes = at
            .checked_add(buf.len())
            .and_then(|end| self.0.get(at..end))
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(bytes);
        Ok(())
    }
}

/// What Core throws, as `UndoReadFromDisk` logs it after its prefix.
fn thrown(what: &str) -> String {
    format!("Deserialize or I/O error - {what}: iostream error")
}

/// Core's read of the record at the start of `tail` under the size field `size`: the record and the
/// length it consumed, or the line `UndoReadFromDisk` logs after its prefix.
fn reference(tail: &[u8], size: u32) -> (Result<BlockUndo, String>, Option<usize>) {
    let eof = || thrown("AutoFile::read: end of file");
    let size = RecordSize::from_field(size.to_le_bytes());
    let stored = size.stored as usize;
    let mut unpacked = Vec::new();
    if size.compressed {
        if size.stored > MAX_UNDO_RECORD_SIZE {
            let limit = "ZstdFileReader::read: record decompresses to more than its limit";
            return (Err(thrown(limit)), None);
        }
        if stored + CHECKSUM > tail.len() {
            return (Err(eof()), None);
        }
        if let Err(e) = unpack(&tail[..stored], MAX_UNDO_RECORD_SIZE, &mut unpacked) {
            return (Err(format!("Deserialize or I/O error - {e}")), None);
        }
    }
    let payload = if size.compressed {
        &unpacked[..]
    } else {
        &tail[..stored.min(tail.len())]
    };
    let mut rest = payload;
    match BlockUndoRef::decode(&mut rest) {
        Err(e) if e.kind != ReadErrorKind::EndOfData => (Err(thrown(&e.kind.to_string())), None),
        Err(_) if size.compressed || payload.len() == stored => {
            (Err(thrown("ZstdFileReader::read: end of data")), None)
        }
        Err(_) => (Err(eof()), None),
        Ok(undo) => {
            let consumed = payload.len() - rest.len();
            let end = if size.compressed {
                stored
            } else {
                consumed
            };
            let after = &tail[end..];
            let out = match after.first_chunk::<CHECKSUM>() {
                None => Err(eof()),
                Some(sum) if undo_checksum(&PREV, &payload[..consumed]) != *sum => {
                    Err("Checksum mismatch".to_owned())
                }
                Some(_) => Ok(undo.to_block_undo()),
            };
            (out, Some(consumed))
        }
    }
}

fn file(flags: u8, size: u32, tail: &[u8]) -> (Mem, u64) {
    if flags & 4 != 0 {
        return (Mem([&[0, 0][..], tail].concat()), 2);
    }
    (Mem([&MAGIC[..], &size.to_le_bytes(), tail].concat()), 8)
}

fn read(
    flags: u8,
    size: u32,
    tail: &[u8],
    first: u64,
) -> Result<Result<BlockUndo, String>, Divergence> {
    let (mem, pos) = file(flags, size, tail);
    let mut buf = Vec::new();
    let out = read_undo_stream(&mem, pos, &PREV, &mut buf, first, |u| u.to_block_undo());
    if size & COMPRESSED == 0 && buf.len() > tail.len() {
        return Err(Divergence {
            field: "the buffer outgrew the file",
        });
    }
    Ok(out.map_err(|e| e.to_string()))
}

/// The first frame of `stored` by zstd's streaming decoder, until it has given more than `max`
/// bytes: what came out, and the error if it failed.
fn streamed(stored: &[u8], max: usize) -> (Vec<u8>, Option<&'static str>) {
    let mut zstd = zstd_safe::DCtx::create();
    let mut input = zstd_safe::InBuffer::around(stored);
    let (mut out, mut chunk) = (Vec::new(), vec![0; BLOCK]);
    while out.len() <= max {
        let mut output = zstd_safe::OutBuffer::around(&mut chunk[..]);
        let left = match zstd.decompress_stream(&mut output, &mut input) {
            Ok(left) => left,
            Err(code) => return (out, Some(zstd_safe::get_error_name(code))),
        };
        let given = output.pos();
        out.extend_from_slice(&chunk[..given]);
        if left == 0 {
            break;
        }
        if given == 0 && input.pos() == stored.len() {
            return (out, Some("the frame is cut"));
        }
    }
    (out, None)
}

fn check_unpack(stored: &[u8], max: u32) -> Result<(), Divergence> {
    let mut out = Vec::new();
    let got = unpack(stored, max, &mut out);
    let max = max as usize;
    let (want, error) = streamed(stored, max);
    let most = match got {
        Ok(()) => 2 * out.len(),
        // A block has at least four bytes.
        Err(_) => stored.len() / 4 * BLOCK,
    };
    if out.capacity() > most.max(4 * stored.len()).max(64 * 1024) {
        return Err(Divergence {
            field: "unpack's buffer",
        });
    }
    let agrees = match got {
        Ok(()) => error.is_some() || out.len() == want.len(),
        Err(_) => error.is_some() || want.len() > max,
    };
    if !agrees {
        return Err(Divergence {
            field: "unpack against zstd's stream",
        });
    }
    Ok(())
}

pub(super) fn check(data: &[u8]) -> Result<(), Divergence> {
    let Some((head, tail)) = data.split_at_checked(10) else {
        return Ok(());
    };
    let flags = head[0];
    let first = match head[1] {
        0 => UNDO_STREAM_FIRST_READ,
        n => u64::from(n),
    };
    let field = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap_or_default());
    let (mut size_a, size_b) = (field(&head[2..6]), field(&head[6..10]));
    if flags & 16 != 0 {
        check_unpack(tail, size_a % (1 << 22))?;
    }
    let mut tail = tail.to_vec();
    let (_, consumed) = reference(&tail, !COMPRESSED);
    if let Some(consumed) = consumed {
        if flags & 1 != 0 {
            tail.resize(tail.len().max(consumed + CHECKSUM), 0);
            let sum = undo_checksum(&PREV, &tail[..consumed]);
            tail[consumed..consumed + CHECKSUM].copy_from_slice(&sum);
        }
        if flags & 2 != 0 {
            size_a = u32::try_from(consumed).unwrap_or(u32::MAX);
        }
    }
    let want = |size| match flags & 4 {
        0 => reference(&tail, size).0,
        _ => Err("OpenUndoFile failed".to_owned()),
    };
    if read(flags, size_a, &tail, first)? != want(size_a) {
        return Err(Divergence {
            field: "size A against Core's stream",
        });
    }
    if read(flags, size_b, &tail, UNDO_STREAM_FIRST_READ)? != want(size_b) {
        return Err(Divergence {
            field: "size B against Core's stream",
        });
    }
    let want = reference(&tail, !COMPRESSED).0;
    if let Some(consumed) = consumed.filter(|_| flags & 8 != 0) {
        let (record, sum) = tail.split_at(consumed);
        let mut packed = Vec::with_capacity(zstd_safe::compress_bound(consumed));
        zstd_safe::compress(&mut packed, record, 1).map_err(|_| Divergence {
            field: "a record that zstd does not compress",
        })?;
        let size = packed.len() as u32 | COMPRESSED;
        packed.extend_from_slice(sum);
        if read(0, size, &packed, first)? != want {
            return Err(Divergence {
                field: "the compressed record against the plain one",
            });
        }
    }
    let amounts_kept = |undo: &BlockUndo| {
        let mut coins = undo.txs.iter().flat_map(|tx| &tx.coins);
        coins.all(|c| decompress_amount(compress_amount(c.value() as u64)) == c.value() as u64)
    };
    if let Ok(undo) = &want
        && amounts_kept(undo)
    {
        let bytes = undo.core_bytes();
        let again = BlockUndo::decode(&mut bytes.as_slice()).map_err(|_| Divergence {
            field: "re-encoded record does not decode",
        })?;
        if &again != undo {
            return Err(Divergence {
                field: "record round trip",
            });
        }
    }
    Ok(())
}
