# RP2a observer goldens: `feature_dip3_deterministicmns`

Dash Core v24.1.0-rc.3's replies to the evo DIFF tests' calls on `feature_dip3_deterministicmns`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-26T01:16:41Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `/work/scratch/sw-v24/rel-rc3/x/dashcore-24.1.0-rc.3/bin/dashd` (`contrib/setup-dashd.py`), sha256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e` |
| Chain | `test-vectors/statedigest/regtest-v24/feature_dip3_deterministicmns/node0/blocks.dat.zst`, by `submitblock` |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `5a7fd019aec3ae47fad87ccb49ff29df3b046e3d117990ff318b8cd133e66795` |
| Calls | 4430 in 7 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `protx_diff_dip3_matches_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0` | not set | 834 | 0 |
| 1 | `protx_diff_dip3_matches_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0 -deprecatedrpc=permissive_bool` | not set | 323 | 0 |
| 2 | `protx_list_info_listdiff_dip3_match_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0` | `[1767225600]` pinned after the replay | 1200 | 0 |
| 3 | `protx_list_info_listdiff_dip3_match_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0 -deprecatedrpc=permissive_bool` | `[1767225600]` pinned after the replay | 1200 | 0 |
| 4 | `masternode_list_dip3_matches_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0` | not set | 331 | 0 |
| 5 | `masternode_payments_dip3_matches_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000` | not set | 283 | 0 |
| 6 | `masternode_payments_no_txindex_matches_dashd` | `-budgetparams=10:10:10 -dip3params=135:150 -testactivationheight=v24@1000000 -txindex=0` | not set | 259 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
