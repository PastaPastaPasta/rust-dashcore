# Wallets written by Dash Core

`dash-coreimport/scripts/wl3-capture-wallets.py` made these on 2026-12-22 with the release binaries
of Dash Core v24.0.7 (`desc-weak` and `bdb-weak`: v23.1.0, the last release to accept a phrase whose
BIP39 checksum is wrong in the bits it did not compare). Regtest nodes of their own, no peers.
Every phrase and key is a published test vector, a hash of a label in the script, or random and made
by those nodes. None was used on another network.

    python3 dash-coreimport/scripts/wl3-capture-wallets.py \
        --bindir <v24.0.7>/bin --bindir23 <v23.1.0>/bin --outdir <out>

A new capture has other keys, transactions and block hashes, but the same structure.

| wallet | container | what it is for |
|---|---|---|
| `desc-mnemonic` | SQLite | descriptors from a phrase with a passphrase; `avoid_reuse`; coins of CoinJoin's denominations |
| `desc-encrypted` | SQLite | the same, encrypted; phrase passphrase and wallet passphrase are not ASCII |
| `desc-weak` | SQLite | a phrase only Core before v24.0.6 accepts |
| `desc-nomnemonic` | SQLite | imported descriptors: an extended secret key and a single one, no phrase |
| `desc-watch` | SQLite | no secret keys: an extended public key and an `addr()` |
| `desc-migrated` | SQLite | a legacy wallet after `migratewallet` |
| `bdb-hd` | Berkeley DB | `hdchain`; loose keys (one uncompressed), a multisig, a watched address |
| `bdb-encrypted` | Berkeley DB | `chdchain` |
| `bdb-hdseed` | Berkeley DB | an HD seed from `sethdseed`: 32 bytes, no phrase |
| `bdb-weak` | Berkeley DB | as `desc-weak` |
| `bdb-nonhd` | Berkeley DB | `-usehd=0`: loose keys only |
| `bdb-nonhd-encrypted` | Berkeley DB | the same, encrypted (`ckey`) |
| `bdb-undone` | Berkeley DB | payments with change that did not come to be: one abandoned, one that a block conflicts with; a reward of a block that left the chain. Made on 2026-12-23 with `--runs undone`; its `.dump` is left out |
| `bdb-watch` | Berkeley DB | no secret keys: a watched public key and address |

For each wallet:

- `.dat`: the wallet file, copied after `unloadwallet` and a clean stop.
- `.records`: `dash-wallet dump` of it, Core's own listing of every key and value.
- `.dump`: `dumpwallet` (legacy wallets with keys).
- `.json`: what the node said of it over RPC, and the secrets it was made with.

`cj_salt` is in all of them, `cj_pending_obs` in none.

## Wallets that mixed

`dash-coreimport/scripts/wl3-capture-mixed.py` made `desc-mixed` (SQLite) and `bdb-mixed` (Berkeley
DB) on 2026-12-22, with the same release and the network of `contrib/node/cj1-transcripts` (the
`regtest-mn` image of v0.0.4). Two nodes, one with each wallet, mixed with each other through its
four masternodes, with `-coinjoinrounds=2`. Then each wallet paid with one mixed coin. Both seeds
are of published test phrases without a passphrase: `desc-mixed` the one of `desc-mnemonic`,
`bdb-mixed` the one of `bdb-hd`. There is no `.dump` of `bdb-mixed`.

## `migratewallet`

`--runs migrate` makes four legacy wallets and has Core migrate them: `<name>.legacy.records` is the
wallet before, the others are the wallets after.

| wallet | what it is for |
|---|---|
| `migrate-hd` | an HD chain, loose keys (one uncompressed), multisigs with all keys, watched and not watched, and what `importaddress`, `importpubkey` and `importmulti` add; payments whose input alone says whose they are; it becomes three wallets |
| `migrate-loose` | two loose keys, one with its origin, and no HD chain, so Core makes a new phrase |
| `migrate-seed` | an HD seed from `sethdseed`: no phrase |
| `migrate-watch` | no secret keys: two watched public keys in the key pool, and a multisig that is not watched, for which Core makes a second wallet |

Where their keys come from:

- `migrate-hd`: the published BIP39 test phrase "legal winner thank year ...", passphrase TREZOR, and
  two loose keys that are SHA256 of labels in the script. What it watches are public keys and
  addresses of random keys the node made.
- `migrate-loose`: two loose keys, SHA256 of labels in the script. Core made a new random phrase for
  it during the migration; it is in the file.
- `migrate-seed`: a seed that is SHA256 of a label in the script.
- `migrate-watch`: public keys only, of random keys the node made.

The node was Dash Core v24.0.7 on a regtest of its own with no peers. No key was ever used with real
funds.
