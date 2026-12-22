#!/usr/bin/env bash
# The threads of `rdashd -spv` as shipped (SB18, SB0 §7): the production feature set turns on
# neither dash-spv's fault hooks nor the filter matching that uses rayon's pool, and the
# production binary syncs, with filters, masternode lists and a reorg, on no more threads than
# rdashd/tests/spv.rs allows. rayon itself is in the graph: full mode's validation uses it.
#
# Usage: contrib/node/check-spv-threads.sh (needs the pinned dashd, contrib/setup-dashd.py)
set -euo pipefail

cd "$(dirname "$0")/../.."

graph="$(cargo tree --locked -p rdashd -e normal,features --prefix none)"
for feature in __fault-hooks parallel-filters test-utils; do
    if grep -E "^(dash-spv|key-wallet-manager|key-wallet) feature \"$feature\"" <<< "$graph"; then
        echo "check-spv-threads: rdashd's production build turns on $feature" >&2
        exit 1
    fi
done

cargo build --locked -p rdashd
target="$(cargo metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
# The test's own build would replace the binary, with its dev-dependencies' features.
binary="$target/spv-threads/rdashd"
install -D "$target/debug/rdashd" "$binary"
RDASHD_PROD_BIN="$binary" cargo test --locked -p rdashd --test spv -- \
    --exact threads_stay_within_the_bound
echo "check-spv-threads: ok"
