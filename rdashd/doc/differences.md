# Differences from Dash Core

rdashd follows Dash Core v24.1.0: the same rules, the same P2P protocol, and the same options and RPC replies.
This page lists the places where an operator can see a difference. None of these differences changes which
blocks and transactions are valid, or the P2P protocol itself. Where no line says what to do, you have
nothing to do.

What rdashd can't do yet is in [limitations.md](limitations.md). A node with `-spv` has
[a list of its own](spv.md).

## Start and options

| Option or call | What you see |
|---|---|
| `-version`, `getnetworkinfo` | rdashd's own name and version in `-version`, `buildversion` and `subversion`. The first two and the start of `debug.log` also name the build: `v0.47.0-rc.1+` or `v0.47.0+release.` and the start of its commit. A build of your own has neither, and `-version` says so. The number in `version` is that of Dash Core v24.1.0, 240100 |
| `rdash-cli`: `-version`, `-help`, `-netinfo` | Its own name and version, and the first line of `-version` and `-help` ends with the Dash Core release that it follows: a script that reads the first number there gets rdash-cli's version. `-help` also names `rdash-cli tx` and `rdash-cli util`, which replace `dash-tx` and `dash-util` |
| `-datadir` | The default is rdashd's own, `~/.rdashcore` on Linux ([other systems](../README.md#data-directory)) |
| `-help` | Also lists `-spv`, `-importcoredatadir` and the options of that import. `-help-debug` also lists a few of rdashd's own for developers, such as `-mnxcheck` |
| `-socketevents` | Accepted, checked and shown as in Dash Core, but it changes nothing: rdashd always waits for the network in the way that suits the system |
| `dash.conf` | A line that isn't valid UTF-8 stops the start with `parse error on line N: the line is not UTF-8`. Save the file as UTF-8. In a comment such text is accepted. On the command line it stops the start too |
| `-zmqpub...hwm=0` | Keeps at most 100,000 messages for a subscriber that doesn't read, not any number of them. With any limit, all subscribers can miss some if very many come at once. The next message's sequence number shows the gap |
| `-forceevodbrepair` | The log says that there is nothing to repair. rdashd never wrote masternode lists that need it |

## RPC

| Call | What you see |
|---|---|
| Every call | A few error texts are worded differently. Scripts should go by the error code |
| Many callers at once under a low limit of open files | rdashd has a number of places for RPC connections, which follows from the limit. Further callers wait, and while all places are taken, each reply closes its connection: [configure.md](configure.md#rpc-access) |
| `verifychain` | At level 3 or 4, a node that has been running for a while can check more or fewer blocks than Dash Core does. A transaction sent right after it can be refused with another reason. To compare the two programs, call it right after the start |
| `getblocktemplate` | While the node is stopping, a call with a wrong parameter can get the error for that parameter instead of the one for a stopping node |
| `gobject list`, `diff`, `get` and `deserialize` | Text that isn't valid UTF-8 is shown with the sign `�` for each part that can't be read. `DataHex` has the exact bytes; for `deserialize` they are in the hex you gave it |
| `protx register_prepare` and its `_legacy` and `_evo` forms, `protx shared_update_registrar_prepare` | The inputs of the transaction in `tx` have no signatures yet, so it is shorter. The next step signs it, as in Dash Core. Don't work out a fee rate from it |

## Wallets

Except on regtest, wallets are off until you [turn them on](configure.md#wallets).

### Files and moving

| Option or call | What you see |
|---|---|
| `getwalletinfo`, `rdash-wallet info` | A legacy wallet has the format `sqlite`, not `bdb`. Dash Core can't open it, nor rdashd a legacy wallet of Dash Core: [move it](migrate.md#wallets) |
| `loadwallet`, `-wallet` | A legacy wallet is a directory with a `wallet.dat` in it, as a descriptor wallet is. One that is a plain file isn't loaded. A copy of a loaded legacy wallet can be loaded beside it: don't spend from both |
| `rdash-wallet import-core` | The new wallet's key pool has the default size. With a larger `-keypool`, the next load fills it, but not in an encrypted legacy wallet: unlock that and call `keypoolrefill` |
| `rdash-wallet dump`, `createfromdump` | `dump` asks for the passphrase of an encrypted wallet of rdashd, and `createfromdump` for that of an encrypted dump. What can't be taken over is listed on standard error. `createfromdump` refuses a dump whose wallet wouldn't load |
| `rdash-wallet -format` | Changes nothing: every new wallet has the format `sqlite` |
| `rdash-wallet create`, `createfromdump` | No wallet is made where there is a `wallet.dat-journal`, a `wallet.dat-wal`, a `wallet.dat-shm` or a `wallet.dat` that is a link to nowhere: they can belong to another wallet. For the same reason no part of a wallet's name can be one of the first three names or start with `wallet.dat.rdashd-`. Where the network's directory isn't there yet, the command makes it with a `wallets` directory in it, and a relative name starts from `wallets`. With Dash Core's tool it starts from the network's directory itself |
| `rdash-wallet salvage` | Refused: rdashd has no Berkeley DB files. For a damaged wallet use [`recover`](configure.md#wallets) |
| `dumpwallet` | The first line names rdashd and its version |
| `migratewallet` | A legacy wallet with more than one HD account is refused, and it stays loaded and as it was |
| `listdescriptors true` | Shows the recovery phrase also beside descriptors that you imported, if they have the wallet's own master key |

### Keys and seeds

| Option or call | What you see |
|---|---|
| `-mnemonic`, `-mnemonicpassphrase`, `-hdseed` | They also count for a wallet that `createwallet` makes with a passphrase, and `-mnemonic` and `-mnemonicpassphrase` also when they stand in the network's section of `dash.conf`. Dash Core makes such a wallet from a new random phrase. With an invalid phrase or seed there, `createwallet` fails. Take the options out and restart once you have the wallet: the next new wallet can get the same phrase. As in Dash Core, `-hdseed` is only for legacy wallets: a descriptor wallet, the usual kind, gets another seed, so back it up |
| `importprivkey`, `importmulti`, `importelectrumwallet` | In a legacy wallet, the secret key for a public key that you imported earlier is taken at the first call, and kept |
| `walletdisplayaddress` | A signing device shows an address that you just imported at once, without loading the wallet again |
| `encryptwallet` | If it fails, the wallet is still whole: without a passphrase, or fully encrypted. The error says so if it is encrypted and the old file couldn't be removed; the next load removes it. If the wallet's calls fail afterwards, load it again |

### Balances and coins

| Option or call | What you see |
|---|---|
| `importdescriptors`, `setwalletflag avoid_reuse`, `setcoinjoinrounds` | Balances and history follow the change at once. In Dash Core they can wait until the wallet is loaded again |
| `listlabels`, `getaddressesbylabel` and the received-by calls, with an active ranged `pk()` descriptor | A payment to it makes no entry in the address book, because its script has no address. Dash Core can store one with an empty address |
| `getbalance` and the received-by calls, with `addlocked` | A payment with an InstantSend lock and a ChainLock counts each time, whatever you called before |
| `listtransactions`, `listsinceblock` | A payment is no longer listed as received once a ChainLock confirms another one that spends the same coins, even if it had an InstantSend lock |
| `getbalances`, `listunspent`, `sendall` | Once InstantSend is turned off, an unconfirmed payment that had a lock counts as untrusted at once |

### Scans and backups

| Option or call | What you see |
|---|---|
| `-walletnotify` | After a crash the wallet reads some blocks again, so the command can run a second time for the same transaction. Your script has to allow for that |
| Automatic backups of legacy wallets | Only files named like a backup, `<wallet>.<YYYY-MM-DD-HH-MM>`, are counted, and the oldest of them removed. Unfinished ones go after an hour. Other files in that directory stay |
| Imports with a rescan | If the node stops during the rescan, the next load makes up for it and can take longer. If a pruned node no longer has the blocks, `loadwallet` warns you |
| `loadwallet` | After a reorg during the load, rdashd goes on from the fork, up to three times. Dash Core's load fails at the first |
| `rescanblockchain` with `-blockfilterindex` | A reorg can end the rescan with `Rescan failed. Potentially corrupted data files.` also at a block that has nothing for the wallet. Call it again |

## Files

| What | What you see |
|---|---|
| The databases | They are rdashd's own. Neither program can use the other's directory: [migrate.md](migrate.md) says how to move. On regtest, rdashd puts Dash Core's databases into a `core-import-*` directory and builds its own from the blocks |
| Saving | rdashd saves its state at other moments than Dash Core |
| A write of the chain data fails | rdashd stops, with exit status 1, and doesn't try the same data again. Free some space or replace the disk, then start it. It goes on from what it last saved, often a few blocks back. If this was at the end of a `-reindex`, that goes on too |
| A stored block can't be read | rdashd can stop where Dash Core goes on, for instance if it needs the block to know a quorum's members. `debug.log` then names the block and says what helps |
| A write to a wallet's file fails | Only that wallet stops, and its calls answer with an error. Free some space, then call `unloadwallet` and `loadwallet` |
| An internal check fails | rdashd logs it and shuts down with exit status 1, without a core dump. Please [report it](release-notes.md#if-something-goes-wrong) |
| An index is damaged | `getaddressbalance`, `getaddressdeltas`, `getaddresstxids`, `getaddressutxos` and `getblockhashes` answer with an error, not with a part of the result. [Build the index again](upgrade.md#rewriting-the-databases) |

## Logs

A tool that reads `debug.log` can meet these:

- A few lines are worded differently, above all after a disk or database error, where the system's or the
  database's own words follow.
- These lines never appear: the first masternode list snapshot (`initial snapshot`), the expiry of a hard fork
  signal (`is expired at height`), and the lines about the repair of masternode lists at the start.
  `Wrote snapshot` is missing now and then.
- With `-logsourcelocations` a line names rdashd's source files, and with `-logthreadnames` rdashd's threads.
- A warning about a confusing `-no...` option hides the value if the option is a secret one, and so do the
  lines about the options in `settings.json`.
- On 64-bit ARM Linux, a processor with the `RNDR` instructions adds the line
  `Using RNDR and RNDRRS as additional entropy sources`.
