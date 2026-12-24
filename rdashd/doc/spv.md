# SPV mode

`rdashd -spv` runs an SPV client instead of a full node. It keeps block headers, masternode lists,
compact block filters and their headers, verified ChainLocks, peer and ban records, and blocks
matched by a watched wallet — not the block chain, chainstate or mempool. It takes no inbound
connections and caps outbound connections at 8 (`-maxconnections` lowers it; `-connect=0` or
`-maxconnections=0` takes none).

```bash
rdashd -spv
rdashd -testnet -spv
rdashd -regtest -spv -connect=127.0.0.1:19899
```

`spv=1` works in `dash.conf` too. SPV data lives in `spv/` inside the network data directory
(`~/.rdashcore/spv` on mainnet, `testnet3/spv`, `regtest/spv`), with `spv.lock` beside it while
running.

One data directory can hold both modes; neither opens the other's store. Starting without `-spv`
when `spv/` exists logs `Found an SPV store at <dir>; full mode does not use it. Delete it to
reclaim space.` Starting with `-spv` when `chainstate/` exists logs `Found a full node's chainstate
at <dir>; -spv does not use it.`

## Options

`-spv` sets `-listen=0`, `-txindex=0` and `-disablegovernance=1` automatically. It ignores options
that only tune full-node storage, mempool, mining or full-node wallets (such as `-dbcache`,
`-maxmempool` or `-wallet`) so a shared `dash.conf` keeps working.

It refuses conflicting options before touching the data directory:

- **Blocks, chainstate and indexes:** e.g. `-txindex=1`, `-prune`, `-reindex`, `-blocksdir`, `-blocknotify`, `-stopatheight`
- **Masternodes, governance and quorums:** e.g. `-masternodeblsprivkey`, `-disablegovernance=0`, `-watchquorums`, `-sporkkey`
- **Inbound connections and serving:** e.g. `-listen=1`, `-bind`, `-externalip`, `-peerblockfilters`, `-rest`
- **Unsupported network, privacy and notification options:** e.g. `-proxy`, `-onlynet`, `-addnode`, `-zmqpub*`, `-statshost`, `-logips=0`, `-checkpoints=0`
- **Seeds, DNS and deprecated RPCs:** `-dnsseed=0` or `-fixedseeds=0` on mainnet/testnet without `-connect` or `-maxconnections=0`; `-dns=0` with a `-connect` hostname; `-deprecatedrpc=softforks`

## RPCs

`-spv` answers the control, utility and raw-transaction decode/create commands (`help`, `stop`,
`uptime`, `getrpcinfo`, `logging`, `debug`, `echo`, `echojson`, `echoipc`, `setmocktime`,
`mockscheduler`, `getmemoryinfo`, `validateaddress`, `createmultisig`, `deriveaddresses`,
`getdescriptorinfo`, `verifymessage`, `signmessagewithprivkey`, `createrawtransaction`,
`decoderawtransaction`, `decodescript`), plus:

- **Chain and network:** `getblockcount`, `getbestblockhash`, `getblockhash`, `getblockheader`, `getblockchaininfo`, `getblock`, `getbestchainlock`, `getconnectioncount`, `getnetworkinfo`, `getpeerinfo`, `sendrawtransaction`, `mnsync`
- **Wallet** (unless `-disablewallet`): `getwalletinfo`, `getbalance`, `getbalances`, `listunspent`, `listtransactions`, `gettransaction` (return `-18` without `-spvwallet`)
- **SPV status:** `getspvinfo` (hidden from `help`) returns `headers`, `filter_headers`, `filters_committed`, `chainlock_height`, `wallet_synced_height`, `masternodes`, `mempool`, `synced`, `peers`, `running` and unused `receive_addresses`

Every other RPC answers `Method not found` (`-32601`).

| Area | Difference from Dash Core |
|---|---|
| `getblockchaininfo`, chain height | `blocks` (and `getblockcount` / `getbestblockhash` / `getblockhash`) is the height the client has processed, filters and wallet included. `size_on_disk` is `spv/`; `verificationprogress` is estimated from tip header time |
| `getblockheader`, `getblock` | `getblockheader` reports `nTx: 0`. `getblock` finds only blocks the client has fetched; other known headers return `-1` (`Block not found on disk`), and `instantlock` is `false` |
| `sendrawtransaction` | No mempool to check against; returns `-25` with no peers. `maxfeerate` is checked only when every input is an unspent UTXO of the loaded wallet |
| `getpeerinfo`, `getnetworkinfo`, `mnsync` | `getpeerinfo` returns only `id`, `addr`, `inbound`, `conntime`; `getnetworkinfo` omits `relayfee` and `incrementalfee` (`timeoffset` is `0`); `mnsync` accepts `status` only |
| `-connect` | Names are looked up once, at start; `.onion` and `.i2p` names are refused |
| Wallet RPCs | `/wallet/<name>` is ignored. `getbalance` refuses `minconf` outside `0..=1`, `addlocked=true` and `avoid_reuse=true` (`-8`); `getbalances.mine` has `coinjoin: 0` and no `used`. `listunspent` refuses `coinType` and `include_immature_coinbase` (`-8`) and omits `coinjoin_rounds`, `label`, `redeemScript`, `reused` and mempool fields. `getwalletinfo`, `listtransactions` and `gettransaction` omit untracked fields (`timereceived`, unconfirmed `time`, unknown `fee`), return `[]` for labels other than `*`, and drop transactions removed by a reorg (`-5` on `gettransaction`) |

## Watching a wallet (`-spvwallet`)

`-spvwallet=<file>` (in `-help-debug`) loads one read-only wallet from a path relative to the
network data directory, outside `spv/`, `wallets/` and `backups/`. Blank lines and `#` comments are
ignored; the first line is a BIP44 account-0 extended public key (`xpub` on mainnet, `tpub` on test
chains), optionally followed by `birth=<height>`:

```text
# watch-only account xpub
tpub...
birth=1000
```

Private keys (a BIP39 mnemonic or a `key-wallet` file) are accepted on regtest only, and the file
must not be readable by group or other (`chmod 0600`). A `birth=` below the store's start height is
refused; delete `spv/` to resync from an earlier height. Without `birth=`, mainnet floors at block
`227121` and testnet starts at the store's anchor with a warning. Nothing is saved: every start
scans the store again from the birth height.

## Stopping and restarting

`rdashd -spv` stops itself with exit status `1` (logging `*** SPV client stopped:` or
`*** Failed to flush the SPV store:`) if a store or network write or flush fails, the sync loop
ends, the SPV runtime makes no progress for 60 seconds, or any thread panics. The store flushes
periodically and on clean shutdown; a restart goes on from the last flush.
