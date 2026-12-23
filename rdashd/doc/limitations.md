# Limitations

This page is for operators coming from Dash Core v24. rdashd follows its rules, P2P protocol, RPC
replies and options except as below.

## Not there yet

| What | What happens |
|---|---|
| Wallet | Not finished, so off except on regtest: its RPCs answer `Method not found`. `disablewallet=0` turns it on. [migrate.md](migrate.md#wallets) says how wallets move |
| CoinJoin | No mixing. Use Dash Core for it |
| Wallet steps of masternodes and governance | `protx register*`, `update_*` and `revoke`, `masternode outputs` and `gobject prepare` and the like need a wallet: send them from Dash Core |
| Masternodes on mainnet | `masternodeblsprivkey` is refused there. See [masternode.md](masternode.md) |
| StatsD | The `stats*` options stop the start |
| `forcecompactdb`, `forceevodbrepair`, `socketevents`, `maxtimeadjustment`, `txreconciliation`, `pushversion`, `blockreconstructionextratxn`, `maxtxfee`, `printcrashinfo` | Stop the start |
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
