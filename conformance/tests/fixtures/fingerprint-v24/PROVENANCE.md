# Provenance of the fingerprint lab's dashd transcripts

Every `fp-*.txt` here is a transcript of a real **release** dashd v24.1.0-rc.3
(`dashcore-24.1.0-rc.3-x86_64-linux-gnu.tar.gz`, dashd sha256
`2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`), recorded on 2026-12-25 by

```sh
FP_CORE_TEST_FRAMEWORK=CORE/test/functional P2A_PORT_BASE=28600 \
P2A_DASHD=dashcore-24.1.0-rc.3/bin/dashd \
  python3 contrib/node/fingerprint/capture.py fixtures OUT_DIR
```

and copied here unedited. The script is P2a's and P2b's capture harness
(`contrib/node/p2a-transcripts/capture.py`, `contrib/node/p2b-transcripts/capture.py`) with
BIP324 peers: their encryption is Core's own functional-test implementation
(`test/functional/test_framework/v2_p2p.py` of the v24.1.0-rc.3 tag, found through
`FP_CORE_TEST_FRAMEWORK`). Each dashd runs on loopback only, from a fresh datadir with
`-mocktime=1700000000`, `-dnsseed=0 -fixedseeds=0 -listen=1 -bind=127.0.0.1` and ports below
32768 (P2a's base arguments); each file's `# args:` line is its exact command line.

| Fixture | Profile (extra arguments) | Chain | Scenario |
|---|---|---|---|
| `fp-default-{out,in}-{v1,v2}` | none | regtest | handshake |
| `fp-default-framing` | none | regtest | behaviour 10: bad checksum, invalid command, oversized header, wrong magic |
| `fp-default-rekey` | none | regtest | BIP324 rekey: 230 pings over outbound V2 |
| `fp-blocksonly-{out,in}-v1` | `-blocksonly` | regtest | handshake |
| `fp-listen0-{out,in}-v1` | `-listen=0` (no `-listen=1`, no `-bind`) | regtest | handshake; inbound refused |
| `fp-v2off-{out-v1,in-v1,in-v2}` | `-v2transport=0` | regtest | handshake; a V2 peer is closed |
| `fp-whitelist-in-{v1,v2}` | `-whitelist=127.0.0.1` | regtest | handshake |
| `fp-testnet-{out,in}-{v1,v2}` | `-testnet -connect=0` | testnet | handshake |
| `fp-mainnet-{out,in}-{v1,v2}` | `-connect=0` | mainnet | handshake |

Outbound connections are `addconnection` on regtest and `addnode … onetry` (`manual`) on
testnet and mainnet, where `addconnection` is unavailable. `KNOWN-DIFFS.json` lists rdashd's
remaining differences from these transcripts, each with its BACKLOG row.
The recordings of v24.0.0-rc.3 that these replace (2026-10-22) differ from them only in
`version` (protocol version, user agent and random fields) and in the ping nonces.
