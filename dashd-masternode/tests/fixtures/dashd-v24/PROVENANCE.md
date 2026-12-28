# Provenance of the dashd v24 spork transcript fixtures

Every spork `*.txt` here was written by `contrib/node/sp0-transcripts/capture.py` (P2a-core's
format, defined in `contrib/node/p2a-transcripts/capture.py`, plus its `sporkupdate` record).
`sporks-serve` and `sporks-receive` are recordings of the **release** dashd v24.1.0-rc.3 (dashd sha256
`2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`), made on 2026-12-26 by the kind
`sporks` of the pin's recordings:

```
contrib/node/pin-recordings/remake.py --release …/dashcore-24.1.0-rc.3 --tag v24.1.0-rc.3 \
  --core CORE_CHECKOUT --work DIR sporks
```

Two things that the releases changed show in them. dashd never signs a spork update that peers
would refuse as already seen (Core #8127, since v24.0.3), so the SPORK_2 update at the same mock
time is signed at `SIM_START+1`. Core #7847 signs and checks a spork over the hash of its fields on
every network; v24.0 did that on testnet only, and signed the text `ID‖value‖time` elsewhere, so a
regtest node of either version refuses the other's sporks. `sporks-sync-tick` and `verifymessage.txt`
stay v24.0.0-rc.3 captures (below).

Nothing in them was edited by hand. Each file's header records the dashd version and arguments;
every node starts from a fresh datadir with `-mocktime=1700000000` (`sim::SIM_START`). The spork
key is Core's functional-test key (`test_framework.py`), regtest's spork address's.

| Fixture | What happens |
|---|---|
| `sporks-serve` | a node with `-sporkkey`: an inbound peer's `getsporks` on an empty store, repeated; `sporkupdate` of the five v24 sporks; `getsporks` (Core's `unordered_map` order), repeated (v24 dedup); SPORK_2 replaced; `getsporks` twice; a second peer, announced the five active sporks at its `verack`: its `getsporks`, `getdata MSG_SPORK` for the replaced SPORK_2 (still served by hash) and for an all-zero hash (`notfound`) |
| `sporks-receive` | a node without a key: SPORK_19 sent twice (new, then seen) and with its header byte +8 (an alias, seen); SPORK_2 with s negated (high-S, accepted); `getdata` for both; SPORK_21 with a flipped bit in r (+100, closed); a spork signed at `SIM_START+7201` (too far in the future, closed); a 66-byte signature and a truncated payload (malformed, closed); SPORK_21 unaltered from a fifth peer, then `getsporks`; peers 2–5 are announced SPORK_19 and SPORK_2 at their `verack` |
| `sporks-sync-tick` | v24.0.0-rc.3 evidence for SP1, not replayed: an outbound peer while the mock time moves in 1 s steps; dashd's own `getsporks` goes out at `SIM_START+6` (`SyncManager::ProcessTick`'s 6 s gate) and only once |

The sporks in `sporks-receive` were signed by separate regtest dashd nodes of the same build run by the same
tool with `-sporkkey` (`signed`: `sporkupdate`, then the bytes of their `getsporks` reply), at
the mock times `SIM_START` and `SIM_START+7201`. The tool's alterations (`alias`, `high_s`,
`bad_sig`, the 66-byte signature, the cut last byte) are inputs; every `<` line is dashd's.

`tests/spork_transcripts.rs` replays `sporks-serve` and `sporks-receive` with
`dashd_p2p::sim::transcript` and SP0's handler registered, comparing dashd's spork `inv`s too:
`RelayInv`'s and the `verack` announcement's.

## `verifymessage.txt`

Written by `contrib/node/sp0-transcripts/verifymessage.py` against dashd v24.0.0-rc.3, on
2026-10-15.
For eight spork tuples (the five v24 IDs and three edge cases: negative and extreme IDs, values
and times), regtest dashd signs the spork message (`ID‖value‖time` in decimal) with
`signmessagewithprivkey` and Core's functional-test key (the `signed` lines), then judges 322
altered signatures each with `verifymessage` against regtest's spork address: all 256 header
bytes, s negated with and without the recovery ID's parity flipped, and 64 seeded random bit
flips. The tool chose the alterations; every verdict is dashd's. The text is the one dashd v24.0
signed for a spork outside testnet; v24.1 signs the hash of the fields instead, with the same
compact signatures. `tests/spork_signatures.rs` signs each text's hash (byte-equal to dashd's) and
checks every verdict on the key recovery both forms share.

## `../live/sporks.txt`

Written by `contrib/node/sp0-transcripts/live_sporks.py` on 2026-10-15 (the file's header has the
minute): `getsporks` to three public mainnet and three public testnet peers (DNS seeds and
`dash-network-seeds/seeds`), keeping each distinct spork once with the first peer that sent it.
They are what the networks' spork signers signed, relayed by the peers' dashd: 20 on mainnet
(message form) and 23 on testnet (hash form), all from uncompressed keys, unknown IDs included.
Mainnet's were signed in the form of v24.0; v24.1 has no sporks on mainnet and ignores them. The
unit test `live_testnet_sporks_verify_on_testnet_only` checks that testnet's verify there and
nowhere else, and that mainnet's verify nowhere.
