# G3 transaction intake captures

Recorded on regtest. The capture tool refuses a binary whose sha256 isn't `P2A_DASHD_SHA256`
(v24.0.0's by default). Each fixture records that SHA and
its exact node arguments. Blocks are mined into a private datadir and recorded
as `submitblock` inputs; fixture UTXOs identify the spendable outputs.

```sh
python3 contrib/node/g3-transcripts/capture.py dashd-p2p/tests/fixtures/dashd-v24
```

`P2A_DASHD`, `P2A_CAPTURE_DIR`, and `P2A_PORT_BASE` select the binary, private
data directory, and port range. By default they are v24.0.0 as cached by `contrib/setup-dashd.py`
and a new directory. `contrib/node/pin-recordings/remake.py` makes the fixtures again as part of the
kind `p2p`.

`tx-accept-relay` requires a valid transaction to enter the mempool and reach
two other peers, then sends the duplicate. `tx-orphans` sets the byte limit to
zero: a child requests its parent as MSG_DSTX but is evicted and needs a resend.
`tx-orphans-retry` retains the child, observes its admission after its parent,
then disconnects the sender of another orphan. `tx-reject` covers a script
failure (+100 and local disconnect), a nonstandard short transaction (zero),
a fee-policy rejection (zero), a repeated inv, and a forcerelay sender.
`tx-blocksonly-relay-perm` compares ordinary and relay-permission senders.

The Rust replays use the existing SimTxPool with Core-recorded admission
outcomes. Their hooks seed SimTxPool with the fixture UTXOs, enabling missing-input
checks on unscripted retries against those UTXOs and accepted parents. They compare parent getdata messages and disconnects exactly.
Transaction inv emission belongs to G4 and is excluded via Hooks::later;
separate G3 simulations assert the queued relay txids. Thus these captures prove
Core's relay output, while G3's replay proves its intake and queueing boundary.

Signed DSTX captures are deferred under Q7: this checkout has no production
CoinJoin intake adapter or masternode setup for it. The consumer seam is tested
with scripted accept/reject/stop outcomes, including default unread behavior,
priority application, validation before AlreadyHave, and storage after admission.
G5 wires the real adapter over CJ1; dashd-p2p does not depend on dash-coinjoin.
