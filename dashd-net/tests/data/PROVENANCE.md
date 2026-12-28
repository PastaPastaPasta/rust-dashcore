# Provenance of the `dashd-net` test data

## `chainparamsseeds.h`

Dash Core's fixed-seed tables, copied byte for byte. This repository computes nothing in the file.

| | |
|---|---|
| Source | `src/chainparamsseeds.h` of dashpay/dash#8608, which prepares v24.1.0-rc.4 (commit `87054ed8440d670e6908c00b3473b3344456dfce`) |
| Producer | Core's `contrib/seeds/generate-seeds.py`, as the file's header says |
| Command | `git -C <dash checkout> show 87054ed8440d:src/chainparamsseeds.h > dashd-net/tests/data/chainparamsseeds.h` |
| File sha256 | `417682cc493ac0dae92ec08acdd3414f394fce9f59fc2e3f2c19fe61c75da017` |
| Licence | MIT (Dash Core) |

`tests/fixed_seeds.rs` reads `chainparams_seed_main` and `chainparams_seed_test`. It checks that
`dash-params` carries the same bytes, and that SB6's `convert_seeds` gives the addresses a
separate BIP155 decoder finds, in table order.
