# Provenance of the masternode-sync fixtures

Every file here was written by `contrib/node/sp1-transcripts/capture.py` (P2a-core's transcript
format, defined in `contrib/node/p2a-transcripts/capture.py`, plus SP1's `mnsync` check and
`mnsyncreset` input). It ran against the **release** dashd v24.1.0-rc.3 (dashd sha256
`2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`) on 2026-12-26, as part of the
kind `p2p` of the pin's recordings:

```
contrib/node/pin-recordings/remake.py --release …/dashcore-24.1.0-rc.3 --tag v24.1.0-rc.3 \
  --core CORE_CHECKOUT --work DIR p2p
```

The first recordings, of v24.0.0-rc.4, gave the directory its name. Nothing was edited by hand. Each
transcript's header records the dashd version and arguments.
Every node starts from a fresh datadir with `-mocktime=1700000000` (`sim::SIM_START`) and mines one
block before any peer connects. Each `mnsync` line is dashd's `mnsync status` (AssetID, AssetName,
AssetStartTime, Attempt, IsBlockchainSynced, IsSynced) after the segment before it settled.

| Fixture | What happens |
|---|---|
| `mnsync-disabled` | `-disablegovernance=1` (rdashd's default, DEC-510); an outbound, a block-relay-only and an inbound peer; the mock time in 1 s steps. BLOCKCHAIN switches at +36 (30 s timeout with ≤ 3 peers, ticks on a 6 s grid) with `mempool` to the outbound peer only; GOVERNANCE ends at +42. `mnsync reset` at +50; the next tick (+54) disconnects all three `full-sync` peers, and the loss of the last one is an unforced `Reset()`, so BLOCKCHAIN's start time moves to +54 |
| `mnsync-four-peers` | four outbound peers: the switch at +12 (the 6 s timeout with > 3 peers), `mempool` to each |
| `mnsync-blocksonly` | `-blocksonly=1` too (rdashd's node defaults until BL-330): the switch sends no `mempool` |
| `mnsync-governance` | governance on (Core's regtest default): `govsync(0, empty bloom)` to peer 1 at +42 and peer 2 at +48 (Attempt 1, 2), then FINISHED at +72, the 30 s timeout after GOVERNANCE started at +36 |
| `mnsync-allow-sync` | SP1b (DEC-562), `-disablegovernance=1` and a `-whitebind=noban` listener on 127.0.0.1: an outbound peer; BLOCKCHAIN switches at +36 with `mempool` to it. Before the next tick, a manual peer (`addnode onetry`), a `noban` peer through the `-whitebind` listener and a second outbound peer connect. The tick at +42 finishes after looking at peer 1 only, so FINISHED gives all four `full-sync` before the newcomers' first `allow-sync` check. `mnsync reset`; the tick at +48 removes the manual and the noban peer's requests (dashd logs `skipping mnsync restrictions` for both) and keeps them, and disconnects both outbound peers as recently synced |

`<scenario>.netfulfilled.dat` and `<scenario>.mncache.dat` are the files dashd wrote at its clean
`stop` after the transcript. The `netfulfilled.dat` files hold the `mempool-sync`, `full-sync`
and `governance-sync` requests above, with their expiries (300 s after the request, regtest's
`nFulfilledRequestExpireTime`). The `mncache.dat` files hold no masternode, since regtest has
none; the populated vectors are IM1b's rc.3 captures (`dash-coreimport/tests/data/flatfiles/`).

The noban peer dials from 127.0.0.1, a source port below the ephemeral range, and is recorded as P4a's `accept 3 from 127.0.0.1 perm noban`. The replay gives it port
40003 (P4a's 40000+N); no compared byte shows the port, since `addr_recv` is all zeros for
127.0.0.1 on both sides (P2a's masks).

`tests/sync_transcripts.rs` replays the five transcripts with SP1's tick and checks every `mnsync`
line. `tests/core_flatfiles.rs` reads the body of each `.dat` file (and IM1b's) with SP1's codec,
writes it back byte for byte, and compares the result with IM1b's reader.
