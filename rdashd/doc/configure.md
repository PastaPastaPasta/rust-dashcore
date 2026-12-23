# Configuring rdashd

Settings go in `dash.conf` or on the command line, as for `dashd`: `rdashd -help` lists them. An option
rdashd doesn't support stops the start with an error that names it.

```ini
# testnet=1
dbcache=4096

[test]
rpcport=21998
```

`port`, `rpcport`, `bind` and `rpcbind` belong to one network: before any section they apply to
mainnet only.

## RPC access

A user who can read the `.cookie` file in the network's data directory needs no password: `rdash-cli`
finds it with the same `-datadir`. For another program, add a line made by Dash Core's
`share/rpcauth/rpcauth.py`:

```ini
rpcauth=<user>:<salt>$<hash>
rpcwhitelist=<user>:getblockcount,getblock
```

RPC listens on the local machine only, unless you set both `rpcbind` and `rpcallowip`. It isn't
encrypted, so don't expose it to a network you don't trust.

## Disk use

A full mainnet node keeps every block, and `txindex` is on by default. To keep recent blocks only:

```ini
prune=2000
```

The value is in MiB. This also turns off `txindex` and governance. A pruned node can't be a masternode.

`blocksdir=<directory>` keeps the block files, most of the space, on another disk. Create the directory
for the user `rdashd` first, outside `/home`. To move the blocks of a node that has some, stop it and
move its `blocks` directory there (for testnet, to `testnet3/blocks` in the new directory). Give each
node a directory of its own: like Dash Core, rdashd writes over block files that another node left.

## Logs

`debug.log` is in the network's data directory. `debug=<category>` adds detail; `rdash-cli logging`
changes it while the node runs. After rotating the file, `sudo systemctl reload rdashd` (or SIGHUP)
makes rdashd open a new one.

## Beside dashd

Both use the same ports by default. [The rdashd README](../README.md#running-beside-dashd-or-dash-qt)
says which settings to change.
