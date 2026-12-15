# RP2a observer goldens: `fresh`

Dash Core v24.0.6's replies to the evo DIFF tests' calls on `fresh`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-14T21:54:29Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `~/.rust-dashcore-test/dashcore-24.0.6/bin/dashd` (`contrib/setup-dashd.py`), sha256 `9fa749c4102e8e443a691eb0a2bb5175183345ad897b845795f0a0553367e1a2` |
| Chain | none: the pairs start on a fresh regtest chain |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `48b6d5bf015fa67ace1d710f8617d545418630cf4180461c21496b18fb010004` |
| Calls | 448 in 4 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `family_usage_matches_dashd_v24` | `-txindex=0` | not set | 17 | 0 |
| 1 | `quorum_parameter_forms_match_dashd` | `-txindex=0` | not set | 199 | 0 |
| 2 | `quorum_parameter_forms_match_dashd` | `-txindex=0 -deprecatedrpc=permissive_bool` | not set | 199 | 0 |
| 3 | `evodb_verify_matches_dashd` | `-txindex=0` | `[1700000000]` pinned after the replay | 33 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
