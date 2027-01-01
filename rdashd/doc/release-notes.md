# rdashd <version>: release notes

rdashd is a Dash full node written in Rust. It follows the rules of Dash Core v24.1.0, speaks the same P2P
protocol, and takes the same options, `dash.conf` and RPC commands. It is a separate program with its own
data directory, not a new version of Dash Core. This is its first release.

## Should you use it?

| You run | This release |
|---|---|
| A full node, for yourself or behind a service | Yes. Run it beside Dash Core first: `getbestblockhash` and the calls your service makes should give the same answers |
| A masternode on testnet or a devnet, or an evonode on testnet | Yes: [masternode.md](masternode.md), [evonode.md](evonode.md) |
| A masternode or evonode on mainnet | **Not yet.** Stay on Dash Core: rdashd refuses `masternodeblsprivkey` there |
| A wallet with funds that matter | Not yet: keep it in Dash Core. rdashd's wallets are new, and none has mixed with CoinJoin on testnet or mainnet yet |

## What you need

| System | What you get |
|---|---|
| Linux on x86_64, with glibc 2.31 or later (from Debian 11 or Ubuntu 20.04) | Release archives with a systemd service |
| Linux on aarch64, with glibc 2.34 or later (from Debian 12 or Ubuntu 22.04) | Release archives with a systemd service |
| macOS | No archive. You can build it yourself: [install.md](install.md#macos) |
| Windows, 64-bit | No archive. It builds, but [less is tested](limitations.md#on-windows) |

In December 2026 a mainnet node takes 58 GB of disk and a testnet node 6 GB, with the indexes that are on by
default, `txindex` among them. Taking over Dash Core's chain used up to 3.2 GB of memory.

There is no graphical program such as `dash-qt`.

## Install

[install.md](install.md) has the commands. Use `rdashd`, `rdash-cli` and `rdash-wallet` where you used `dashd`,
`dash-cli` and `dash-wallet`; `rdash-cli tx` and `rdash-cli util` replace `dash-tx` and `dash-util`. Options such
as `-testnet` go after `tx` or `util`.

On its first start rdashd downloads the chain. To reuse the blocks of a Dash Core node, import them **before**
that start.

## Move from Dash Core

[migrate.md](migrate.md) has every step. In short:

1. Install rdashd, but don't start it: leave out the last command of install.md, `systemctl enable --now`.
2. Choose the import. Both only read Dash Core's directory.
   - The safe one checks every block again. It took 16 and a half hours on mainnet.
   - The [fast one](fast-import.md) took four and a half. It trusts a Dash Core v24.0 or v24.1 node, and needs a
     report from it **before you stop it**.
3. Stop Dash Core, import, and start rdashd. To run both at once, give one of them
   [other ports](../README.md#running-beside-dashd-or-dash-qt): their defaults are the same.
4. Wallets don't come along. `rdash-wallet import-core` [copies them](migrate.md#wallets) in a step of its own.

A node that is pruned or keeps its blocks in a `-blocksdir` can't be imported: let rdashd download the chain.

### If you come from Dash Core 24.0

rdashd behaves as Dash Core v24.1 does, so its
[release notes](https://github.com/dashpay/dash/blob/v24.1.0/doc/release-notes.md) apply here too, except for what
[limitations.md](limitations.md) lists: rdashd can't start from a snapshot, for example. Check these before you
move. [changes-24.1.md](changes-24.1.md) has the rest of what you can notice, for operators, miners, wallet users
and programs that call the RPC:

| You use | What changes |
|---|---|
| `maxtimeadjustment` | Take it out. On the command line it stops the start, in `dash.conf` it is ignored |
| `upnp` | UPnP is gone. If `natpmp` isn't set, it gets the value of `upnp`. `natpmp=1` asks the router by PCP or NAT-PMP |
| `paytxfee` below 0.001 DASH/kB, `maxtxfee` below 0.001 DASH | Take it out or raise it. Once the masternodes have signalled the higher relay fee, a node with wallets no longer starts with it, and `settxfee` refuses less too. With a `minrelaytxfee` of your own, that is the least instead |
| Software that pays 1 duff per byte | Let it pay 100. From that signal on, less is relayed only if the coins spent are old and large enough, and outputs below 0.001 DASH make it cost more |
| Bare multisig or pay-to-pubkey outputs | A transaction that creates one is no longer relayed. `permitbaremultisig=1` allows the first kind |
| `gettxoutsetinfo` | `hash_serialized_2` is now `hash_serialized_3`, in the call and in the reply, and the hash is another one |
| `dumptxoutset` | The file has a new format, which tools for v24.0 can't read |
| JSON-RPC 2.0 (`"jsonrpc": "2.0"` in the request) | A call that fails has the HTTP status 200: look for `error` in the reply. A call without an `id` runs, but gets no reply (status 204) |
| `estimatesmartfee` | The estimates are economical unless you ask for `conservative` |
| `sendrawtransaction` for an output that burns money | Refused, unless `maxburnamount` allows the amount |
| `getblocktemplate` | Error -10 also means that the node's chain doesn't have the block of the newest ChainLock yet. Ask again |
| `quorum dkginfo`, to find a time for maintenance | `active_dkgs` counts the sessions that the masternode is a member of. On a node that is no masternode, set `watchquorums=1` and give its `proTxHash`: without one it is always 0 |
| `getblockchaininfo`, `getdeploymentinfo` | `v24` has `active` and `height`, but no `bip9` or `ehf_height` any more. `getblocktemplate` no longer names it in `rules` |
| `vbparams=v24:…` on regtest | It stops the start. Use `testactivationheight=v24@<height>` |
| Your own devnet or regtest network | Sporks are signed in a new form, and the old ones are dropped. Move all nodes and the spork signer together, then set your sporks again. Start a new chain too: what 24.0 made is no longer valid, on a devnet from block 2 on and on regtest from block 432 on |
| A masternode or an evonode | On mainnet, and on test networks where quorum PoSe is on, one below 24.1 counts as a bad quorum member and can get banned. Don't go back to 24.0 |

## Go back to Dash Core

Stop rdashd and start Dash Core on its old directory. It downloads the blocks it missed. A wallet you have used
in rdashd has to be [moved back](migrate.md#wallets) separately. A masternode or an evonode goes back to Dash
Core 24.1 or later, not to 24.0.

Keep Dash Core's directory until you are sure. Never run both nodes with the same masternode key.

## Known differences

- **Version checks.** `getnetworkinfo` gives the number of the Dash Core release that rdashd follows in `version`,
  240100 for v24.1.0, so tools that ask for a minimum Dash Core version work. `buildversion` and `subversion`
  name rdashd and its own version. To tell the two nodes apart, use `subversion`.
- **Texts.** Some error messages and log lines are worded differently. Scripts should go by the RPC error code.
- **Wallets are off**, except on regtest, until you set `disablewallet=0`. rdashd can't open a `wallet.dat` of
  Dash Core: import it.
- **Disk errors.** After a failed write of the chain data rdashd stops, where Dash Core sometimes goes on.

[differences.md](differences.md) lists the differences you can notice, and [limitations.md](limitations.md) what
rdashd can't do yet.

## Later releases

Each release will open the data directories of the two releases before it. Once it has converted a directory or a
wallet, an older release refuses it, so make a copy first: [upgrade.md](upgrade.md). As with Dash Core, install the
release that knows a network upgrade before that upgrade activates.

## If something goes wrong

Go back to Dash Core, then report it at <https://github.com/dashpay/rust-dashcore/issues> with what
`rdashd -version` prints (it names the build), your system and the end of `debug.log`. Read the log before you post it: it
can have your IP address and file paths in it. Never post keys, `dash.conf` or a wallet.
