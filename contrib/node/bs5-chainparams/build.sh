#!/usr/bin/env bash
# Build chainparams_dump for one oracle pin from a controlled clean Core build.
#
# The commit comes from dash-oracle-sys/pins.txt, never from a working tree.
# By default every run is a fresh clean build: the script deletes the pin's
# build tree, `git archive`s the commit into it, verifies every tracked file
# against the commit's blobs, builds depends (with no cache from an earlier
# run) and dash-tx, and verifies the tracked files again.
# Then it writes the tree's anchor, .bs5-anchor: the sha256 of every file and
# the target of every symlink in the tree. It compiles chainparams_dump.cpp
# against that tree with the pin and commit compiled in. MANIFEST-<pin> records
# the commit, its tree, the sha256 of the dump source, of the anchor, of every
# linked archive and of the binary, and whether the build was fresh. run.py
# accepts a dump only if the binary and its embedded provenance agree with that
# MANIFEST and with pins.txt, and only from a fresh build unless it is told
# otherwise.
#
# BS5_REUSE=1 reuses an earlier build tree instead, for development only. The
# tree must still equal the commit, and every one of its files must equal the
# anchor its own clean build wrote; anything else is refused (an archive
# rebuilt from changed source that was then restored, BS5 review r2). Without
# an anchor it does a fresh build.
#
# usage: build.sh <pin> <out-dir>        (pin: a row of pins.txt)
#   The pin must be v24.1 or later: earlier releases have no CMake build, and
#   Consensus::Params has no V24Height there.
#   DASH_SRC     Dash Core repository (default ~/workspace/dash)
#   BS5_BUILD    build root (default /work/scratch/bs5/core-build)
#   BS5_SOURCES  depends download directory (default /work/cache/oracle/depends-sources)
#   BS5_REUSE    1: reuse the anchored build tree (default: a fresh build)
#   JOBS         parallel jobs (default 12)
set -euo pipefail

pin=${1:?usage: build.sh <pin> <out-dir>}
out=${2:?usage: build.sh <pin> <out-dir>}
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
pins_file=$repo/dash-oracle-sys/pins.txt
dash_src=${DASH_SRC:-$HOME/workspace/dash}
root=${BS5_BUILD:-/work/scratch/bs5/core-build}
sources=${BS5_SOURCES:-/work/cache/oracle/depends-sources}
jobs=${JOBS:-12}
reuse=${BS5_REUSE:-0}

log() { echo "[bs5-build] $*" >&2; }
commit=$(awk -v p="$pin" '!/^#/ && $1 == p { print $2 }' "$pins_file")
[ -n "$commit" ] || { log "pin $pin is not in $pins_file"; exit 1; }
git -C "$dash_src" cat-file -e "$commit^{commit}" || { log "$commit not in $dash_src"; exit 1; }
tree_id=$(git -C "$dash_src" rev-parse "$commit^{tree}")
build=$root/$commit
mkdir -p "$out"
out=$(cd "$out" && pwd)

# Every tracked file of the commit must be present with the commit's blob id
# (the pins have only regular files: modes 100644 and 100755). A file with the
# export-subst attribute (src/clientversion.cpp) must instead equal what
# `git archive` makes of it.
verify_tree() {
  local paths want got f
  paths=$(mktemp /dev/shm/bs5-tree.XXXXXX)
  git -C "$dash_src" ls-tree -r "$commit" | awk -F'\t' '{ split($1, m, " "); print $2 "\t" m[3] }' |
    LC_ALL=C sort > "$paths.want"
  cut -f1 "$paths.want" > "$paths"
  git -C "$dash_src" check-attr --source="$commit" --stdin export-subst < "$paths" |
    awk -F': ' '$3 == "set" { print $1 }' > "$paths.subst"
  while IFS= read -r f; do
    sha=$(git -C "$dash_src" archive --format=tar "$commit" -- "$f" | tar -xO "$f" | git hash-object --stdin)
    awk -F'\t' -v f="$f" -v s="$sha" 'BEGIN { OFS = "\t" } $1 == f { $2 = s } { print }' \
      "$paths.want" > "$paths.tmp" && mv "$paths.tmp" "$paths.want"
  done < "$paths.subst"
  want=$(cat "$paths.want")
  got=$(cd "$build" && git hash-object --no-filters --stdin-paths < "$paths" | paste "$paths" -)
  rm -f "$paths" "$paths.want" "$paths.subst"
  if [ "$want" != "$got" ]; then
    log "$pin: $build differs from $commit:"
    diff <(echo "$want") <(echo "$got") | head -20 >&2
    return 1
  fi
}

# Every file of the build tree with its sha256, and every symlink with its
# target, sorted: the anchor's content.
tree_digest() {
  (
    cd "$build"
    find . -path ./.bs5-anchor -prune -o -type f -print0 | xargs -0 -r -P "$jobs" -n 512 sha256sum |
      LC_ALL=C sort -k2
    find . -type l -printf 'link %p -> %l\n' | LC_ALL=C sort
  )
}

# The same environment rules as build-oracle.sh: no ccache, fixed locale.
while IFS= read -r var; do unset "$var"; done < <(env | sed -n 's/^\(CCACHE_[A-Z_]*\)=.*/\1/p')
export CCACHE_DISABLE=1 LC_ALL=C TZ=UTC
unset CFLAGS CXXFLAGS CPPFLAGS LDFLAGS MAKEFLAGS CMAKE_GENERATOR

if [ "$reuse" = 1 ] && [ -f "$build/.bs5-anchor" ]; then
  log "$pin: reusing $build (BS5_REUSE=1); checking it against its anchor"
  verify_tree
  if ! tree_digest | cmp -s - "$build/.bs5-anchor"; then
    log "$pin: $build differs from the anchor its clean build wrote:"
    diff "$build/.bs5-anchor" <(tree_digest) | head -20 >&2
    exit 1
  fi
  mode=reused
else
  log "$pin: fresh clean build of $commit in $build"
  rm -rf "$build"
  mkdir -p "$build"
  git -C "$dash_src" archive --format=tar "$commit" | tar -x -C "$build"
  verify_tree
  host=$("$build/depends/config.guess")
  # `&&` throughout: `set -e` has no effect in a list that `||` follows.
  (
    cd "$build" &&
      # depends' own cache (depends/built) starts empty in the fresh tree
      flock "$sources/.download.lock" make -C depends -j"$jobs" HOST="$host" NO_QT=1 NO_WALLET=1 NO_ZMQ=1 NO_USDT=1 \
        SOURCES_PATH="$sources" &&
      cmake -G Ninja -S . -B build --toolchain "$build/depends/$host/toolchain.cmake" -DCMAKE_BUILD_TYPE=Release \
        -DBUILD_TX=ON -DBUILD_TESTS=OFF -DBUILD_GUI=OFF -DBUILD_BENCH=OFF -DBUILD_FUZZ_BINARY=OFF -DENABLE_WALLET=OFF \
        -DWITH_ZMQ=OFF -DWITH_USDT=OFF -DWITH_CCACHE=OFF -DINSTALL_MAN=OFF &&
      cmake --build build -j"$jobs" --target bitcoin-tx &&
      # How Ninja compiled and linked dash-tx, for the dump below.
      ninja -C build -t commands src/CMakeFiles/bitcoin-tx.dir/bitcoin-tx.cpp.o | tail -1 > .bs5-compile &&
      ninja -C build -t commands src/dash-tx | tail -1 > .bs5-link
  ) > "$root/build-$pin.log" 2>&1 || { log "$pin: build failed, see $root/build-$pin.log"; exit 1; }
  verify_tree
  tree_digest > "$build/.bs5-anchor"
  chmod a-w "$build/.bs5-anchor"
  mode=fresh
fi

# The dump is compiled with dash-tx's language standard, definitions and include
# directories, and linked with its libraries.
flags=()
read -ra words < "$build/.bs5-compile"
for ((i = 0; i < ${#words[@]}; i++)); do
  case ${words[i]} in
    -D* | -I* | -std=*) flags+=("${words[i]}") ;;
    -isystem) flags+=(-isystem "${words[++i]}") ;;
  esac
done
bin=$out/chainparams_dump_$pin
g++ -O2 "${flags[@]}" -I"$build/src/univalue/include" -DBS5_PIN="\"$pin\"" -DBS5_COMMIT="\"$commit\"" \
  -c "$here/chainparams_dump.cpp" -o "$bin.o"
link=$(sed -E -e 's/^: && //' -e 's/ && :$//' -e 's/ -Wl,--dependency-file=[^ ]+//' \
  -e 's/ [^ ]*CMakeFiles\/bitcoin-tx\.dir\/[^ ]*\.o//g' "$build/.bs5-link")
[[ $link == *' -o src/dash-tx '* ]] || { log "$pin: no link command of dash-tx in $build/.bs5-link"; exit 1; }
link=${link/ -o src\/dash-tx / -o $bin -Wl,--dependency-file=$bin.d $bin.o }
(cd "$build/build" && eval "$link")
libs=$(tr -s ' \\' '\n' < "$bin.d" | grep '\.a$' | (cd "$build/build" && xargs realpath) | grep "^$build/" | sort -u)
rm -f "$bin.o" "$bin.d"

{
  echo "pin $pin"
  echo "commit $commit"
  echo "tree $tree_id"
  echo "build $mode"
  echo "anchor $(sha256sum "$build/.bs5-anchor" | cut -d' ' -f1)"
  echo "source $(sha256sum "$here/chainparams_dump.cpp" | cut -d' ' -f1) chainparams_dump.cpp"
  echo "compiler $(g++ --version | head -1)"
  for lib in $libs; do echo "archive $(sha256sum "$lib" | cut -d' ' -f1) ${lib#"$build"/}"; done
  echo "binary $(sha256sum "$bin" | cut -d' ' -f1)"
} > "$out/MANIFEST-$pin"
log "$pin: $bin ($(awk '$1 == "binary" { print $2 }' "$out/MANIFEST-$pin"))"
