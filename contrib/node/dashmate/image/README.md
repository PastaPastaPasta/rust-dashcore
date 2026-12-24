# rdashd image for dashmate

An image dashmate can run as its Core service. It holds `rdashd` and `rdash-cli` plus two
wrappers named as Dash Core's programs:

- `dashd` runs `rdashd -datadir=$HOME/.dashcore` with the arguments it is given;
- `dash-cli` runs `rdash-cli -datadir=$HOME/.dashcore` with the arguments it is given.

dashmate mounts its `dash.conf` at `/home/dash/.dashcore/dash.conf` and starts the service with
the command `dashd`, so `rdashd` reads that file and keeps its data under
`/home/dash/.dashcore`. `rdashd`'s own default data directory is `~/.rdashcore`.

The image runs as user `dash` (uid and gid 1000) with home `/home/dash`, which is a volume, as
Dash Core's release image does. It has no Tor setup.

## Build

```
contrib/node/dashmate/image/build.sh <tag> <context-dir>
```

`build.sh` builds `rdashd` and `rdash-cli` with `cargo build --release --locked`
(it needs `jq` to read where cargo put them), refuses a binary that needs a newer glibc than the base
image's 2.39, copies the binaries and the wrappers into `<context-dir>`, and runs
`docker build -t <tag>`.

## Use with dashmate

```
dashmate config set core.docker.image <tag>
dashmate start
```

Start with a new Core volume, or one `rdashd` wrote. `rdashd` never writes to Dash Core's
mainnet, testnet or devnet data: on such a volume it exits at start with a message that says
so. On regtest it imports data it recognises in place and refuses the rest. Going back to Dash
Core's image needs the original volume, so keep it.

`dashmate core cli <command>` then runs `dash-cli` in the container, which reads the same
`dash.conf` and the cookie `rdashd` writes.

With Platform disabled, `dashmate status` (dashmate 5.1.2) stops with a TypeError on any Core
image, Dash Core's own included. `dashmate status core` and `dashmate status --format json` work.
