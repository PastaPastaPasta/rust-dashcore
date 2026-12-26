//! The payload of a block or undo record: its size field, and the zstd frame that dashd v24.1
//! stores in place of the serialized data with `-blockcompression`. rdashd reads such records and
//! writes none.

use std::fmt;

use zstd_safe::DCtx;
use zstd_safe::zstd_sys::ZSTD_ErrorCode;

use crate::flatfile::blocks::IOS_FAILURE;

/// Set in a record's size field when the payload is one zstd frame of the serialized data.
// Core (v24.1.0-rc.3): node/blockstorage.h BLOCK_RECORD_COMPRESSED
const COMPRESSED: u32 = 1 << 31;

/// The room [`unpack`] starts with for a small frame.
const FIRST_ROOM: usize = 64 * 1024;

/// A record's size field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordSize {
    /// The payload's bytes in the file.
    pub stored: u32,
    /// The payload is one zstd frame of the serialized data ([`unpack`]).
    pub compressed: bool,
}

impl RecordSize {
    pub const fn from_field(field: [u8; 4]) -> Self {
        let field = u32::from_le_bytes(field);
        Self {
            stored: field & !COMPRESSED,
            compressed: field & COMPRESSED != 0,
        }
    }
}

/// Why [`unpack`] failed; its display is what Core's `ZstdFileReader` throws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnpackError {
    /// The record ends inside the frame.
    Truncated,
    /// The frame holds more than the limit.
    TooLarge,
    /// zstd refused the frame, by its name for the error.
    Zstd(&'static str),
    OutOfMemory,
}

impl UnpackError {
    fn zstd(code: zstd_safe::ErrorCode) -> Self {
        if is(code, ZSTD_ErrorCode::ZSTD_error_srcSize_wrong) {
            Self::Truncated
        } else {
            Self::Zstd(zstd_safe::get_error_name(code))
        }
    }
}

// Core (v24.1.0-rc.3): util/zstd.cpp ZstdFileReader::read
impl fmt::Display for UnpackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self {
            Self::Truncated => "truncated frame",
            Self::TooLarge => "record decompresses to more than its limit",
            Self::Zstd(name) => name,
            Self::OutOfMemory => return f.write_str("std::bad_alloc"),
        };
        write!(f, "ZstdFileReader::read: {what}{IOS_FAILURE}")
    }
}

impl std::error::Error for UnpackError {}

/// zstd returns an error as its negated code.
fn is(code: zstd_safe::ErrorCode, error: ZSTD_ErrorCode) -> bool {
    code == (error as usize).wrapping_neg()
}

/// Decompresses the zstd frame at the start of `stored` into `out`, at most `max` bytes. What
/// follows the frame is ignored, as in Core.
///
/// `out` grows with the data that comes out, never to a size because the frame's header names it:
/// it starts at a small multiple of the stored bytes and doubles when they fill it.
// Core (v24.1.0-rc.3): util/zstd.cpp ZstdDecompress, ZstdFileReader::read
pub fn unpack(stored: &[u8], max: u32, out: &mut Vec<u8>) -> Result<(), UnpackError> {
    out.clear();
    let max = max as usize;
    let end = zstd_safe::find_frame_compressed_size(stored).map_err(UnpackError::zstd)?;
    let frame = &stored[..end];
    let mut zstd = DCtx::try_create().ok_or(UnpackError::OutOfMemory)?;
    let mut room = stored.len().saturating_mul(4).max(FIRST_ROOM).max(out.capacity()).min(max);
    loop {
        out.try_reserve_exact(room).map_err(|_| UnpackError::OutOfMemory)?;
        match zstd.decompress(out, frame) {
            Ok(_) if out.len() <= max => return Ok(()),
            Err(code) if !is(code, ZSTD_ErrorCode::ZSTD_error_dstSize_tooSmall) => {
                return Err(UnpackError::zstd(code));
            }
            Err(_) if room < max => room = room.saturating_mul(2).min(max),
            _ => {
                out.clear();
                return Err(UnpackError::TooLarge);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flatfile::tests::compress;

    const MIB: u32 = 1 << 20;

    fn unpacked(stored: &[u8], max: u32) -> Result<Vec<u8>, UnpackError> {
        let mut out = Vec::new();
        unpack(stored, max, &mut out).map(|()| out)
    }

    /// Bytes that zstd can't make much smaller.
    fn noise(len: usize) -> Vec<u8> {
        let mut x = 1_u32;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    /// A frame of `blocks`, stored as they are, whose header names `size`.
    fn raw_frame(size: u32, blocks: &[&[u8]]) -> Vec<u8> {
        // Single segment, and a content size of four bytes.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        frame.extend(size.to_le_bytes());
        for (n, block) in blocks.iter().enumerate() {
            let head = u32::from(n + 1 == blocks.len()) | (block.len() as u32) << 3;
            frame.extend(&head.to_le_bytes()[..3]);
            frame.extend(*block);
        }
        frame
    }

    #[test]
    fn the_size_fields_top_bit_says_compressed() {
        for (field, stored, compressed) in [
            (0, 0, false),
            (0x7fff_ffff, 0x7fff_ffff, false),
            (0x8000_0000, 0, true),
            (0x8000_0123, 0x123, true),
            (u32::MAX, 0x7fff_ffff, true),
        ] {
            let want = RecordSize {
                stored,
                compressed,
            };
            assert_eq!(RecordSize::from_field(field.to_le_bytes()), want);
        }
    }

    /// Data that shrinks little, much, or by a factor of thousands, up to the limit and past it.
    #[test]
    fn a_frame_gives_its_data_up_to_the_limit() {
        for data in [vec![], vec![7], noise(100_000), vec![0; 2_000_000]] {
            let frame = compress(&data);
            let len = data.len() as u32;
            for max in [len, len + 1, 3 * MIB] {
                assert_eq!(unpacked(&frame, max).as_ref(), Ok(&data), "{len} bytes, at most {max}");
            }
            if len > 0 {
                assert_eq!(unpacked(&frame, len - 1), Err(UnpackError::TooLarge), "{len} bytes");
            }
            let padded = [&frame[..], &[0xee; 9]].concat();
            assert_eq!(unpacked(&padded, len), Ok(data), "what follows the frame is ignored");
        }
    }

    /// The caller's buffer may be larger than the limit; the limit holds all the same.
    #[test]
    fn a_large_buffer_does_not_raise_the_limit() {
        let frame = compress(&[5; 1000]);
        let mut out = vec![1; 5000];
        assert_eq!(unpack(&frame, 999, &mut out), Err(UnpackError::TooLarge));
        assert!(out.is_empty());
        unpack(&frame, 1000, &mut out).unwrap();
        assert_eq!(out, [5; 1000]);
    }

    #[test]
    fn a_cut_frame_is_truncated() {
        let frame = compress(&noise(1000));
        for len in 0..frame.len() {
            assert_eq!(unpacked(&frame[..len], MIB), Err(UnpackError::Truncated), "{len} bytes");
        }
        assert_eq!(
            UnpackError::Truncated.to_string(),
            "ZstdFileReader::read: truncated frame: iostream error"
        );
    }

    #[test]
    fn other_bytes_are_no_frame() {
        let mut frame = compress(&noise(1000));
        frame[0] ^= 1;
        let e = unpacked(&frame, MIB).unwrap_err();
        assert_eq!(e, UnpackError::Zstd("Unknown frame descriptor"));
        assert_eq!(e.to_string(), "ZstdFileReader::read: Unknown frame descriptor: iostream error");
    }

    /// DEC-3606: nothing is reserved for the size that the header names. Here it names 400 MB.
    #[test]
    fn a_small_frame_does_not_reserve_what_its_header_names() {
        let honest = raw_frame(5, &[b"ab", b"cde"]);
        assert_eq!(unpacked(&honest, MIB).as_deref(), Ok(&b"abcde"[..]));
        let forged = raw_frame(400_000_000, &[b"ab", b"cde"]);
        let mut out = Vec::new();
        let e = unpack(&forged, crate::flatfile::MAX_UNDO_RECORD_SIZE, &mut out).unwrap_err();
        assert!(matches!(e, UnpackError::Zstd(_)), "{e}");
        assert_eq!(out.capacity(), FIRST_ROOM);
    }

    /// Whatever is damaged, the call returns, and its data stays within the limit.
    #[test]
    fn a_damaged_frame_is_an_error_or_other_data() {
        let frame = compress(&[noise(200), vec![3; 3000]].concat());
        for at in 0..frame.len() * 8 {
            let mut bytes = frame.clone();
            bytes[at / 8] ^= 1 << (at % 8);
            if let Ok(data) = unpacked(&bytes, 4000) {
                assert!(data.len() <= 4000);
            }
        }
    }
}
