# RP2a observer goldens: `feature_llmq_simplepose`

Dash Core v24.1.0-rc.3's replies to the evo DIFF tests' calls on `feature_llmq_simplepose`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-26T01:16:41Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `/work/scratch/sw-v24/rel-rc3/x/dashcore-24.1.0-rc.3/bin/dashd` (`contrib/setup-dashd.py`), sha256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e` |
| Chain | `test-vectors/statedigest/regtest-v24/feature_llmq_simplepose/node0/blocks.dat.zst`, by `submitblock` |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `7cc031044b4fdf78e5cd9207ac4b23b034931608e39fc653be9ae30a2360b64f` |
| Calls | 2975 in 4 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `quorum_simplepose_matches_dashd` | `-llmqtestinstantsendparams=5:3 -llmqtestparams=5:3 -llmqtestplatformparams=5:3 -dip3params=2:2 -testactivationheight=v20@9999 -testactivationheight=mn_rr@9999 -testactivationheight=v24@9999 -txindex=0` | not set | 1261 | 0 |
| 1 | `quorum_simplepose_matches_dashd` | `-llmqtestinstantsendparams=5:3 -llmqtestparams=5:3 -llmqtestplatformparams=5:3 -dip3params=2:2 -testactivationheight=v20@9999 -testactivationheight=mn_rr@9999 -testactivationheight=v24@9999 -txindex=0 -deprecatedrpc=permissive_bool -deprecatedrpc=service` | not set | 560 | 0 |
| 2 | `masternode_list_pose_bans_match_dashd` | `-llmqtestinstantsendparams=5:3 -llmqtestparams=5:3 -llmqtestplatformparams=5:3 -dip3params=2:2 -testactivationheight=v20@9999 -testactivationheight=mn_rr@9999 -testactivationheight=v24@9999 -txindex=0` | not set | 691 | 0 |
| 3 | `masternode_payments_simplepose_matches_dashd` | `-llmqtestinstantsendparams=5:3 -llmqtestparams=5:3 -llmqtestplatformparams=5:3 -dip3params=2:2 -testactivationheight=v20@9999 -testactivationheight=mn_rr@9999 -testactivationheight=v24@9999` | not set | 463 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
