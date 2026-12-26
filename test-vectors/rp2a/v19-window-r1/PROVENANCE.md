# RP2a observer goldens: `v19-window-r1`

Dash Core v24.1.0-rc.3's replies to the evo DIFF tests' calls on `v19-window-r1`, recorded by `golden::record_goldens` in `rdashd/tests/rpc_diff_evo/golden.rs` (its module docs give the format and the comparison kinds) while each test compared dashd with rdashd live.

| | |
|---|---|
| Recorded | 2026-12-26T01:16:41Z |
| Command | `cargo test -p rdashd --test rpc_diff_evo -- --ignored --exact golden::record_goldens` |
| dashd | `/work/scratch/sw-v24/rel-rc3/x/dashcore-24.1.0-rc.3/bin/dashd` (`contrib/setup-dashd.py`), sha256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e` |
| Chain | `dashd-chainstate/tests/data/v19-window/r1/chain.txt`, by `submitblock` |
| Node args | `-datadir=<tmp> -regtest -printtoconsole=0 -listen=0 -rpcport=<free> -rpcuser=u -rpcpassword=p`, dashd also `-disablewallet`, then the section's args |
| Peers | none: `-listen=0`, no `-connect` or `-addnode`, and regtest has no seeds |
| `replies.jsonl.zst` sha256 | `6129397e0c5e6bc65df833107365e441766f9ef747a4d6e9b0372b8bf73275db` |
| Calls | 315 in 1 sections |

## Sections

| # | Test | Section args | Mock time | Calls | Internal bugs |
|---|---|---|---|---|---|
| 0 | `quorum_pre_v19_key_after_v19_matches_dashd` | `-dip3params=2:2 -testactivationheight=v20@1000000 -testactivationheight=mn_rr@1000000 -testactivationheight=dip0024@1000000 -vbparams=testdummy:-2:0 -testactivationheight=v19@212 -testactivationheight=v24@1000000 -txindex=0` | not set | 315 | 0 |

The `protx list/info/listdiff` pairs pin the mock time to 1767225600 once the chain is replayed, so `metaInfo` and its `*Elapsed` fields are fixed; the other pairs compare no reply that reads the clock.
