# Limitations

This page is for operators coming from Dash Core v24. rdashd follows its rules, P2P protocol, RPC
replies and options except as below.

## Not there yet

| What | What happens |
|---|---|
| Wallets | Off by default except on regtest, and new: [configure.md](configure.md#wallets) says how to turn them on and what they can't do yet |
| CoinJoin | No mixing: the CoinJoin RPCs answer `Method not found` |
| Masternodes on mainnet | `masternodeblsprivkey` is refused there. See [masternode.md](masternode.md) |
| `forcecompactdb`, `socketevents`, `txreconciliation`, `blockreconstructionextratxn`, `maxwalletbackups`, `assumeutxodata` on regtest | Stop the start |
| `blockcompression` | Takes 0 only, as a dashd built without zstd |
| `createwalletbackups` | Keeps at most 10 backups, and no older ones at spaced intervals |
| Windows, macOS | No release archives |

The error is `-<option> is not supported by rdashd yet`, and the start ends before it opens the chain.

## Different on purpose

- The data directory is rdashd's own (`~/.rdashcore`). Neither program can run on the other's: [migrate.md](migrate.md) says how to move.
- The databases have a format version. A release refuses one it doesn't know:
  [upgrade.md](upgrade.md).
- After a failed write to the disk, rdashd stops and doesn't try the same data again. Dash Core
  sometimes continues.
- Where Dash Core would crash on an internal check, rdashd logs it and shuts down.
- A few error messages and log lines differ. Scripts should use the RPC error code, not the text.
