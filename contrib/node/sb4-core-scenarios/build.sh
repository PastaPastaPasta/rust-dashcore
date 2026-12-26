#!/usr/bin/env bash
# Build sb4_scenarios: the Core-linked oracle harness for SB4 (dash-chain core),
# designs/SB4-dash-chain.md §15. It links Dash Core's own *unlocalized* server
# libraries plus libtest_util.a (ChainTestingSetup), so every verdict is Core's
# code. It needs Core's CMake build (v24.1 and later).
#
# A fresh run deletes the commit's build tree, `git archive`s the commit into it,
# builds depends, configures with tests enabled, builds dashd and libtest_util.a,
# and records the command Ninja linked dashd with. The harness then links with
# those libraries in place of dashd's objects, with the `--wrap`s of
# wrap-symbols.txt (VerifyChainLock's four-argument overload and
# Chainstate::EnforceBlock) and the interpositions of interpose-symbols.txt
# (Chainstate::ConnectBlock and DisconnectBlock); see check-seam.sh. MANIFEST
# records the commit, configure flags, the harness source and every linked
# archive's and derived object's SHA-256.
#
# usage: build.sh <out-dir> [<Dash Core tag or commit>]
#   The version defaults to the pin of dash-oracle-sys/pins.txt (core-version.sh).
#   DASH_SRC      Dash Core repository (default ~/workspace/dash)
#   SB4_BUILD     build root (default /work/scratch/sb4-core-scenarios/core-build)
#   SB4_SOURCES   depends download directory (default /work/cache/oracle/depends-sources)
#   SB4_REUSE     1: relink against an earlier build tree of the same commit
#   JOBS          parallel jobs (default 8)
set -euo pipefail

out=${1:?usage: build.sh <out-dir> [<Dash Core tag or commit>]}
here=$(cd "$(dirname "$0")" && pwd)
dash_src=${DASH_SRC:-$HOME/workspace/dash}
root=${SB4_BUILD:-/work/scratch/sb4-core-scenarios/core-build}
sources=${SB4_SOURCES:-/work/cache/oracle/depends-sources}
jobs=${JOBS:-8}
reuse=${SB4_REUSE:-0}
depends_flags="NO_QT=1 NO_WALLET=1 NO_ZMQ=1 NO_USDT=1"
cmake_flags="-DCMAKE_BUILD_TYPE=Release -DBUILD_TESTS=ON -DBUILD_GUI=OFF -DBUILD_BENCH=OFF -DBUILD_FUZZ_BINARY=OFF -DENABLE_WALLET=OFF -DWITH_ZMQ=OFF -DWITH_USDT=OFF -DWITH_CCACHE=OFF -DINSTALL_MAN=OFF"
configure_flags="$depends_flags $cmake_flags"
# The seams: one -Wl,--wrap per line of wrap-symbols.txt (check-seam.sh proves
# each); build.sh checks every mangled name demangles to the recorded signature.
wraps=$(grep -v '^#' "$here/wrap-symbols.txt")

log() { echo "[sb4-core-scenarios] ${SECONDS}s $*" >&2; }
read -r pin commit tag < <("$here/core-version.sh" "${@:2:1}") || { log "no Dash Core version"; exit 1; }
git -C "$dash_src" cat-file -e "$commit:CMakeLists.txt" 2> /dev/null ||
  { log "$tag ($commit) has no CMake build; name v24.1 or later"; exit 1; }
mkdir -p "$out" "$root" "$sources"
out=$(cd "$out" && pwd)
root=$(cd "$root" && pwd)
sources=$(cd "$sources" && pwd)
tree=$root/$commit
bld=$tree/build
build_log=$root/build-$commit.log

# The same environment rules as build-oracle.sh: no ccache, fixed locale.
while IFS= read -r var; do unset "$var"; done < <(env | sed -n 's/^\(CCACHE_[A-Z_]*\)=.*/\1/p')
export CCACHE_DISABLE=1 LC_ALL=C TZ=UTC
unset CFLAGS CXXFLAGS CPPFLAGS LDFLAGS MAKEFLAGS RUSTC_WRAPPER CMAKE_GENERATOR

step() { # <name> <command...>: one build step, its output in the build log
  local name=$1
  shift
  "$@" >> "$build_log" 2>&1 || { log "$name failed, see $build_log"; exit 1; }
  log "$name done"
}

if [ "$reuse" = 1 ] && [ -f "$tree/.sb4-link" ]; then
  log "reusing $tree"
  [ "$(cat "$tree/.sb4-configure")" = "$configure_flags" ] || { log "$tree was configured differently"; exit 1; }
  mode=reused
else
  log "fresh clean build of $tag ($commit) in $tree"
  rm -rf "$tree"
  mkdir -p "$tree"
  : > "$build_log"
  git -C "$dash_src" archive --format=tar "$commit" | tar -x -C "$tree"
  host=$("$tree/depends/config.guess")
  # shellcheck disable=SC2086
  step depends flock "$sources/.download.lock" make -C "$tree/depends" -j"$jobs" HOST="$host" $depends_flags \
    SOURCES_PATH="$sources"
  # shellcheck disable=SC2086
  step configure cmake -G Ninja -S "$tree" -B "$bld" --toolchain "$tree/depends/$host/toolchain.cmake" $cmake_flags
  step core cmake --build "$bld" -j"$jobs" --target bitcoind test_util
  echo "$configure_flags" > "$tree/.sb4-configure"
  # dashd's link command, as Ninja ran it
  ninja -C "$bld" -t commands src/dashd | tail -1 > "$tree/.sb4-link"
  grep -q -- ' -o src/dashd ' "$tree/.sb4-link" || { log "no dashd link command from Ninja"; rm "$tree/.sb4-link"; exit 1; }
  mode=fresh
fi

node_lib=$bld/src/libbitcoin_node.a
wrap_flags=
while IFS=$'\t' read -r sym _obj _fn want; do
  [ "$(echo "$sym" | c++filt)" = "$want" ] || { log "$sym does not demangle to $want"; exit 1; }
  wrap_flags="$wrap_flags -Wl,--wrap=$sym"
done <<< "$wraps"
# The interposed definitions (interpose-symbols.txt): copy each defining member
# into $out/derived (not the shared build tree: MANIFEST pins the copy), make the
# symbol weak there with __real_<sym> at its address, link the copy ahead of the
# archives and point the symbol at __wrap_<sym>. Members go in file order.
interposes=$(grep -v '^#' "$here/interpose-symbols.txt")
derived=$out/derived
rm -rf "$derived"
mkdir -p "$derived"
interpose_flags=
interpose_objs=
members=()
declare -A objcopy_args=()
while IFS=$'\t' read -r sym member _callers want; do
  [ "$(echo "$sym" | c++filt)" = "$want" ] || { log "$sym does not demangle to $want"; exit 1; }
  [ "$(ar t "$node_lib" | grep -cxF "$member")" = 1 ] || { log "$member is not unique in libbitcoin_node.a"; exit 1; }
  orig=$derived/orig-$member
  [ -e "$orig" ] || { ar p "$node_lib" "$member" > "$orig"; members+=("$member"); }
  # st_value and section of the one global FUNC definition; the section's name must be unique.
  read -r value ndx < <(readelf -sW "$orig" | awk -v s="$sym" '$8 == s && $4 == "FUNC" && $5 == "GLOBAL" { print $2, $7 }') || true
  [ -n "${value:-}" ] || { log "$member does not define $sym globally"; exit 1; }
  sec=$(readelf -SW "$orig" | sed -n "s/^ *\[ *$ndx\] \([^ ]*\) .*/\1/p")
  [ "$(readelf -SW "$orig" | grep -cE "^ *\[ *[0-9]+\] ${sec//./\\.} ")" = 1 ] || { log "section $sec of $sym is not unique"; exit 1; }
  objcopy_args[$member]+=" --weaken-symbol=$sym --add-symbol=__real_$sym=$sec:0x$value,global,function"
  interpose_flags="$interpose_flags -Wl,--defsym=$sym=__wrap_$sym"
  value=
done <<< "$interposes"
for member in "${members[@]}"; do
  # shellcheck disable=SC2086
  objcopy ${objcopy_args[$member]} "$derived/orig-$member" "$derived/sb4-$member"
  interpose_objs="$interpose_objs $derived/sb4-$member"
done

# The harness is compiled with the language standard, definitions and include
# directories Core compiles test/util/setup_common.cpp with.
core_flags=()
read -ra words < <(ninja -C "$bld" -t commands src/test/util/CMakeFiles/test_util.dir/setup_common.cpp.o | tail -1)
for ((i = 0; i < ${#words[@]}; i++)); do
  case ${words[i]} in
    -D* | -I* | -std=*) core_flags+=("${words[i]}") ;;
    -isystem) core_flags+=(-isystem "${words[++i]}") ;;
  esac
done
[ "${#core_flags[@]}" -gt 0 ] || { log "no compile command for test_util's setup_common.cpp"; exit 1; }
g++ -m64 -O1 "${core_flags[@]}" -I"$tree/src/leveldb/include" -DSB4_CORE_COMMIT="\"$commit\"" \
  -ffile-prefix-map="$tree"=. -ffile-prefix-map="$here"=. -c "$here/harness.cpp" -o "$out/harness.o"
log "harness compiled"

# Replace dashd's own objects with the harness, add libtest_util.a ahead of the
# server libraries, and wrap the seams. The linker lists every file it read.
bin=$out/sb4_scenarios
link_log=$out/link.log
link=$(sed -E -e 's/^: && //' -e 's/ && :$//' -e 's/ -Wl,--dependency-file=[^ ]+//' \
  -e 's/ [^ ]*CMakeFiles\/bitcoind\.dir\/[^ ]*\.o//g' "$tree/.sb4-link")
ours="-o $bin -Wl,--dependency-file=$out/link.d $out/harness.o$interpose_objs src/test/util/libtest_util.a$wrap_flags$interpose_flags"
link=${link/ -o src\/dashd / $ours }
(cd "$bld" && eval "$link") > "$link_log" 2>&1 || { log "link failed, see $link_log"; exit 1; }
log "harness linked"
linked=$(tr -s ' \\' '\n' < "$out/link.d" | grep '\.a$' | (cd "$bld" && xargs realpath) | sort -u) ||
  { log "cannot resolve the archives in $out/link.d"; exit 1; }
archives=
toolchain=
while IFS= read -r lib; do
  case $lib in
    "$tree"/*) archives+=$lib$'\n' ;;
    /usr/lib/*/libgcc.a | /usr/lib/*/libpthread.a | /usr/lib/*/libc_nonshared.a) toolchain+=$lib$'\n' ;;
    *) log "$lib is linked, but is neither Core's nor the toolchain's"; exit 1 ;;
  esac
done <<< "$linked"
[ -n "$archives" ] || { log "no archives found in $out/link.d"; exit 1; }

{
  echo "pin $pin"
  echo "tag $tag"
  echo "commit $commit"
  echo "build $mode"
  echo "configure $configure_flags"
  while IFS=$'\t' read -r sym _; do echo "wrap $sym"; done <<< "$wraps"
  while IFS=$'\t' read -r sym _; do echo "interpose $sym"; done <<< "$interposes"
  for obj in $interpose_objs; do
    echo "object $(sha256sum "$obj" | cut -d' ' -f1) ${obj#"$out"/}"
  done
  echo "source $(sha256sum "$here/harness.cpp" | cut -d' ' -f1) harness.cpp"
  echo "compiler $(g++ --version | head -1)"
  while IFS= read -r lib; do
    echo "archive $(sha256sum "$lib" | cut -d' ' -f1) ${lib#"$tree"/}"
  done <<< "${archives%$'\n'}"
  while IFS= read -r lib; do
    [ -z "$lib" ] || echo "toolchain $(sha256sum "$lib" | cut -d' ' -f1) $lib"
  done <<< "${toolchain%$'\n'}"
  echo "binary $(sha256sum "$bin" | cut -d' ' -f1)"
} > "$out/MANIFEST"
log "$bin ($(awk '$1 == "binary" { print $2 }' "$out/MANIFEST"))"
