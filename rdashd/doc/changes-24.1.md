# What changes from Dash Core 24.0

rdashd follows Dash Core v24.1.0. If you come from Dash Core 24.0, this page lists what you can notice, by what
you do with the node. If you have to change a setting or a program before you move, it is in the
[release notes](release-notes.md#if-you-come-from-dash-core-240) and not repeated here. If you already run Dash
Core 24.1, all of this is as you know it; what rdashd does in another way is in [differences.md](differences.md).

"The higher relay fee" is the change that the masternodes switch on by signalling `relay_fee`.
`getdeploymentinfo` shows whether they have.

## You run a node

| What | What changes |
|---|---|
| `prune` | Governance stays on, and the node checks superblock payments in full, as long as it has its governance index. During the first sync, block files are removed in larger steps, so the disk use can stay well below your target |
| `txindex=0` | Allowed on every network, also with governance on |
| Indexes | There is a new one, `govcollateralindex`. It always runs, and `getindexinfo` shows it. If it gets lost on a pruned node, the node starts with a warning and with governance off; one start with `-reindex` downloads the chain again and turns it on. If another index needs blocks that are pruned, the start fails and the error names that index |
| `rpccookieperms` | New: `owner`, `group` or `all` can read the RPC cookie |
| `rdash-cli` | A bad port in `rpcconnect` or `rpcport` is an error. If both name a port, `rpcport` counts, with a warning |
| The clock | Peers no longer shift the time that the node uses. It reads the system's clock and warns you if the clocks of its peers are more than ten minutes away. Keep the clock right |
| `seednode` | The node asks these nodes first, and the DNS seeds only after 30 seconds |
| `maxorphantxsize` | Takes 0 to 4,294 MB; a larger number is cut to that |
| `sporkupdate` on mainnet | Fails: sporks are no longer used there |
| Scripts that read `debug.log` | The thread that imports blocks is called `initload`, not `loadblk`. Lines about block files, pruning and wrong masternode or superblock payments have new texts. Lists of quorum members show the first 16 characters of each hash |

## You run a masternode

| What | What changes |
|---|---|
| `masternode connect` | Opens a masternode connection that stays. In 24.0 the connection was dropped again after a moment |
| `masternode status` | `quorumParticipation` is gone. While the masternode is `READY`, `signingHistory`, if it could be gathered, estimates how many recent quorum results it could sign and how many it signed. If `oneMissAway` is true, one more missed signature can make other members vote against it |
| A signing key for a masternode | `getnewoperatorkey` makes one from the recovery phrase of a descriptor wallet, which has to be unlocked, and `getoperatorkey <index>` shows it again. So the phrase, with its passphrase if it has one, is the backup. If you used the phrase before, you could get a key that you have replaced since. Use a node that isn't pruned, keep the wallet unlocked, and let `rescanblockchain` finish before you ask for a key. If the wallet is from before 24.1, or `rdash-wallet import-mnemonic` made it, call `getnewoperatorkey` once before that rescan and don't use its key |
| Quorums | A member that takes part in quorums but keeps failing to sign their result gets votes against it, and can be banned |

## You mine

| What | What changes |
|---|---|
| `generatetoaddress` and the other `generate` calls | They fail with error -1 while the node's chain doesn't have the block of the newest ChainLock. Ask again, as with [`getblocktemplate`](release-notes.md#if-you-come-from-dash-core-240) |
| `generateblock` | If the block isn't valid, the error starts with `testBlockValidity failed` |
| `getprioritisedtransactions` | New: lists what you changed with `prioritisetransaction` |

## You use a wallet

| What | What changes |
|---|---|
| Fees | With the higher relay fee, the wallet pays it. It doesn't use the discount for old coins |
| CoinJoin | Below 10 coins of one size, the wallet can split a fully mixed coin of the next size into ten. Below four fifths of `coinjoindenomsgoal`, or 40 coins if that is less, it does so only if it has enough coins of the next size, or if that is the largest. It joins ten fully mixed coins only when it has at least 10 more of them than the goal. One such exchange runs at a time, and only while you mix |
| Backups of a legacy wallet | Besides the newest 10, one is kept for each step of age: one to two hours, two to four, and so on, up to 30 files. `maxwalletbackups=10` keeps 10, and 0 turns automatic backups off. The age comes from the time in the file name, so a file you renamed is never removed |
| A payment that can't be made | The error now says when it would need too long a chain of unconfirmed payments, and when your coins and the added ones make it too large |
| A payment that a conflict replaced | `gettransaction` and the lists name the other transaction in `mempoolconflicts`, and the payment's other coins can be spent again until that one is gone |
| A mining reward that a reorg removed | The reward and what you paid with it show as abandoned, and the other coins of those payments can be spent again |
| Payments to a Platform address | At least 0.00056 DASH |
| Payments to a public key without an address, as in some mining rewards | They count in the balance and can be spent, but no longer appear under an address: not in `getreceivedbyaddress`, `listreceivedbyaddress` or the address groups |
| `walletdisplayaddress` | Fails if the device shows another address |
| `migratewallet` | The wallets it makes for watched addresses keep their labels, and an empty legacy wallet can be migrated |
| `upgradetohd` | Refused while the wallet scans |
| An unencrypted descriptor wallet whose recovery phrase doesn't fit its master key | Isn't loaded: `Wallet corrupted`. `rdash-wallet recover` puts the keys in a new wallet, without the phrase |

## You call the RPC

| Call | What changes |
|---|---|
| New calls | `importmempool`, `getprioritisedtransactions`, `descriptorprocesspsbt`, `getnewoperatorkey`, `getoperatorkey`. `submitpackage` works on every network |
| `sendall`, `send`, `fundrawtransaction`, `walletcreatefundedpsbt`, `listunspent`, `importmulti`, `importmempool`, `scanblocks` and `simulaterawtransaction` | Their options can be given as named arguments |
| `testmempoolaccept` | A package that has a transaction twice is refused as `package-contains-duplicates` |
| `submitpackage` | If a package pays too little, the error names the first transaction and its reason, no longer `package-fee-too-low` |
| `quorum info`, `getbestchainlock` | Keys and signatures are always in the basic BLS scheme, also for old blocks |
| `getblockchaininfo`, `getnetworkinfo`, `getmininginfo` | With `nodeprecatedrpc=1` in the settings, `warnings` is a list. Otherwise it stays one text |
| `getblockchaininfo` | `verificationprogress` is 0 as long as the number of transactions isn't known |
| `getchaintxstats` | `window_interval` comes before `window_tx_count` |
| `getchaintips` | After `invalidateblock`, or when a block turns out to be invalid, every branch on top of it is `invalid` at once |
| `getmempoolinfo`, `getnetworkinfo` | New: `agedcoinrelayfee`, the least fee for old coins |
| `getrawmempool`, and `mempool/contents` over REST | The transactions with the fewest unconfirmed ancestors come first, then those with the higher fee rate |
| `getwalletinfo` | New: `blank`, and `birthtime`, the time from which the wallet looks at blocks |
| `gobject prepare`, `gobject submit` | Fail while governance is off or its index isn't ready. A refused proposal says what is wrong with its collateral |
| `scanblocks` | `filter_false_positives` leaves out blocks that only seemed to match |
| `scantxoutset` | Each coin has its block's hash and its confirmations |
| `validateaddress`, `getaddressinfo` and others, with an address that isn't valid | Some errors have new texts |
| `deriveaddresses` with `combo()` | A compressed key gives two addresses, each once. An uncompressed key is an error, because its script has no address |
| `utxoupdatepsbt` | Updates the PSBT and no longer finalizes its inputs |
| `dumptxoutset` | The reply has a new field, `evo` |
