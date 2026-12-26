# GV1b release-node recordings

Release build, `Dash Core version v24.1.0-rc.3`. Binary SHA256:
`2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`.

The recorder imports P2A's node, transport and framing helpers. Its source
builder extends `dash-oracle-sys/scripts/gov_capture.py`, the builder behind
`gen-gov-regtest.py`: controller, four regular masternodes and two evonodes.
The functional framework is that version's `test`. The observer replays full blocks
from the frozen bootstrap into a fresh wallet-disabled release node.

## Reproduction

Run from this repository. These commands prepare the exact source tree and
Python package versions used. They require git, uv and a C compiler for the
small `dash-hash` extension; no Core build is involved.

```sh
install -d -m 700 /work/scratch/gv1b-captures/core
git clone --depth 1 --branch v24.1.0-rc.3 https://github.com/dashpay/dash.git /work/scratch/gv1b-captures/dash
git -C /work/scratch/gv1b-captures/dash archive v24.1.0-rc.3 test | tar -x -C /work/scratch/gv1b-captures/core
uv venv --python 3.12.15 /work/scratch/gv1b-captures/venv
uv pip install --python /work/scratch/gv1b-captures/venv/bin/python3 annotated-types==0.8.0 cytoolz==1.2.0 dash-hash==1.5.1 eth-hash==0.8.0 eth-typing==6.0.0 eth-utils==6.0.0 py-ecc==8.0.0 pydantic==2.14.3 pydantic-core==2.50.4 toolz==1.2.0 typing-extensions==4.16.0 typing-inspection==0.4.5
/work/scratch/gv1b-captures/venv/bin/python3 -I contrib/node/gv1b-transcripts/capture.py --dashd DASHD --build-source /work/scratch/gv1b-captures/core
/work/scratch/gv1b-captures/venv/bin/python3 -I contrib/node/gv1b-transcripts/capture.py --dashd DASHD --check
/work/scratch/gv1b-captures/venv/bin/python3 -I contrib/node/gv1b-transcripts/capture.py --selftest
```

Without `--build-source`, recordings reuse `bootstrap.json.gz`. A new source
build changes wallet keys, transactions and hashes and must regenerate every
row. `--check` uses the frozen bootstrap, never a randomized source rebuild.
All datadirs are mode 0700 below `/work/scratch/gv1b-captures/`. Listeners use
probed ports below 32768. Observers stop in `finally` and delete their own
datadirs; the framework stops its source nodes and cleans up after success.

## Record grammar

UTF-8, one record per line. Blank lines and lines starting with `#` are
comments. `N` is a positive logical peer ID; `S`, `T`, `COUNT` and `SERVICES`
are nonnegative decimal integers (COUNT is positive). `H` is a 32-byte hash
in displayed hexadecimal order. `HEX` is even-length lowercase hexadecimal;
an empty message payload omits HEX. Writers omit trailing whitespace.
JSON occupies the rest of its line and follows the schemas below.

```text
mocktime T
ibd 0|1
time T
mockscheduler S
timeoffset SIGNED_SECONDS
accept N
connect N outbound-full-relay|manual SERVICES
> N CMD [HEX]
> N pong echo
< N CMD [HEX]
< N closed
rand bloom HEX
mnsync reset|next
invalidateblock H
reconsiderblock H
generate COUNT raw(51)
submitblock HEX
restart
check gobject JSON
check score JSON
check rpc JSON
log JSON_STRING
```

`mocktime` describes process startup; `time` only sets the wall mock clock.
`mockscheduler` independently advances Core's steady scheduler in seconds.
`timeoffset` is the median time offset observed in `getnetworkinfo`;
the preceding version messages show how the release node obtained it.
`accept` and `connect` create logical peers; `restart` drops connections and
restarts the same datadir with the original arguments and startup mock time.
Peer IDs may be reused after restart. `mnsync`, invalidation, reconsideration,
generation and submission are inputs. Their results appear in `check rpc`.
`submitblock` carries the entire serialized block, including transactions.

P2A checks frame magic, length, command padding and checksums. Its internal
synchronization pings/pongs are omitted; ordinary node pings remain. A final
incomplete frame is an error. Per-peer outgoing message order is retained.
`rand bloom` is exactly four bytes, copied from the tweak field of the next
outgoing nonempty `govsync` bloom filter, in wire order. It is never generated
by the recorder. Empty-filter fetches consume no random input. The Python
parser verifies each random input against the actual outgoing payload.

`check gobject` is an object with exactly these keys:

- `label`: checkpoint name;
- `objects`: unmodified `gobject list all` result, keyed by object hash;
- `votes`: object hash to unmodified `gobject getcurrentvotes` result;
- `budget`: `height` (next superblock) and `amount` (`getsuperblockbudget`);
- `sync`: unmodified `mnsync status` result;
- `chain`: unmodified `getblockchaininfo` result.

Every object checkpoint first drains the validation notification queue and
has a matching `check score`. Its keys are `label` and `peers`. Each peer
entry has `core_id`, `score` and `connected`. Live scores come directly from
`getpeerinfo.banscore`, enabled with `-deprecatedrpc=banscore`. A disconnected
peer retains its last RPC score, updated by any later original `Misbehaving`
log transition. It is never assigned a guessed terminal score.

`check rpc` has `method`, `params`, and exactly one of `result` or `error`.
It is an observation, never an instruction to invoke the method. Its method
allowlist is in `parse_records`; the full result/error is kept. In particular,
mining records precede the result and subsequent submit/lookup observations
for the same block bytes. Resubmitting an already mined block normally
returns `duplicate`. `log` retains an original release log line as a JSON
string. Legacy `rpc` and `checkpoint` records are rejected.

`--selftest` parses every `R*.txt`, validates record arities, hex sizes, JSON
schemas, peer references, checkpoint score coverage and bloom input bindings,
and runs malformed-record controls. This slice changes Python only; the Rust
parser and replay hooks belong to S3b.

## Fixed retention and comparison rules

The bootstrap retains only fields selected in the recorder and uses gzip
mtime zero. Shared bootstrap blocks are not repeated in each transcript;
R6–R9 and their subcases retain submit/lookup answers in companion compressed
JSON files. ChainLock subcases use the separate chain in `chainlock.blocks`.
Later submitted blocks carry full hex and both RPC answers in the transcript.
R9's governance cache is copied unchanged after a clean stop, before restart.
Logs use only the fixed substring filter in `Transcript.logs`, never hand
selection. They are appended in original order at shutdown; R9 also flushes
them immediately before restart and after RPC readiness to expose load order.

Block probes replace the last coinbase payee or add one whole superblock
budget, then recompute merkle root and proof of work with Core's Python block
codec. Trigger probes use real source MN keys, accepted and serialized back
by a separate release node. Signed funding votes use BLS operator keys for
triggers. The competing payees have equal amounts and different scripts, so
their blocks distinguish the selected trigger. All verdicts and check values
come from observed release dashd; no expected verdict is written as a fixture.

The ChainLock observers both receive the unchanged signed enable spork from
the first matching outgoing `spork` in the committed SP0 recording
`dashd-masternode/tests/fixtures/dashd-v24/sporks-receive.txt`. That recording
obtained the packet from a release-node signer using Core's regtest test key.
The locked observer announces/requests the real `clsig` before delivery;
its verified lock is checked before the block body arrives.

R10 extracts each unchanged signed mutation transaction from its source block,
sends it as `tx`, checks mempool acceptance, then mines it on the observer.
This tests key changes at heights 187–189 without importing the unrelated DKG
chain and its later governance objects. It mines through the next superblock
at 200 and retains its full bytes, mining result, resubmission and lookup.

`--check` compares R1 exactly after the listed exclusions: runtime listener
ports, outgoing version nonce and MNAUTH challenge, ordinary ping nonce, log
wall timestamp and blockchain `verificationprogress` (a wall-clock estimate).
No governance hash, payload, score, count, height, mock time, log outcome or
scheduler delta is masked. Stored files are not rewritten by normalization.

R9's immediate startup checkpoint precedes
mock-time restoration, peer setup, forced sync advancement and a new block.

## Coverage

- R1: unsolicited drop, two announcers, global request forgetting observed by
  the second delivery being logged as unrequested, proposals/trigger, invalid
  collateral +20 and batched relay.
- R2: full sync/SSC10, fetch, bloom vote sync/SSC11, repeat penalties, repeated
  absent-parent empty-filter requests with unchanged score, oversized bloom,
  unsynced ignore and marked cross-peer announcements.
- R3: immediate/periodic orphan requests, arrival, expiry, malformed +100,
  bad signature +20 fully synced and zero in GOVERNANCE sync. `R3-offset` observes
  a median time offset of +600 from five distinct outbound loopback peers, an
  orphan vote, then its parent 300 s later, with no scheduler cleanup in
  between. The offset is only shown and warned about: the vote is applied and
  relayed on the node's own clock.
- R4: rejection at zero confirmations, postponed at 1–5, automatic acceptance
  at six without resending.
- R5: per-object vote requests, extracted bloom tweaks, SSC replies and natural
  FINISHED timing. Request order and blooms remain as sent by dashd.
- R6: correct/wrong-payee/over-budget verdicts; `R6-rank` and `R6-tie` use two
  triggers and different-paying blocks. The lower internal hash starts with
  weighted YES 4 and NO 3 (absolute 1); the higher hash has YES 2 (absolute 2).
  Adding one YES to the lower hash makes an absolute-2 tie. Internal order is
  Core's little-endian byte comparison, not displayed-hash order. Both wrong
  payees and excess value really return `bad-cb-amount`.
- R7: unsynced max bounds and independently judged sibling blocks. A real regtest quorum/ChainLock and control distinguish fully synced governance bypass.
- R8: execution, pure disconnect, alternate branch/reactivation, the shared
  regtest expiry boundary and far-future trigger after deep reorg. A 20-block
  cycle cannot distinguish mainnet's two lifetimes; that is S1b coverage.
- R9: clean-stop cache, startup load order and immediate trigger/template state,
  all current votes, and the same next block accepted.
- R10: voting-key update, operator-key update while registered, removal,
  invalidation snapshots and the next superblock's mining/submit/lookup verdicts.
  Resubmission of each mined block is `duplicate`.

No internal oracle stream was recorded. The existing optional build is
documented in `contrib/node/statedigest/build.sh` (`--out` directory), with
`record-ft.py` and `dashd-wrapper` documenting recording. No such binary was
built or located. Direct callback-idempotence inputs remain outside these
release-node transcripts.

## Artifacts

| File | Bytes | SHA256 |
|---|---:|---|
| `R1.txt` | 34305 | `55115529a1f886d7a4c1afdbf5d8ba7951847c8ec5771ba11c7073bb60c13405` |
| `R10.txt` | 208736 | `6c8b491f8edb31ebf55e6cfb96087f09242f7f18593838e6fb99b0a6ab01aefe` |
| `R2.txt` | 212483 | `c9e74d59bf5ebf72b3f307c5950ddb7c86c3f32b2207b9100fd6f96d9d4df23a` |
| `R3-offset.txt` | 20431 | `e748ce9b1c3a191ba86a27f38a3aa0eadd72ca5348aa1a19ffb0ff4a04c91c66` |
| `R3.txt` | 36607 | `ac3da7ae6a641c3c6eaa0c6c881bed4ab8c614ccf048bd4b1b7920e1fccffa01` |
| `R4.txt` | 174725 | `533e6d8a3ecf1444de6e3f4364046186a92eef3d1e407a43fb8b63e5469e4b05` |
| `R5.txt` | 111538 | `3324ba3b9f16221170c1d2e3bc7aa16bcb7eaa5d1393281a6577237972664673` |
| `R6-rank.bootstrap.json.gz` | 35033 | `f1d2d7afb29072bbefa973d13daf2b2955907f0c1233a7fb1f641afe0df208e4` |
| `R6-rank.txt` | 37522 | `73a4bd83e7f79a996ae19850cba8322b1d5df09742d32d8f8d0d1e00447dd6cb` |
| `R6-tie.bootstrap.json.gz` | 35032 | `8996c734795dd60a632422291225fc9f9387499802fba855cfad53e88a6537ab` |
| `R6-tie.txt` | 38387 | `dc7a041a7eb82b6e5756ba293211cf1b1f670c735bc44e46aa466762b8f1366a` |
| `R6.bootstrap.json.gz` | 35028 | `a24157931445a75a1b32b5c48aa0d6d7dbc57f2916e880a7ae6a1101aff265a1` |
| `R6.txt` | 98235 | `9668776c9a78e82a84f1f02cf16611578da8d56d4e3eaa940137844bf5f277fa` |
| `R7-chainlocked.bootstrap.json.gz` | 62339 | `50896bd911496fb51629e40b96bdf79da14f647d1e1c56b37da39fee71a22735` |
| `R7-chainlocked.txt` | 25366 | `ea2e8f309be39e9b1cf4d71ded5ff9cf42e617d85ecc5c2f173e68e7b0a889cb` |
| `R7-control.bootstrap.json.gz` | 62335 | `dcc20d9f2e592d1469a09877a2cd04fe56c6bc5ec06feca454dea49936bce1fb` |
| `R7-control.txt` | 20970 | `4354dfb121ce6103a4eec908bc8bd2e2b4a441e3ee48cb38a7bbbe6bb21f19fe` |
| `R7.bootstrap.json.gz` | 35028 | `997df6e37920d41b4c6a986cf34a949fe2a981deb20be5dde58c3a53400b062e` |
| `R7.txt` | 110159 | `49d7f02d5f96e826ea6952239bfe1b60e7f23b2fb871cc42dc0a1b73da3d23b9` |
| `R8-future.bootstrap.json.gz` | 35035 | `e876881b58cc6b43c1ac23df6c5fdc046c90cddc02206a155c4de0437aa7d6ec` |
| `R8-future.txt` | 90075 | `16e3c14abfa445b2e475f82b5e20b91416b9692f30e9d8f828a9df03d27568eb` |
| `R8.bootstrap.json.gz` | 35028 | `e8d8a7bb1f49ae125012b81b7f20a5abc675a52b10c3f417b8fbc1e57b9a03c9` |
| `R8.txt` | 252034 | `abb743ac7130e43bfaa8d98b20d5ecac1f889266acfe6d5efce47875559793c6` |
| `R9.bootstrap.json.gz` | 35028 | `da6470d89fa4824e261e8ff211fe5a23f490ec61eda90440c7e0e7eb78a1a054` |
| `R9.governance.dat` | 8403 | `8ba5bad79df7eed082486cd026e4cc5a2bdcf8601bc3de9a2f668aafe8430da6` |
| `R9.txt` | 102290 | `99519a31014cec8553ae47eb53bea81e165c3a400b703f931ea2b6ce24c0251e` |
| `bootstrap.json.gz` | 97345 | `8412fd0ffc08fcf289a9fa02edadcb86755e0a58b3476db38df0fe60814b2191` |
