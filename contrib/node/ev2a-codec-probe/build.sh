#!/usr/bin/env bash
# Build ev2a_codec_probe: Dash Core's masternode-list codecs as a line oracle for dash-dml's codec
# vectors (designs/EV2-dml.md §2.9, §6.2). It compiles probe.cpp against the Core build tree that
# contrib/node/sb4-core-scenarios/build.sh made of the oracle pin (dash-oracle-sys/pins.txt), or of
# the tag or commit named, and links it the way that tree linked dashd. The build tree is only read:
# objects and the binary go to <out-dir>.
#
# usage: build.sh <core-build-tree> <out-dir> [<Dash Core tag or commit>]     (DASH_SRC: see core-version.sh)
set -euo pipefail

usage="usage: build.sh <core-build-tree> <out-dir> [<Dash Core tag or commit>]"
tree=$(cd "${1:?$usage}" && pwd)
out=${2:?$usage}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
log() { echo "[ev2a-codec-probe] $*" >&2; }

read -r pin commit tag < <("$here/../sb4-core-scenarios/core-version.sh" "${@:3:1}") || { log "no Dash Core version"; exit 1; }
[ "$(basename "$tree")" = "$commit" ] || { log "$tree is not a tree of $tag ($commit)"; exit 1; }
[ -s "$tree/.sb4-link" ] || { log "$tree has no recorded dashd link line (.sb4-link)"; exit 1; }
bld=$tree/build

while IFS= read -r var; do unset "$var"; done < <(env | sed -n 's/^\(CCACHE_[A-Z_]*\)=.*/\1/p')
export LC_ALL=C TZ=UTC
unset CFLAGS CXXFLAGS CPPFLAGS LDFLAGS MAKEFLAGS

# The language standard, definitions and include directories Core compiles its test setup with.
flags=()
read -ra words < <(ninja -C "$bld" -t commands src/test/util/CMakeFiles/test_util.dir/setup_common.cpp.o | tail -1)
for ((i = 0; i < ${#words[@]}; i++)); do
  case ${words[i]} in
    -D* | -I* | -std=*) flags+=("${words[i]}") ;;
    -isystem) flags+=(-isystem "${words[++i]}") ;;
  esac
done
(cd "$bld" && g++ -O1 "${flags[@]}" -ffile-prefix-map="$tree"=. -ffile-prefix-map="$here"=. -c "$here/probe.cpp" -o "$out/probe.o")
# dashd's link line with the probe's object in place of dashd's, writing to <out-dir>.
link=$(sed -E -e 's/^: && //' -e 's/ && :$//' -e 's/ -Wl,--dependency-file=[^ ]+//' \
  -e 's/ [^ ]*CMakeFiles\/bitcoind\.dir\/[^ ]*\.o//g' "$tree/.sb4-link")
link=${link/ -o src\/dashd / -o $out/ev2a_codec_probe $out/probe.o }
(cd "$bld" && eval "$link") > "$out/link.log" 2>&1 || { log "link failed, see $out/link.log"; exit 1; }
{
  echo "pin $pin"
  echo "commit $commit"
  echo "tag $tag"
  echo "source $(sha256sum "$here/probe.cpp" | cut -d' ' -f1) probe.cpp"
  echo "compiler $(g++ --version | head -1)"
  for lib in libbitcoin_node.a libbitcoin_common.a util/libbitcoin_util.a libbitcoin_consensus.a; do
    echo "archive $(sha256sum "$bld/src/$lib" | cut -d' ' -f1) build/src/$lib"
  done
  echo "binary $(sha256sum "$out/ev2a_codec_probe" | cut -d' ' -f1)"
} > "$out/MANIFEST"
log "$out/ev2a_codec_probe"
