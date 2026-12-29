#!/usr/bin/env bash
# rl6_sigs.sh OUT: this head's bls_core and onecheck, compiled as the release archive is, into OUT. A probe, never for
# node/integration.
set -euo pipefail; mkdir -p "$1"; D=$(cd "$1" && pwd); cd "$(dirname "$0")/.."
export CARGO_INCREMENTAL=0; pins=contrib/node/release/requirements.txt gcctxt=contrib/node/release/gcc.txt; tools=$D/tools
python3 -m venv "$tools"
"$tools/bin/pip" install --quiet --disable-pip-version-check --no-deps --only-binary :all: --require-hashes -r $pins
export PATH=$tools/bin:$PATH CFLAGS=-g0 CXXFLAGS=-g0
LIBCLANG_PATH=$(echo "$tools"/lib/python3*/site-packages/clang/native); export LIBCLANG_PATH
# shellcheck disable=SC2034 # c_compiler reads it
zig=$(echo "$tools"/lib/python3*/site-packages/ziglang); work=$D/work; mkdir -p "$work/home" "$work/gcc"
read -r sum url < <(grep -E '^[0-9a-f]{64} .*-x86_64-linux\.tar\.xz$' $gcctxt)
curl -sSfL --proto =https --retry 3 --max-time 900 -o "$D/gcc.tar.xz" "$url"
echo "$sum  $D/gcc.tar.xz" | sha256sum --check --quiet
tar --no-same-owner -xJf "$D/gcc.tar.xz" -C "$work/gcc" --strip-components=1
# shellcheck disable=SC1090 # build.sh's table of glibc versions and its function
source <(sed -n -e '/^declare -A GLIBC=/p' -e '/^c_compiler() {/,/^}/p' contrib/node/release/build.sh)
c_compiler x86_64-unknown-linux-gnu
export CC_x86_64_unknown_linux_gnu=$work/cc-x86_64-unknown-linux-gnu RUSTC_WRAPPER=
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup} HOME=$work/home
exe() {
  cargo zigbuild --target "x86_64-unknown-linux-gnu.${GLIBC[x86_64-unknown-linux-gnu]}" --profile "${PROFILE:-release}" --locked "$@" --message-format=json |
    jq -r 'select(.executable != null) | .target.name + " " + .executable'
}
{ exe -p dash-evo --bench bls_core; exe -p dash-consensus --example onecheck; } > "$D/built"
for b in bls_core onecheck; do
  cp "$(sed -n "s/^$b //p" "$D/built")" "$D/$b"
  readelf -p .comment "$D/$b" | grep -q 'GCC: (GNU)' || { echo "no gcc code in $b"; exit 1; }
done
echo "zig $(python3 -m ziglang version), libsecp256k1 by gcc $("$work/gcc/x86_64-linux/bin/x86_64-linux-gcc" -dumpfullversion)"
