# Compact-filter serving fixtures

Recorded from the release dashd that each file's header names, by the kind `p2p` of
`contrib/node/pin-recordings/remake.py` ([PROVENANCE.md](PROVENANCE.md)):

- Recorder: `contrib/node/p6b-cfilters-transcripts/capture.py`
- Node arguments and mock time are recorded in each fixture. The serving node runs
  `-regtest -blockfilterindex=1 -peerblockfilters=1`; the negative-service node runs
  `-regtest -blockfilterindex=1 -peerblockfilters=0`.

The tool verifies the binary SHA256 before starting a node. It records real blocks, waits for
all peers to settle, and records large payloads by digest. Request payloads and all filter
responses are compared exactly by `dashd_cfilters_transcripts`; only the shared replayer's
existing handshake and nonce masks apply.

`serve-cfilters` starts with 1,100 blocks and extends the active chain to height 2,000 to
exercise the 2,000/2,001 header boundary and two checkpoint intervals. A formerly active
height-1,000 fork is replayed after its height-999 parent and before the replacement branch.
The replacement height-1,000 block pays `OP_2`, so it differs from the stale `OP_TRUE` block
under the frozen clock. The tool clears the temporary manual invalidation after the longer
branch wins, retaining a valid side chain for serving. It waits for the basic index to sync.

The fixtures cover 1,000/1,001 filters; 2,000/2,001 filter hashes; zero and nonzero previous
headers; empty, one-interval and two-interval checkpoints; side-chain filters, headers and
checkpoints; unknown types and block hashes; reversed ranges; and all three requests without
the compact-filter service. Valid capture steps assert their reply counts; invalid steps
assert disconnection. The test suite additionally covers missing index records, unvalidated
and old side-chain stops, and checkpoint caching across a reorg.
