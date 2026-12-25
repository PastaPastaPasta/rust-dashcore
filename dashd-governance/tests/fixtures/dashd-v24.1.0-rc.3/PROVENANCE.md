# GV1b R3-offset recording from dashd v24.1.0-rc.3

`Dash Core version v24.1.0-rc.3`, binary SHA256 `56757bd430e7a289627ac335a33f88fbefe1bf8187e37e2f42e07e8f170f73c2`, built from the
tag. Recorded with
`python3 -I contrib/node/gv1b-transcripts/capture.py --dashd <dashd> --out
dashd-governance/tests/fixtures/dashd-v24.1.0-rc.3 R3-offset`, replaying
`../dashd-v24.0.0/bootstrap.json.gz` (see that directory's `PROVENANCE.md`).

`R3-offset` observes a median time offset of +600 from five distinct outbound
loopback peers, an orphan vote, then its parent 300 s later, with no scheduler
cleanup in between. v24.1.0-rc.3 has no network-adjusted time: the offset is
only shown and warned about, and the vote is applied and relayed on the
node's own clock.

## Artifacts

| File | Bytes | SHA256 |
|---|---:|---|
| `R3-offset.txt` | 20422 | `ba43ae4ca93675dcf9d737bc0c208cc4bc4a8eb241ea170085c9a2c26f036e96` |
