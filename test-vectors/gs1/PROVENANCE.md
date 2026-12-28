# GS1 signer recordings (regtest)

- **Network:** regtest, under `-mocktime`; ports below 32768.
- **Recorder:** `contrib/node/gs1-transcripts/capture.py`, run with `python3 -I`
  from the venv the GV1b reproduction steps build.
- **Core version:** release build, `Dash Core version v24.1.0-rc.3`, binary SHA256
  `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`, for the setup and every case. Core line cites are read at the oracle pin (`dash-oracle-sys/pins.txt`)
  unless the text names a tag.
- **Bootstrap:** the frozen GV1b chain,
  `dashd-governance/tests/fixtures/dashd/bootstrap.json.gz` (179 blocks),
  then `G.setup.json.gz`, the blocks `--build-setup` added. Every case replays
  both into a fresh wallet-disabled release node before its transcript starts.
- **Record grammar:** GV1b's, as
  `dashd-governance/tests/fixtures/dashd/PROVENANCE.md` defines it, plus
  four records:
  - `operator LABEL PROTX TXID:N`: the recording masternode's label, its
    ProRegTx hash and its collateral outpoint;
  - `expect-govobj N HEX` and `expect-govobjvote N HEX`: the message on the line
    before it, sent to peer N, is the recording masternode's own object or vote.
    Replays must emit these bytes;
  - `restart T` replaces GV1b's bare `restart`: the node stops and starts again
    on the same datadir and arguments, except `-mocktime=T`. G7 restarts at the
    current mock time, so no clock jump crosses the restart; G6-ibd restarts
    three days ahead, into IBD. The `time T` record that follows repeats T.

## Keys

- **Label scheme (Q4).** Each key is derived from a fixed label: the scalar is
  `sha256(label)` as a big-endian integer, reduced modulo the curve order (the
  BLS12-381 group order for operator keys, secp256k1's for the others).
  - `gs1-operator-0`: the recording masternode's operator key (ProTx service
    `127.0.0.1:29440`). Its node runs with this key.
  - `gs1-operator-1`: the second masternode (service `127.0.0.1:29442`,
    no node). It signs every trigger the recording masternode did not build:
    - G2: the trigger identical to M's plan, delivered first;
    - G3: the identical trigger for the second cycle (Core does not check that
      its signer is the projected payee, and operator-1 is not shown to be);
    - G4: the competing, the not-yet-mature (next cycle) and the outdated trigger;
    - G6: the live competing trigger for the next cycle, delivered while M is
      not READY;
    - G8: the identical trigger M votes NO on before the proposal is approved;
    - G10: the competing trigger;
    - G11: the competing trigger after the first reorg and the late one after
      the second;
    - G12: the trigger delivered between tips h-1 and h.
  - `gs1-operator-2`: the operator key G6 and G10 move the recording
    masternode to (ProUpRegTx).
  - `gs1-owner-N`, `gs1-voting-N`, `gs1-payout-N`, `gs1-collateral-N`,
    `gs1-change-N`: owner, voting, payout, collateral and change keys of
    masternode N; `gs1-change-proposals` and `gs1-payee-*` for the proposals.
- **Funding.** The two 1,000 DASH collaterals, the proposal collaterals and their
  fees spend the bootstrap's coinbase outputs (blocks 1-179) to
  `yYdShjQSptFKitYLksFEUSwHe4hnbar5rf`. Its key is Core's public test-framework value
  `PRIV_KEYS[0]`, `test/functional/test_framework/test_node.py:185` at Core v24.0.0. The recorder
  reads it from that file at run time (`--core`, a Dash Core git checkout with
  the `v24.0.0` tag), checks that it derives the address above and holds it in
  memory only. These fixtures carry its public key and signatures (in the
  setup blocks) and nothing else derived from it. Every block the setup and the
  cases mine pays its coinbase to `OP_TRUE`. The G6/G10 ProUpRegTx fee spends
  the recording masternode's registration change output (`gs1-change-0`).

## Replay contract

- **Relay batching.** dashd announces governance objects and votes from a
  relay task that runs every 1 s of wall time on regtest
  (`governance/net_governance.cpp:69-77`). The recorder waits 1.5 s of
  quiet after each tip, but under load an item can still move into another
  `inv` or past the next record. A replay compares the announced inventory,
  the fetched `getdata` items and the signer's `govobj`/`govobjvote` messages as
  a multiset per checkpoint segment (the records between two `check gobject`
  lines), not `inv` message boundaries or positions inside a segment. `--check`
  compares the same way. Inside a segment that spans several tips, the multiset
  does not pin the tip a signer message came at; the decision lines, assigned
  by the log-alignment rule below, pin it.
- **Log alignment.** `log` records are collected when a checkpoint runs and at
  shutdown or restart, not interleaved with messages. Within them the signer
  for tip h (`ActiveContext`, registered first, `init.cpp:2196,2223`) logs
  before `CGovernanceManager::UpdatedBlockTip -- nCachedBlockHeight: h`. Assign
  decision lines by position, not by height value: the lines after one
  `nCachedBlockHeight:` line, up to and including the next, belong to the tip
  that next line reports. Startup after a restart can log the same height twice
  (G7, 211), the heights go backwards at reorgs (G11), and G6-ibd logs no such
  line (no decision line is expected there).
- **Decision lines.** The signer lines a replay compares, per tip:
  `CreateSuperblockCandidate`, `CreateGovernanceTrigger --`,
  `VoteGovernanceTriggers --` and `VoteFundingTrigger --`.

## What each case pins

Every claim not listed below shows in the signer's own messages (`expect-*`)
or in the checkpoint JSON. These claims show only in the decision lines,
because a signer missing the named check would send the same bytes:

| Case | Claim | Decision lines the replay must match |
|---|---|---|
| G1, G3, G6, G8 | the NO deadline: no NO vote while the tip is more than three blocks before the planned superblock and M has no trigger to vote YES for | `VoteGovernanceTriggers -- Not voting NO-FUNDING at height:H, waiting for a trigger for superblock:S` at tips 230-233 (G1, G8), 230 (G3) and 211-216 (G6) (`signing.cpp:232-237` returns before the NO loop); a signer without the deadline logs `Not voting NO-FUNDING for outdated trigger:<h>` at G1's and G8's tips and nothing at G3's and G6's |
| G6 | outside the window (tips 220-225, M not the payee) | `CreateGovernanceTrigger --`: none from 220 to 229 (`signing.cpp:43-45` returns first); a signer without the gate logs `we are not the payee, skipping` at 221-225. Tip 226, M's payee tip outside the window, shows in messages: no `expect-govobj` |
| G6 | not READY (227-231, with operator-1's live trigger for 240) | `VoteGovernanceTriggers --` / `VoteFundingTrigger --`: none (`signing.cpp:186` returns silently); a signer without the gate casts no NO vote here either, but logs `VoteGovernanceTriggers --` lines: the skip of `<live>`, whose maturity window has not started, at 228 and 229, and the NO deadline's `waiting for a trigger for superblock:240` at 230 and 231 (`signing.cpp:232-237`). `CreateGovernanceTrigger -- we are not the payee, skipping` at 230 and 231 is Core's: the plan and payee check do not test READY |
| G7 | the restart restores voted-yes | `VoteGovernanceTriggers -- Not voting YES-FUNDING for trigger:<M's>, we voted yes for it already` at the first tip after the restart (212). From 212 through M's payee tip 218, each tip logs `VoteGovernanceTriggers -- Not voting NO-FUNDING for trigger:<M's>, we voted yes for it already` (`signing.cpp:263-268`) and no `CreateSuperblockCandidate`, `CreateGovernanceTrigger --` or YES-FUNDING line (`signing.cpp:46` returns first). A signer without the record check re-sends the stored YES, which dashd drops (same vote; `object.cpp:444-457`) |
| G8 | no YES after M's NO (the decision; the missing vote also shows in messages after the clock step) | `VoteGovernanceTriggers -- Not voting YES-FUNDING for trigger:<h>, we voted no for it already` at each window tip |
| G10 | no votes at the key-change tip | no `VoteGovernanceTriggers --` / `VoteFundingTrigger --` line at h; a signer without the gate reaches the NO deadline at h and logs `Not voting NO-FUNDING at height:h, waiting for a trigger for superblock:220` (`signing.cpp:232-237`); it casts no NO vote. `CreateGovernanceTrigger -- we are not the payee, skipping` at h is Core's (null proTxHash) |
| G11 | no re-creation after the reorg to 211 (voted-yes kept) | no `CreateGovernanceTrigger --` or `Not voting YES-FUNDING` line at the reconnected tips 212-219 (`signing.cpp:46` returns first); a signer that lost voted-yes logs `Not voting YES-FUNDING for trigger:<M's>, we voted yes for it already`. After the second reorg, below the superblock (voted-yes was reset at 220), that line at 219 is Core's restore path |

- **G6 unsynced** (tip 210) shows in the checkpoint: relay is silent while
  unsynced (`governance.cpp:149-177`), but a trigger built anyway would be in
  `unsynced-window-tip`'s object list.
- **G9** has five outbound peers whose clocks are 600 s ahead (`timeoffset` is
  the median `getnetworkinfo` shows). The trigger and the vote carry the node's
  own time.
- **G6-ibd** isolates IBD. In IBD dashd requests no governance inventory
  (`net_processing.cpp:4613-4616`), so the proposal and M's vote arrive out of
  IBD; a `restart` three days ahead puts the node in IBD, its startup Init
  sets READY (`init.cpp:2584`, `active/masternode.cpp:112-173`), and `mnsync
  next` reaches FINISHED, which a tip in IBD keeps (`masternode/sync.cpp:126-127`
  return before the IBD reset at 134-141). At the window tip, where M is the
  first payee, only `active/context.cpp:95-96` stops the signer: a signer
  without it would add a trigger, which the `ibd-window-tip` checkpoint would
  list.
- **G5** pins both orderings. The equal-yes E pair (`--build-setup` suffixes
  the names until this holds) sorts `5ea855d8a9f6228981a98eb80bbb0d77b7c7f22c752061fe3430ee6a9627622a` first by `UintToArith256`
  (Core's order, `governance.cpp:1365-1369`; it fills the budget and the other
  does not fit) and `4b9dc17b2e7b0f3c404c89b2cb9799ac199c1604e0c1697af852a63357c64fc3` first by memcmp, so a memcmp sort pays the
  other one. C `22845b49e71027208ff9afdfaaab8defa811fa50d7caf9f1212c7eaa80f0be86` has two yes votes and is filled first, but its hash is
  below the arith winner's, so the final sort (`signing.cpp:114-116`) puts the
  winner before C in the trigger.

## Reproduction

```sh
# venv: as in dashd-governance/tests/fixtures/dashd/PROVENANCE.md
VENV/bin/python3 -I contrib/node/gs1-transcripts/capture.py --dashd DASHD --build-setup --core ~/workspace/dash
VENV/bin/python3 -I contrib/node/gs1-transcripts/capture.py --dashd DASHD
VENV/bin/python3 -I contrib/node/gs1-transcripts/capture.py --dashd DASHD --check
VENV/bin/python3 -I contrib/node/gs1-transcripts/capture.py --selftest
```

`--build-setup` is the only step that reads the funding key. A rebuilt setup
changes every hash and must be followed by every case, and so must a new GV1b
bootstrap. `--check` re-records
G1 from the frozen setup and compares it with the stored file, excluding
runtime ports, the version nonce and MNAUTH challenge, ping nonces, log wall
timestamps and `verificationprogress`, and comparing relayed items per
checkpoint segment (see Replay contract).

## Files

| File | Bytes | SHA256 |
|---|---|---|
| `G.setup.json.gz` | 10836 | `e6e73d37ad45892667ee9c80c8e68df10f6f5f311237b3431b0552352f50e7c3` |
| `G1.txt` | 272913 | `49380b795aa9094848b7523ed06898abd1e2b44c747e49881dd452944539aed4` |
| `G10.txt` | 43064 | `f963987b4dd946576c03cdb528041b8b81798f3ac52307a2960ad6c5930f1578` |
| `G11.txt` | 189816 | `fc69e3a891396c5f27c12ecb82081b1993fecbd940f5458f5f4b8f9ba87e0fed` |
| `G12.txt` | 114134 | `1ea0a59d95559101927dbd0b42469a98a9cde565f90bb3a78bca89a18a314b73` |
| `G2.txt` | 43289 | `3ff66fc10b96af5ca5e6398533b51f86b7865934d2cace4bcde0bc74006f814a` |
| `G3.txt` | 177582 | `1547de2b638f2b928216ab6808346bc3af1864a0d2cc1b7c915538d6f8d7d703` |
| `G4.txt` | 148891 | `dfc48c10c723db0c7944e82f556ac85c833ed2f92ebff0e71108aa9c8ebebf94` |
| `G5.txt` | 50527 | `c737b3f8ef175e8bb2db5daa6972967813f551416a904110e6ede150ace4d7e8` |
| `G6-ibd.txt` | 32218 | `9e274b05eaa1149327a6e9c217242d2d12555cbe3f30bb1b3e83d2b129a3b76a` |
| `G6.txt` | 176819 | `4caacb5c8bd6ac94472357685e7ef8ce6167731d3972274ed0764f2277a7bef4` |
| `G7.txt` | 110172 | `6644af640079dbd79fee8f52137050256c2affd42a1cb94a02ddc8deb854fa33` |
| `G8.txt` | 233808 | `34bfca7fa3205ffbb29f68dc9e86e7ebac08f7f357af972128b8d3d46983cd5f` |
| `G9.txt` | 53198 | `3da563bfa5ce3aa8782a79e2e55fd47722d424a38af70f05c74fecffb483cf6b` |
