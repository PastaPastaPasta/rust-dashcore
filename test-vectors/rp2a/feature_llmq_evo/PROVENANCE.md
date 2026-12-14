# RP2a observer goldens: `feature_llmq_evo`

Dash Core v24.0.6's replies to the evo DIFF tests' calls on `feature_llmq_evo`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-10T15:34:00Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `~/.rust-dashcore-test/dashcore-24.0.6/bin/dashd` (`contrib/setup-dashd.py`), sha256 `9fa749c4102e8e443a691eb0a2bb5175183345ad897b845795f0a0553367e1a2` |
| Chain | `test-vectors/statedigest/regtest-v24/feature_llmq_evo/node0/blocks.dat.zst`, by `submitblock` |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `d219bb8a961a3c5fb95601dcd782de8620144e7380f6275cbcad808290e3cb63` |
| Calls | 6797 in 7 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `protx_diff_evo_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0 -deprecatedrpc=service` | not set | 1122 | 0 |
| 1 | `protx_diff_evo_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0` | not set | 1113 | 0 |
| 2 | `protx_list_info_listdiff_evo_match_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0` | `[1767225600]` pinned after the replay | 1619 | 0 |
| 3 | `protx_list_info_listdiff_evo_match_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0 -deprecatedrpc=service` | `[1767225600]` pinned after the replay | 1619 | 0 |
| 4 | `masternode_list_evo_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0` | not set | 459 | 0 |
| 5 | `masternode_list_evo_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320 -txindex=0 -deprecatedrpc=service` | not set | 459 | 0 |
| 6 | `masternode_payments_evo_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@100 -testactivationheight=mn_rr@320` | not set | 406 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
