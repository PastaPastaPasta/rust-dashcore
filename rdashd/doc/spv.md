# SPV mode

`rdashd -spv` runs an SPV client instead of a full node. It keeps block headers, masternode lists and
compact block filters, plus the newest verified ChainLock and peer/ban records (not with `-connect`), and
downloads only blocks that concern a watched wallet. It takes no inbound connections and caps outbound
connections at 8 (`-maxconnections` lowers it; `-connect=0` or `-maxconnections=0` takes none).

```bash
rdashd -spv
rdashd -testnet -spv
rdashd -regtest -spv -connect=127.0.0.1:19899
```

A node named with `-connect` must serve filters: start it with `-blockfilterindex=1 -peerblockfilters=1`,
and leave `-peerbloomfilters` on. Masternodes serve filters by default.

`spv=1` works in `dash.conf` too. SPV data lives in `spv/` inside the network data directory
(`~/.rdashcore/spv` on mainnet, `testnet3/spv`, `regtest/spv`), with `spv.lock` beside it while running.
One data directory can hold both modes; neither opens the other's store. Starting without `-spv` logs
`Found an SPV store at <dir>; full mode does not use it. Delete it to reclaim space.` Starting with
`-spv` when `chainstate/` exists logs `Found a full node's chainstate at <dir>; -spv does not use it.`
Setting `spvwallet=` in `dash.conf` stops a start without `-spv` (`-spvwallet requires -spv.`).

## Options

`-spv` sets `-listen=0`, `-txindex=0` and `-disablegovernance=1`. Network options that work with it are
`-connect`, `-maxconnections`, `-v2transport` and `-blocksonly` (turns off unconfirmed transactions). It
ignores options that only tune parts it doesn't run (such as `-dbcache`, `-maxmempool`, `-port` or
`-wallet`). A `dash.conf` shared with a full node works only without the refused options below:

- **Blocks, chainstate and indexes:** e.g. `-txindex=1`, `-prune`, `-reindex`, `-blocksdir`
- **Masternodes and governance:** e.g. `-masternodeblsprivkey`, `-disablegovernance=0`, `-sporkkey`
- **Inbound connections and serving:** e.g. `-listen=1`, `-bind`, `-externalip`, `-peerblockfilters`
- **Network and notifications:** e.g. `-proxy`, `-onlynet`, `-addnode`, `-zmqpub*`, `-statshost`,
  `-checkpoints=0`, and `-logips=0` (SPV network log lines name peer addresses)
- **Seeds, DNS and deprecated RPCs:** `-dnsseed=0` or `-fixedseeds=0` without `-connect` or
  `-maxconnections=0` on mainnet/testnet; `-dns=0` with a `-connect` name; `-deprecatedrpc=softforks`

## RPCs

`-spv` answers the control, utility and raw-transaction decode and create commands (such as `help`,
`validateaddress`, `decoderawtransaction`), the chain and network commands (`getblockcount`,
`getbestblockhash`, `getblockhash`, `getblockheader`, `getblockchaininfo`, `getblock`,
`getbestchainlock`, `getconnectioncount`, `getnetworkinfo`, `getpeerinfo`, `sendrawtransaction`,
`mnsync`), and unless `-disablewallet` is set, the wallet commands (`getwalletinfo`, `getbalance`,
`getbalances`, `listunspent`, `listtransactions`, `gettransaction`, returning `-18` without
`-spvwallet`). `rdash-cli getspvinfo` (hidden from `help`) shows sync progress (`"synced": true` when
caught up), `masternodes` and `mempool` state names, `peers`, and `receive_addresses`, the wallet's
unused ones. Every other RPC answers `Method not found` (`-32601`).

| Command | Difference from Dash Core |
|---|---|
| `getblockchaininfo` | `blocks` (and `getblockcount`/`getbestblockhash`/`getblockhash`) is the processed height, filters and wallet included; `size_on_disk` is `spv/`; `verificationprogress` is from tip time |
| `getblockheader` | `nTx` is `0` for headers whose block was not fetched (as in Dash Core), and the transaction count for fetched blocks |
| `getblock` | Finds only blocks matched by the wallet (none without `-spvwallet`); other known headers give `-1` (`Block not found on disk`). Verbosity 2/3 omits `instantlock` and `instantlock_internal` |
| `sendrawtransaction` | Checks the wallet's own inputs (an invalid signature, already spent, InstantSend conflict, or outputs above inputs give `-25`/`-26`/`-27`; `maxfeerate` is checked only when every input is an unspent coin of the wallet); foreign inputs are unchecked. Reply means handed over for sending, not accepted; `-25` without peers |
| `getpeerinfo` | Returns only `id`, `addr`, `inbound` (`false`) and `conntime` |
| `getnetworkinfo` | Omits `timeoffset`, `relayfee` and `incrementalfee` |
| `mnsync` | Supports `status` only (other subcommands give `-8`) |
| `-connect` | Names are looked up once, at start; `.onion` and `.i2p` are refused |
| `/wallet/<name>` | Ignored; the one `-spvwallet` answers |
| `getwalletinfo` | `walletname` is `""`; omits `coinjoin_balance`, `scanning`, `walletversion`, `keypoololdest` and HD chain fields |
| `getbalance`, `getbalances` | `getbalance` refuses `minconf` outside 0..1, `addlocked=true`, `avoid_reuse=true` (`-8`); `getbalances.mine` omits `coinjoin` and `used` |
| `listunspent` | Refuses `coinType`, `include_immature_coinbase` (`-8`); omits `coinjoin_rounds`, `label`, `redeemScript`, `reused` and mempool fields |
| `listtransactions`, `gettransaction` | Omits `walletconflicts`, `timereceived`, unconfirmed `time`, and unknown `fee`. `listtransactions` gives `[]` for labels other than `*` (`""` is `-8`). Reorg-removed transactions are forgotten (`-5`). A transaction counts as unconfirmed (`confirmations` is `0`) until `getblockcount` reaches its block, which can be later than in Dash Core |

## Watching a wallet (`-spvwallet`)

`-spvwallet=<file>` (in `-help-debug`) loads one read-only wallet from a path relative to the network
data directory (or an absolute path), outside `spv/`, `wallets/` and `backups/`. Blank lines and `#`
comments are ignored; the first line is a BIP44 account-0 extended public key (`m/44'/5'/0'` `xpub` on
mainnet, `m/44'/1'/0'` `tpub` on test chains), optionally followed by `birth=<height>`:

```text
# watch-only account xpub
tpub...
birth=1000
```

World-writable files are refused. A file with keys (a BIP39 mnemonic or a `key-wallet` file) is
accepted on regtest only, and must not be readable or writable by group or other (`chmod 0600`). The
first start fixes where the store begins: at the last built-in checkpoint (every 50,000 blocks on
mainnet and testnet) at or below the wallet's birth height, or at genesis on regtest and devnets.
Without `birth=`, mainnet counts from block 227121, the first with HD wallets, so a new store begins at
200000. Testnet begins at a recent checkpoint and warns that older payments are not found. A wallet older
than the store is refused: delete `spv/` to sync again from its birth height. Nothing is saved: every
start scans the store again from the birth height.

## Stopping and restarting

`rdashd -spv` stops with exit status 1 if it can't read or write its store, if the client ends or hangs
for 60 seconds, or if any thread panics. `debug.log` then has a line that starts with
`*** SPV client stopped:` or `*** Failed to flush the SPV store:`. Losing its peers doesn't stop it.
The store flushes every 5 seconds and on clean shutdown; a restart goes on from the last flush.
