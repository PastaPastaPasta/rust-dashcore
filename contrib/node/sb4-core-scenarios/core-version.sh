#!/usr/bin/env bash
# The Dash Core version a build of the harness is for: prints "<pin> <commit> <tag>".
# Without an argument it is the pin of dash-oracle-sys/pins.txt; a tag or commit of
# Dash Core names another one (then <pin> is "-", unless it is the pin's commit).
# build.sh, check-seam.sh and regen.py all ask here, so they expect the same commit.
#
# usage: core-version.sh [<tag or commit>]     (DASH_SRC: see build.sh)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
dash_src=${DASH_SRC:-$HOME/workspace/dash}
fail() { echo "[core-version] $*" >&2; exit 1; }

pins=$(awk '!/^#/ && NF { print $1, $2 }' "$here/../../../dash-oracle-sys/pins.txt")
[ "$(echo "$pins" | grep -c .)" = 1 ] || fail "pins.txt must have exactly one pin"
read -r pin pin_commit <<< "$pins"
want=${1:-$pin_commit}
commit=$(git -C "$dash_src" rev-parse --verify --quiet "$want^{commit}") || fail "$want is not a commit of $dash_src"
[ "$commit" = "$pin_commit" ] || pin=-
tag=$(git -C "$dash_src" describe --tags --abbrev=0 "$commit") || fail "no tag before $commit"
echo "$pin $commit $tag"
