# Platform's calls to Core (P-1)

Dash Core v24.1.0-rc.3's replies to the RPC calls Dash Platform makes in production (PRD 5.3, tier P-1),
those on testnet v24.0.7's, recorded by `contrib/node/platform-p1/record.py`. They are frozen: a reply of rdashd that differs is a
breaking change for Platform and needs the project owner's agreement. Record again only when the
pinned dashd moves or Platform makes a new call. The calls were read in dashpay/platform at e6fba41a54
(2026-12-18): Drive asks for `getdeploymentinfo`, `protx info <hash> <block>` and `protx listdiff 1 <height>`
too, which the PRD's list doesn't have yet.

The addresses in the regtest files are the ones the test framework registered its masternodes with, and the
`user` fields are the names of dashmate's RPC users.

| File | Calls | At | Recorded | sha256 |
|---|---|---|---|---|
| `chainlocks.jsonl.zst` | 392 | regtest run `feature_llmq_chainlocks`, height 346 | 2026-12-26 | `f3c4bbf56fc5c640428c2ad1555b17529eb0e8a2bfb49ac4773284f9153828a3` |
| `asset-locks.jsonl.zst` | 730 | regtest run `feature_asset_locks`, height 977 | 2026-12-26 | `8a5474c22a5e0f746a43bcf4cf87446c05d56f2b70c53477cff0628a371cf250` |
| `testnet.jsonl.zst` | 254 | testnet, height 1,610,000 and the 60 blocks before it | 2026-12-23 | `450215254e06687ef75d74614a8cf1b11f28e5a6b41776b73551165464978086` |

The regtest files' dashd is the v24.1.0-rc.3 release, sha256
`2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`; testnet's is the v24.0.7 release from
`contrib/setup-dashd.py`, sha256 `bb066ae4a07eb3681f766bfe2f29443527b58ddb49b82cb3875f6c0db6776d5e`.

Against v24.0.7's replies, `getdeploymentinfo` has `v24` as a buried deployment, `getnetworkinfo` has
`agedcoinrelayfee`, a masternode's status has no `quorumParticipation`, and `sendrawtransaction` of a mined
coinbase fails for `maxburnamount` (-25). The asset lock of version 2 is accepted there, as the run's
`-acceptnonstdtxn=1` now lets it pass.

## Regtest

`cargo test -p rdashd --test platform_calls` replays both files against rdashd, and against dashd where
it is installed. The chains are the blocks of `test-vectors/statedigest/regtest-v24/<run>/node0`. The node
runs with dashmate's own `dash.conf` for a local masternode
(`dashd-node/tests/fixtures/dashmate/local.conf`), and the calls come from dashmate's RPC users: every
call as `dashmate`, then one of each command as each of the other users, for its HTTP status. What the
test changes in the file: the three markers are filled in, the ports and addresses are free loopback
ones, `debug.log` is on, and the two lines about the chain (`testactivationheight`,
`llmqtestinstantsenddip0024`) give way to the recorded run's own arguments.

## Testnet

Recorded on a synced node with `-deprecatedrpc=service` and without a masternode key or a wallet. Of the
replies about the node itself only key names and types are kept; those of `quorum listextended` at the tip
were merged by quorum type after the recording. To check a testnet node that is past the height and has the
transaction index:

```text
zstd -d testnet.jsonl.zst
contrib/node/platform-p1/record.py --rpc 127.0.0.1:19998 --cookie <datadir>/testnet3/.cookie --check testnet.jsonl
```

A difference in `getpeerinfo` or `masternode list` can come from the node's peers or from a masternode
registered since.

## Calls that need a live quorum

A recording can't hold `quorum dkgstatus` during a DKG or a `quorum platformsign` that signs, as the keys are
new in every run. `live-quorum.py` compares them instead, in a Platform quorum of two dashd evonodes and one
rdashd evonode:

```text
contrib/node/platform-p1/live-quorum.py --out <new dir> --rdashd target/debug/rdashd
```

Last passed on 2026-12-23 with rdashd of 4bcba4bad1, dashd v24.0.7, and the test framework of the Core branch
`node/o12b-mixed-b10-v2407` at 19e57c5353.
