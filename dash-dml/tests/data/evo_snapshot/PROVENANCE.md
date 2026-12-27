# EvoSnapshot vectors and verdicts (O9b S6a, v4 with V241-38)

Made by Dash Core's own code: `contrib/node/o9b-evo-snapshot/build.sh` links
`evo_snapshot_vectors.cpp` into a copy of test_dash from a fresh, blob-verified build of
v24.1.0-rc.3. The file's fixture block is `src/test/evo_snapshot_tests.cpp` lines 1-284 at the
tag, verbatim.

The build's MANIFEST (2026-12-25, the build host):

```
tag v24.1.0-rc.3
commit ff7d37b6ed0c3b739df3e9e74ba013a13410bca8
tree 0cd666e5ede2080385a6115fb774cc832923628d
build fresh
anchor 00a183a9b0429f4498fc4011781521abd6a5cc76ae66ace62ca7f432be17c97d
source d850a3d52805c0d8c256429d50599814e39eba821f656fcfb677725435bd3545 evo_snapshot_vectors.cpp
core-test 2f6f7f077e7121969703d9adab5936ea423ee46a src/test/evo_snapshot_tests.cpp
compiler g++ (Ubuntu 15.2.0-16ubuntu1) 15.2.0
binary ff2324c30afd17407fb2d7e3550104aea30ed61b385a9f226dfb0593eb042f7d
```

## The files

- **`vectors.txt`**: Core's dump of its fixtures, one line each: `<name> <kind> <hex> <verdict>`.
  - The fixtures are `SyntheticSnapshot()` (forward and reverse representation), a default
    snapshot, a list-only snapshot and one with MNHF signals.
  - Also dumped: the populated list, its historical diffs, its commitments, its rotation snapshots,
    and `rotation_bitset_larger_than_quorum_roundtrips`'s entry.
  - `populated` carries the hash Core's `populated_v4_golden_value` pins.
  - Made by:

    ```
    O9B_DUMP=vectors.txt test_dash_o9b --run_test=o9b_evo_snapshot_vectors/dump
    ```

- **`verdicts.txt`**: Core's verdict on each crafted input: `<name> <kind> <sha256 of the input>
  <verdict>`.
  - Kinds are `vectors.txt`'s, plus `reconstruct:<budget>`: the snapshot decoded, then its
    history replayed again by `ReconstructHistoricalMNLists` under that record budget (`ok`
    ends with the number of lists).
  - The inputs are defined once, in `src/snapshot/tests.rs`'s `crafted()`. They are regenerated at
    test time and checked against the recorded hash, so the larger ones (about 8 MB of hex in all)
    are not stored. The two `records_*` cases (`record_budget_cases()`, 100,000 masternodes each)
    are checked only by the ignored `record_budget_constant_matches_core`, in release; the
    generator wants release too. The test checks the kind as well, so a case can't be judged
    as one kind and tested as another (a `reconstruct` budget, say).
  - No input has a rotation snapshot of mode 4:
    `rotation_snapshots_of_short_quarters_step_forward` tests it against v24.1's own cases.
  - Made by:

    ```
    O9B_CRAFTED=crafted.txt cargo test --release -p dash-dml --lib snapshot::tests::gen_crafted -- --ignored
    O9B_JUDGE=crafted.txt O9B_VERDICTS=verdicts.txt test_dash_o9b --run_test=o9b_evo_snapshot_vectors/judge
    ```

## Verdict format

A verdict is one of:

- `ok <unread bytes> <sha256 of the re-encoding> [<GetEvoSnapshotHash> <CanonicalMNListHash>]`
- `fail <exception class> <what()>`

Hashes are `uint256::ToString`, which is the bytes reversed, in hex.

The tests compare after two normalizations:

- They strip libstdc++'s `: iostream error` suffix. `Validate` rethrows a replay error's `what()`,
  so those errors carry the suffix twice.
- They read Core's `DataStream::read(): end of data` as `end of data`.

## Regenerating

Rerun `build.sh` (or `O9B_REUSE=1` on an anchored tree), then the commands above. If the
generator changes, regenerate `verdicts.txt`: `crafted_verdicts_match_core` refuses an input whose
hash differs from the recorded one, and refuses a stale count.
