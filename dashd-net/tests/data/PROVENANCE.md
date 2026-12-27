# Provenance of the `dashd-net` test data

## `chainparamsseeds.h`

Dash Core's fixed-seed tables, copied byte for byte. This repository computes nothing in the file.

| | |
|---|---|
| Source | `src/chainparamsseeds.h` of Dash Core at tag `v24.1.0-rc.3` (commit `ff7d37b6ed0c3b739df3e9e74ba013a13410bca8`) |
| Producer | Core's `contrib/seeds/generate-seeds.py`, as the file's header says |
| Command | `git -C <dash checkout> show v24.1.0-rc.3:src/chainparamsseeds.h > dashd-net/tests/data/chainparamsseeds.h` |
| File sha256 | `c3bfe2e54897202f182772cf648d580b32645c90b19e5708f86c29de498e9376` |
| Licence | MIT (Dash Core) |

`tests/fixed_seeds.rs` reads `chainparams_seed_main` and `chainparams_seed_test`. It checks that
`dash-params` carries the same bytes, and that SB6's `convert_seeds` gives the addresses a
separate BIP155 decoder finds, in table order.
