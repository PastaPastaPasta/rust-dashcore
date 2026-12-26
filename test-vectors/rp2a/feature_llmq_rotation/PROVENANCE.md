# RP2a observer goldens: `feature_llmq_rotation`

Dash Core v24.1.0-rc.3's replies to the evo DIFF tests' calls on `feature_llmq_rotation`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-26T01:16:41Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `/work/scratch/sw-v24/rel-rc3/x/dashcore-24.1.0-rc.3/bin/dashd` (`contrib/setup-dashd.py`), sha256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e` |
| Chain | `test-vectors/statedigest/regtest-v24/feature_llmq_rotation/node0/blocks.dat.zst`, by `submitblock` |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `dca3cbae3b6954e24ff16a0ee8922892d7c63ba63587e22a20ec95b9eda06c22` |
| Calls | 4472 in 6 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `protx_diff_rotation_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0` | not set | 1365 | 0 |
| 1 | `quorum_rotation_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0` | not set | 1278 | 0 |
| 2 | `quorum_rotation_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0 -deprecatedrpc=permissive_bool -deprecatedrpc=service` | not set | 573 | 0 |
| 3 | `quorum_dkginfo_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0 -watchquorums` | not set | 608 | 0 |
| 4 | `quorum_dkginfo_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0` | not set | 5 | 0 |
| 5 | `quorum_rotationinfo_matches_dashd` | `-llmqtestinstantsendparams=4:4 -llmqtestparams=4:4 -llmqtestplatformparams=4:4 -vbparams=testdummy:999999999999:999999999999 -dip3params=2:2 -testactivationheight=v20@300 -testactivationheight=mn_rr@300 -testactivationheight=v24@1000000 -txindex=0` | not set | 643 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
