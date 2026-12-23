# Wallets written by Dash Core

`dash-coreimport/scripts/wl3-capture-wallets.py` made these on 2026-12-22 with the release binaries
of Dash Core v24.0.7 (`desc-weak` and `bdb-weak`: v23.1.0, the last release to accept a phrase whose
BIP39 checksum is wrong in the bits it did not compare). Three regtest nodes of their own, no peers.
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
| `bdb-watch` | Berkeley DB | no secret keys: a watched public key and address |

For each wallet:

- `.dat`: the wallet file, copied after `unloadwallet` and a clean stop.
- `.records`: `dash-wallet dump` of it, Core's own listing of every key and value.
- `.dump`: `dumpwallet` (legacy wallets with keys).
- `.json`: what the node said of it over RPC, and the secrets it was made with.

No wallet here has mixed: `cj_salt` is in all of them, `cj_pending_obs` in none.
