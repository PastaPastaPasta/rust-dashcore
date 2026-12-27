# RP2a observer goldens: `fresh`

Dash Core v24.1.0-rc.3's replies to the evo DIFF tests' calls on `fresh`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-26T01:16:41Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `/work/scratch/sw-v24/rel-rc3/x/dashcore-24.1.0-rc.3/bin/dashd` (`contrib/setup-dashd.py`), sha256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e` |
| Chain | none: the pairs start on a fresh regtest chain |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `0aa5fc245c0c6c53a20d35384290c64b358024bab638619733d16356c967eed0` |
| Calls | 466 in 4 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `family_usage_matches_dashd_v24` | `-txindex=0` | not set | 17 | 0 |
| 1 | `quorum_parameter_forms_match_dashd` | `-txindex=0` | not set | 199 | 0 |
| 2 | `quorum_parameter_forms_match_dashd` | `-txindex=0 -deprecatedrpc=permissive_bool` | not set | 199 | 0 |
| 3 | `evodb_verify_matches_dashd` | `-txindex=0` | `[1700000000]` pinned after the replay | 51 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
