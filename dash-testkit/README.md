# dash-testkit

A regtest harness for running `rdashd` beside Dash Core's `dashd` (PLAN O16; PRD US-DEV-09,
REL-5.7). It is test-only (layer T), so use it only as a dev-dependency.

It wraps dash-spv's `test-utils` without moving them. `DashCoreNode`, `DashdTestContext` and the
`contrib/setup-dashd.py` environment stay in dash-spv and are re-exported here. On top of them it
provides:

| Item | What it does |
|---|---|
| `RustNode` | Runs `rdashd` in an owner-only (0700) data directory with its own `HOME`, and takes optional mock time, P2P, RPC and extra arguments. It is started once the process is still running, this run logged `init message: Done loading`, and the pid file names it; this run's log must also hold `rdashd version`, so another binary at `RDASHD_PATH` (Dash Core, say) fails with `StartError::NotRdashd`. An unsupported option comes back as `StartError::Refused { option, owner }`. Arguments that daemonize (`-daemon`, `-daemonwait`), set what the harness owns (the chain, `-datadir`, `-debuglogfile`, `-pid`, `-shrinkdebugfile`, `-conf`, `-includeconf`) or what it reports (`-mocktime`, `-listen`, `-port`, `-bind`, `-connect`, `-server`, `-rpcport`, `-rpcbind`, and `-rpcuser`, `-rpcpassword`, `-rpcauth`, which would remove the cookie) are refused before anything starts. It always passes `-daemon=0 -daemonwait=0`, which override a `dash.conf` in an existing data directory (other conf settings still apply, so keep option-bearing confs out of test datadirs), and `-shrinkdebugfile=0`, so a restart on a debug.log over 11 MB still finds its own lines. `stop()` sends SIGTERM to the spawned process and returns its pid, exit status and this run's debug.log; it is cancel-safe, so a `timeout` around it still leaves the node to be killed. Dropping a node kills it, and on Linux the node also dies with the thread that started it (`PR_SET_PDEATHSIG`): start nodes on a thread that outlives them, not in `spawn_blocking` or `block_in_place`. P2P and RPC stay off (`-listen=0 -server=0`) unless configured. |
| `MixedNetwork` | Starts N `dashd` and M `rdashd` regtest nodes on one mock clock. Ports come from dash-spv's shared per-process allocator; rdashd's are taken after the dashd nodes are up. For edges, a dashd uses `addnode onetry` and an rdashd gets `-connect`/`-listen`. `start` returns once every edge is a peer: each dashd edge's peer has sent its `version`, and each dashd has as many handshaken inbound peers as edges lead into it. dashd arguments are held to the same rules. `advance_mocktime` tries every node and moves the network's clock even if some fail; the error names the nodes left behind. |
| `MockTime` | Gives every node the same `-mocktime` at start, then `setmocktime` on `advance`. |
| `NodeRpc` | A one-method JSON-RPC trait. `dashcore_rpc::Client` implements it, which serves dashd today and rdashd from RP0. |
| `NodeImpl` | The `DASHD_IMPL` switch, which lives in dash-spv. |
| `TestDir` | A 0700 temporary directory, retained like dash-spv's datadirs. |
| `keys::derive_basic_bls_key` | The fixtures' basic-scheme BLS key number `index` under a 32-byte seed (`SHA-256("dash-testkit/basic-bls/v1" ‖ seed ‖ index BE)`, then IETF KeyGen), as base-sdk byte bags. `testkit-keys bls-derive (--seed <64-hex> | --seed-file <path>) --index <u32> [--count <n>]` prints them (the seed file must be a regular file with no group or other permission bits) as JSON lines in Core's RPC hex. Built without the default `harness` feature, so `default-features = false` pulls in no dash-spv or tokio. Vectors: `test-vectors/evo-v24/derive-kat.json`. |
| `mixnet::contract` | O12b's mixed-network contract (PLAN-O12b §4 O12b-1): the observation-log records (one flat JSON `Envelope` per line, `v` 1, strict kinds and fields) and the `RolePlan` that gives each slot (`node0`, `reg<i>`, `evo<i>`) a label, what it runs and whether a dashd twin does its DKG, from a preset, the Rust-masternode caps (`RDASHD_MN_CAPS`) and the context. The preset table is in the module doc. `mixnet-plan --preset <P> --caps <none\|cap,...> --context <regtest\|devnet>` prints a plan; `mixnet/plan-{regtest,rehearsal,devnet}.json` are its output. Pure, and built without `harness`. |

## Environment

| Variable | Effect |
|---|---|
| `DASHD_PATH`, `DASHD_TEST_DATA`, `DASHD_MN_DATADIR` | From `eval $(python3 contrib/setup-dashd.py)`. `MixedNetwork` takes its dashd from `DASHD_PATH`. |
| `RDASHD_PATH` | The rdashd binary, required by `RustNode` and by `DASHD_IMPL=rdashd`, which check from its debug.log that it is rdashd. There is no fallback, so a stale build is never tested: run `cargo build -p rdashd` and point `RDASHD_PATH` at a copy of `target/debug/rdashd` (`cargo test --workspace` rebuilds that file with test features). CI's node-runtime group does this. |
| `DASHD_IMPL=rdashd` | dash-spv's `DashdTestContext` and `MasternodeTestContext` start rdashd in place of dashd, with the same arguments. They check that the node is rdashd, and a missing RPC miner fails the test rather than skipping it. |
| `DASHD_FRONT=rdashd` | The same contexts start their dashd as before, then an rdashd (`RDASHD_PATH`) that follows it, and give the client only the rdashd's address. See "The dashd suites behind an rdashd". |
| `DASHD_FRONT_CACHE` | A directory for the front's synced copies of the fixture chains. Without it every test syncs its chain from genesis. Each rdashd binary gets a subdirectory of its own; delete old ones by hand. |
| `DASHD_TEST_RETAIN_DIR`, `DASHD_TEST_RETAIN_ALWAYS` | Copy a failed test's directory (or every test's) to `<dir>/<test name>/<label>`. A failed setup is retained too: a dash-spv context whose setup panics before the context exists (in a node's start, say), and an rdashd that fails a `MixedNetwork` start (the error says where). |
| `DASHD_TEST_LOG` | rdashd also prints its log to the test's console (`-printtoconsole=1`). |
| `SKIP_DASHD_TESTS` | Skips the tests that start dashd. |

## What runs against today's rdashd

rdashd today is the process shell from ND1. It has init, the Core-format debug.log, the pid file, the data directory lock, SIGTERM shutdown and `-mocktime`.

| Test | State |
|---|---|
| `rust_node`: start/init log/pid, the stopped pid is the spawned one, daemon arguments and daemonizing confs, owner-only datadir (also when it existed as 0755), lock (in turn and two at once), ready-then-exit and a foreign pid file are not started, restart (also past 11 MB of debug.log), start mocktime, refusal with owner, Dash Core as rdashd refused, an abandoned stop still kills, the node dies with its starting thread (Linux), clean shutdown | runs |
| `retain`: a panicking test's node, a refused rdashd's network (no panic) and a switched dash-spv start that panics, under `DASHD_TEST_RETAIN_DIR` | runs (needs `DASHD_TEST_DATA`) |
| `mixed_network`: 2 dashd (connected, handshaken at both ends) + 1 rdashd process on one mock clock; unit test: an accepted connection without a handshake is not an edge | runs |
| `wrong_binary`: Dash Core at `RDASHD_PATH` under `DASHD_IMPL=rdashd` is refused by dash-spv's harness | runs (needs `DASHD_TEST_DATA`) |
| `rust_node::serves_rpc_and_follows_setmocktime` | ignored: needs RP0 |
| `mixed_network::dashd_and_rdashd_connect_both_ways` | ignored: needs P2b and P2a-net |
| `mixed_network::advance_mocktime_moves_every_node` | ignored: needs RP0, plus P2a-net or P2b |

## The dashd suites behind an rdashd (`DASHD_FRONT=rdashd`)

dashd keeps the wallet, the miner and the spork key, an rdashd follows it with `-connect`, and the
SPV client gets only the rdashd's address. So every block, filter, transaction, InstantSend lock
and ChainLock the client sees comes from rdashd. Use a release rdashd: a debug one takes several
minutes to sync the 40,000-block fixture chain.

```bash
eval $(python3 contrib/setup-dashd.py)
cargo build --release -p rdashd
export RDASHD_PATH=$PWD/target/release/rdashd DASHD_FRONT=rdashd DASHD_FRONT_CACHE=<directory>
cargo test -p dash-spv --test dashd_sync -- --test-threads=4
cargo test -p dash-spv --test dashd_masternode -- --test-threads=4
cargo test -p dash-spv-ffi --test dashd_sync -- --test-threads=4
```

Measured on 2026-12-22 at 05de0f5ca9, with dashd 23.1.0 behind a release rdashd of that commit:

| Suite | Tests | Result |
|---|---|---|
| dash-spv `dashd_sync` | 53 | 53 pass |
| dash-spv `dashd_masternode`, `tests_bip37` included | 17 | 17 pass |
| dash-spv-ffi `dashd_sync` | 7 | 7 pass |

The masternode suite needs dashd's sporks at the rdashd, which the harness has dashd sign again for
it. Without them `test_quorum_mined_after_start_is_verified_on_arrival` failed in 2 of 5 runs.

What such a run does not show: the rdashd runs with `-maxtipage` at its largest value, because the
fixture chains' tips are old and a node in initial block download relays no transactions, and with
`-checkblockindex=0`, because regtest's default walks the whole block index at every header. The
masternode suite moves its masternode sync along with `mnsync next`, as it does dashd's.
`generate_blocks` returns once the rdashd has the new blocks.

`tests_bip37` in `dashd_masternode` is a raw BIP37 client: it checks that a filtered block arrives
as `merkleblock`, then its transactions, then their InstantSend locks.

## The dashd suites as rdashd (`DASHD_IMPL=rdashd`)

This was measured at f4046b5f5 plus this branch, on 2026-10-13. Run it with
`DASHD_IMPL=rdashd cargo test -p <crate> --test <suite> -- --test-threads=4`.

| Suite | Tests | Result | First wall |
|---|---|---|---|
| dash-spv `dashd_sync` | 37 | 0 pass | Core data directory refused |
| dash-spv `dashd_masternode` | 10 | 0 pass | Core data directory refused |
| dash-spv-ffi `dashd_sync` | 7 | 0 pass | Core data directory refused |

Every suite starts its node on a prebuilt Dash Core regtest data directory (`DASHD_TEST_DATA`,
`DASHD_MN_DATADIR`). rdashd refuses to write into a Core data directory; importing one is CH5
(`-importcoredatadir`). The next walls are rdashd's refusals of the harness's own arguments,
found by removing them one at a time on an empty data directory. Each is listed with its owning
row:

| Option | Owner | Suites |
|---|---|---|
| `-blockfilterindex=1` (with `-peerblockfilters`) | IX1 | all |
| `-txindex=1` | IX1 | masternode (Core requires it with `-masternodeblsprivkey`) |
| `-bind`, `-listen=1`, `-port` | P2b | all |
| `-peerbloomfilters`, `-whitelist` | P4 | all |
| `-wallet`, `-fallbackfee` | WL2a | all (dashd's wallet funds and mines the tests) |
| `-sporkkey` | SP0 | masternode |
| `-server`, `-rpcport`, `-rpcbind`, `-rpcallowip` | RP0 | all |

Even with all of those in place, the suites drive dashd's wallet RPCs (`sendtoaddress`,
`generatetoaddress` and others). Before rdashd can stand in, they need either rdashd's wallet
(WL2a) or a fixture rebuilt for a wallet-less node. Running the suites as rdashd `-spv`, where the
SPV client is rdashd itself, comes with SB18 (DEC-81).
