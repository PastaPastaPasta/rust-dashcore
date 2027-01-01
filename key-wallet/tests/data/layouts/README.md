Wallet files (`Wallet::to_bytes`) with accounts that not every build can have. The test
`files_with_accounts_are_the_stored_ones` in `src/wallet/file.rs` makes the same bytes, and writes
them with `WRITE_LAYOUTS=1`. `dashd-wallet` reads them in builds with and without `bls` and `eddsa`.

- `contact.bin`: the receiving account of a contact, in the layout of a build with neither feature
- `operator.bin`: an operator account and two of a contact, in the layout of a build with `bls`
- `both.bin`: a platform account too, in the layout that every build writes now

`release-0.47.0.bin` is another kind of file, which only the tests in `src/wallet/file.rs` read.
Release 0.47.0 wrote it, built with neither feature. It has no version, as no file of that release
has one. The IDs of its contact make a layout with an Ed25519 account fit as well.

The recovery phrase is the well-known "abandon … about".
