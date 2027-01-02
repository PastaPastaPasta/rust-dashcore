# Configuring rdashd

Settings go in `dash.conf` or on the command line, as for `dashd`: `rdashd -help` lists them. An option
rdashd doesn't support stops the start with an error that names it. As in Dash Core, a name it doesn't know, for
instance a misspelled one, does so only on the command line. In `dash.conf` it is ignored: search `debug.log` for
`Ignoring unknown configuration value`.

```ini
# testnet=1
dbcache=4096

[test]
rpcport=21998
```

`port`, `rpcport`, `bind` and `rpcbind` belong to one network: before any section they apply to
mainnet only.

The `rdash-cli` commands on this page ask the service that [install.md](install.md) sets up:

```bash
alias rdash-cli='sudo -u rdashd rdash-cli -conf=/etc/rdashd/dash.conf -datadir=/var/lib/rdashd'
```

`tx` and `util` ask no node and must be the first word: write `\rdash-cli tx`, without the alias.

## RPC access

A user who can read the `.cookie` file in the network's data directory needs no password: `rdash-cli`
finds it with the same `-datadir`. For another program, add a line made by Dash Core's
`share/rpcauth/rpcauth.py`:

```ini
rpcauth=<user>:<salt>$<hash>
rpcwhitelist=<user>:getblockcount,getblock
rpcwhitelistdefault=0
```

Without the last line, users who have no `rpcwhitelist` may call nothing, `rdash-cli` with the cookie among them.

RPC listens on the local machine only, unless you set both `rpcbind` and `rpcallowip`. It isn't
encrypted, so don't expose it to a network you don't trust.

How many RPC connections can be open at once depends on the limit of open files. The start raises
the soft limit by itself, and where the hard limit is high there is room for at least 2,048. When
the log says "all … places for RPC connections are taken", further callers wait until one closes. An
idle connection is then closed after 30 seconds, even if `rpcservertimeout` allows more. A request
that has waited is still carried out when its caller has given up, so check whether a payment went
out before you send it again. A higher limit of open files gives more places: `ulimit -n`, or
`LimitNOFILE` in a systemd unit. 8,192 is enough for all of this. On Windows there is no such
number.

Below a limit of 394 open files (538 with every index) the node also keeps fewer peers than
`maxconnections` asks for, because the databases' files and 16 places for RPC come first: a plain
node has 31 peers at a limit of 300. The log then says "Reducing -maxconnections", and the same
setting helps.

## Disk use

A full mainnet node keeps every block, and `txindex` is on by default. To keep recent blocks only:

```ini
prune=2000
```

The value is in MiB. This also turns off `txindex`. A pruned node can't be a masternode.

`blocksdir=<directory>` keeps the block files, most of the space, on another disk. Create the directory
for the user `rdashd` first, outside `/home`. To move the blocks of a node that has some, stop it and
move its `blocks` directory there (for testnet, to `testnet3/blocks` in the new directory). Give each
node a directory of its own: like Dash Core, rdashd writes over block files that another node left.

## Wallets

rdashd starts without wallets, except on regtest, and the wallet RPCs answer `Method not found`. This turns
them on:

```ini
disablewallet=0
```

`rdash-cli createwallet <name>` then makes a descriptor wallet, `backupwallet <file>` saves a copy and
`restorewallet <name> <file>` opens one. The node writes and reads these files, not `rdash-cli`, so give a full
path that the node's user can use. For the service that is `/var/lib/rdashd/<name>.backup`: copy the file away from
there with `sudo`. It can't write to `/home` or `/root`. Don't use `/tmp`: the service has one of its own, which is
removed with your copy when it stops. The same goes for `dumpwallet` and `importwallet`.

With more than one wallet loaded, name it:
`rdash-cli -rpcwallet=<name> getnewaddress`.

As in Dash Core, a payment can get a txid and still be refused by the mempool, for instance when you gave it
a fee rate that is too low for a full mempool. It then stays in the wallet as unconfirmed, and its coins are
tied up. `getmempoolentry <txid>` answers `Transaction not in mempool`. To free the coins:

```sh
rdash-cli -rpcwallet=<name> abandontransaction <txid>
```

If another transaction in the mempool spends one of the payment's coins, the others are free as long as it is
there, and `gettransaction` names it in `mempoolconflicts`.

A new wallet isn't encrypted: whoever can read `wallet.dat` or a backup of it can spend the coins. These
encrypt it, and later unlock it for 60 seconds. Both read the passphrase from the terminal, which keeps it
out of the shell's history. The first shows it as you type; press Enter and then Ctrl-D after it:

```sh
rdash-cli -rpcwallet=<name> -stdin encryptwallet
rdash-cli -rpcwallet=<name> -stdinwalletpassphrase walletpassphrase 60
```

A legacy wallet needs three options:
`rdash-cli -named createwallet wallet_name=<name> descriptors=false load_on_startup=true`.

If a wallet no longer loads or unlocks, restore a backup. As long as `dash.conf` (`wallet=`) or
`settings.json` names a damaged wallet, the node doesn't start: take the name out. Without a backup, stop the
node, copy the damaged wallet, and let `rdash-wallet` make a new wallet of the keys that can still be read. On
testnet the wallet to copy is `/var/lib/rdashd/testnet3/wallets/<name>`, and `rdash-wallet` needs `-testnet`: it
doesn't read `dash.conf`.

```sh
sudo cp -a /var/lib/rdashd/wallets/<name> /root/
sudo rdash-wallet -datadir=/var/lib/rdashd -wallet=<name> recover <new-name>
sudo chown -R rdashd:rdashd /var/lib/rdashd
```

`recover` asks for the damaged wallet's passphrase (press Enter if it has none), gives the new wallet the
same one, and warns of what it leaves out. Start the node; `rdash-cli loadwallet <new-name> true` loads the
wallet, now and at each start, and finds its coins on the chain. A pruned node can't do that.
The copy in `/root` has the wallet's keys in it: delete it once the new wallet shows its coins.

Dash Core's `dash-wallet salvage` is for Berkeley DB files. rdashd has none, so `rdash-wallet salvage` is
refused.

The wallets are new. rdashd can't open a Dash Core `wallet.dat`; `rdash-wallet`
[imports it](migrate.md#wallets).

Mixing with CoinJoin is newer still: try it on testnet first. `rdash-cli -rpcwallet=<name> coinjoin start`
starts it, or `coinjoinautostart=1` with the node, and `enablecoinjoin=0` turns it off, as in Dash Core. A
legacy wallet that mixes needs its automatic backups: with `createwalletbackups=0` or
`maxwalletbackups=0` mixing stops, and after a failed backup no new round starts.

Keep funds that matter in Dash Core for now. A node with `masternodeblsprivkey` can't have wallets, as in
Dash Core.

## Logs

`debug.log` is in the network's data directory. `debug=<category>` adds detail; `rdash-cli logging`
changes it while the node runs. After rotating the file, `sudo systemctl reload rdashd` (or SIGHUP)
makes rdashd open a new one.

If the node doesn't start, the end of `debug.log` says why. Some errors in the settings come before the log is
open: they are on the terminal, or for the service in `journalctl -u rdashd`. With `-daemonwait` the terminal only
points to the log. If that has nothing new, start once without `-daemonwait` to see the error.

## Beside dashd

Both use the same ports by default. [The rdashd README](../README.md#running-beside-dashd-or-dash-qt)
says which settings to change.
