# Provenance of dash-rpc-spec's table

`src/generated.rs` (with `CORE_VERSION`, taken from the dashd's `-version`) is generated from Dash Core **v24.1.0-rc.3**
(commit `ff7d37b6ed0c3b739df3e9e74ba013a13410bca8`) and never edited by hand. rc.3 has no release
archive, so the help comes from the dashd built with the dump. It is generated again from the
release at the pin move, with the archive's hash and signature checked and recorded here. Its
header records the inputs' hashes and the commit the dump was built from.

Since rc.3 three help texts have changed: `masternode status`, `quorum info` and `quorum memberof`
(Core PR 8207). The table has them already, from a build of the pull request for the next release
(commit `87054ed8440d`, PR 8608), started under rc.3's version. The rest is the same as rc.3's.

| Data | Source |
|---|---|
| `help` text of every command, verbatim | `help <cmd>` of a running regtest dashd v24.1.0-rc.3 (sha256 `56757bd4…170f73c2`, our own CMake build of the tag), with a wallet loaded; sub-commands requested as two parameters (`help protx register`) |
| names, categories, arguments (aliases, types, fallbacks, `skip_type_check`, hidden), wallet gating | `generator/rpcspec_dump.cpp`, linked against the same build. It replays `init.cpp`'s registration with the wallet disabled and enabled and reads each command's `RPCHelpMan` through `CRPCCommand::unique_id` |
| `CONVERT_PARAMS` | `vRPCConvertParams` of the tag's `src/rpc/client.cpp` (git blob `29dddb6d`), in file order, `#ifdef ENABLE_MINER` entries marked; a verbatim copy is `tests/data/client.cpp` |
| `class` | PRD §5.4 (`docs/node-program/PRD.md`), and `PRD_GAPS` in `generator/generate.py` for the eight commands that are new in v24.1 |
| `whitelist_name` | the name without its space, as `-rpcwhitelist` matches it (A1 §2.17) |

## Cross-checks

`generate.py emit` writes nothing unless all of these hold:

- the dump's `RPCHelpMan::ToString()` equals the live help of every command (297 of 297);
- the help of every command registered both with and without the wallet is the same in both
  modes (186 commands);
- `help dump_all_command_conversions`, recomputed from the dumped arguments, equals the live
  one with the wallet and under `-disablewallet`;
- `client.cpp`'s table equals the server's non-string arguments, with `rpc_help.py`'s filters
  (no `echojson`, no sub-commands);
- the `help` overview recomputed from the dump equals the live one in both modes (so the release
  registers no command the dump's build lacks), and `help foo` answers "unknown command";
- every command has a PRD class, and every PRD row names a command;
- no handler is registered under two names (the table's `help()` relies on it).

`tests/dashd_help.rs` repeats the comparison against a live dashd on every test run: `help`, `help foo`
and `help <cmd>` for all 297 commands with the wallet (299 outputs) and again under
`-disablewallet` (299, wallet-only commands answering "unknown command"), both argument maps, and the
client/server conversion check. `tests/table.rs` compares `CONVERT_PARAMS` with
`tests/data/client.cpp` entry by entry.

## Regenerating

See `generator/README.md`. In short:

```bash
# 1. Build the tag (writes <out>/core; ~30 min)
bash dash-rpc-spec/generator/build-core.sh ~/workspace/dash <tag> <out>
# 2. The release dashd, checked against its sha256 in SHA256SUMS.asc
DASHVERSION=<version> python3 contrib/setup-dashd.py
# 3. Dump, capture (regtest dashd on a free RPC port, or --rpcport N), emit, rustfmt
TMPDIR=/dev/shm/<slug> python3 -I dash-rpc-spec/generator/generate.py regenerate \
    <out>/core <dashd>
```

Regeneration from the same inputs is byte-identical.
