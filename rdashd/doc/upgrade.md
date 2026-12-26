# Upgrading rdashd

```bash
sudo systemctl stop rdashd
# Optional: a copy to go back to. If one is left from an earlier upgrade, mkdir fails and nothing is copied.
sudo mkdir /var/lib/rdashd.before && sudo cp -a --reflink=auto /var/lib/rdashd/. /var/lib/rdashd.before/
sudo install -m 0755 bin/rdashd bin/rdash-cli bin/rdash-wallet /usr/bin/
sudo install -m 0644 share/rdashd.service /lib/systemd/system/
sudo systemctl daemon-reload
sudo systemctl start rdashd
```

If `blocksdir` is set in `dash.conf`, copy that directory at the same time.

A release opens the data directory of either of the two releases before it. If the format of a
database changed, the first start converts it in place, and `systemctl start` waits for that. You can
stop the node, or lose power, while it converts: the next start continues.

## Rewriting the databases

Some releases make the databases faster to read, for example for the masternode lists that `protx diff`
and `quorum listextended` use. That applies only to files written from then on. One start with
`forcecompactdb=1` in `dash.conf` compacts the databases: about 40 seconds longer on testnet. Afterwards,
take the line out again, or every start does it. A node with `spv` refuses the option: it has no such
databases.

This can leave most files of an index unchanged. To give the whole index the faster format, build it
again, but not with `prune`: the node may have deleted blocks it needs for that. Stop the node, delete the
index's directory in the network's data directory, for example `indexes/addressindex`, and start the node
with the index still turned on. It builds the index as it runs. Until `getindexinfo` shows
`"synced": true` for it, calls that use this index may fail or miss results. The address, transaction,
spent and timestamp indexes together took about 30 minutes on testnet.

## Going back to an older release

Once a newer release has converted a database, an older one refuses to start and changes nothing:

```text
Error: The database <dir> has format version 2, and this release of rdashd reads up to version 1: a
newer release used this data directory. No database was changed. Start that release again, or use a
copy of the data directory made before the upgrade.
```

Start the newer release again, or put back the copy you made before the upgrade (with the one of
`blocksdir`).

On a masternode those are the only ways: its key shares and votes in its current quorums are in
`llmq/`, and `-reindex` deletes them too. Any other node can do without a copy. Delete the directory the
error names and start the older release again, until it names no more:

- `chainstate`: give the last start `-reindex`. It rebuilds the chain from the block files, which takes as
  long as a first sync without the download. With `prune` it downloads the chain again.
- `indexes/...`: rdashd builds the index again as it runs. With `prune` it lacks the blocks for that: turn the
  index off.
- `llmq/isdb`: rdashd starts without the InstantSend locks it had.
- `llmq/...` otherwise: rdashd collects the data again from its peers.

If the format didn't change between the two releases, the older one just starts.

## Skipping releases

From a release more than two back, rdashd may refuse with "from a release too old for it". Start a
release in between once, then the one you want.
