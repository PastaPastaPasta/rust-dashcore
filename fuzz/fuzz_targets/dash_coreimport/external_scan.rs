//! `external_scan`: Core's `-reindex`/`-loadblock` scanner (`dash_coreimport::blockfiles::external`)
//! on arbitrary files. Every block it hands over must be exactly one block as the independent
//! cursor decoder (`dash_coreimport::tx::read_block`) reads it, and every header and block must
//! start the data of the record at its position, which may be stored compressed.

use std::borrow::Cow;

use dash_coreimport::Hash256;
use dash_coreimport::blockfiles::external::{
    ExternalBlockSink, Flow, HeaderStatus, MAX_BLOCK_SIZE, StreamError, load_external_block_file,
};
use dash_coreimport::blockfiles::{RecordSize, unpack};
use honggfuzz::fuzz;

const MAGIC: [u8; 4] = [0xfc, 0xc1, 0xb7, 0xdc];

struct Sink<'a> {
    file: &'a [u8],
    blocks: usize,
}

impl Sink<'_> {
    /// The data of the record at `pos`.
    fn data(&self, pos: u64) -> Cow<'_, [u8]> {
        let start = pos as usize;
        let size = RecordSize::from_field(self.file[start - 4..start].try_into().unwrap());
        let stored = &self.file[start..start + size.stored as usize];
        if !size.compressed {
            return Cow::Borrowed(stored);
        }
        let mut plain = Vec::new();
        unpack(stored, MAX_BLOCK_SIZE, &mut plain).unwrap();
        Cow::Owned(plain)
    }
}

impl ExternalBlockSink for Sink<'_> {
    fn header(&mut self, header: &[u8; 80], _: &Hash256, pos: u64) -> HeaderStatus {
        assert!(self.data(pos).starts_with(header));
        // Exercise every path, driven by the input.
        match header[0] % 4 {
            0 => HeaderStatus::UnknownParent,
            1 => HeaderStatus::Stored,
            _ => HeaderStatus::New,
        }
    }

    fn block(&mut self, block: &[u8], _: &Hash256, pos: u64) -> Flow {
        assert!(self.data(pos).starts_with(block));
        if let Err(e) = dash_coreimport::tx::read_block(block) {
            panic!("the scanner and the cursor decoder disagree on a block at {pos}: {e}");
        }
        self.blocks += 1;
        if block[1] == 0xff {
            Flow::Stop
        } else {
            Flow::Continue
        }
    }

    fn after(&mut self, hash: &Hash256) -> Flow {
        if hash[0] == 0xff && hash[1] == 0xff {
            Flow::Stop
        } else {
            Flow::Continue
        }
    }

    fn unexpected_data(&mut self, offset: u64, _error: StreamError) {
        // Core logs `nRewind - 1`: a record's last byte, or a torn one's message start.
        assert!(offset < self.file.len() as u64);
    }
}

fn do_test(data: &[u8]) {
    let mut sink = Sink {
        file: data,
        blocks: 0,
    };
    let report = load_external_block_file(data, MAGIC, &mut sink);
    assert!(sink.blocks as u64 <= report.headers.count);
}

fn main() {
    loop {
        fuzz!(|data| {
            do_test(data);
        });
    }
}

#[cfg(all(test, fuzzing))]
mod tests {
    #[test]
    fn duplicate_crash() {
        super::do_test(&[]);
    }
}
