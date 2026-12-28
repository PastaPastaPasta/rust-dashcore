#!/usr/bin/env bash
# rl6_core_bench.sh TAG COMMIT OUT: Core's bench_dash of a v24.1 tag, built as its release is (GCC 13.3.0, -O2). A probe,
# never for node/integration.
set -euo pipefail; tag=$1 commit=$2 out=$3; src=$out/dash
[ "$(gcc -dumpfullversion)" = 13.3.0 ] || { echo "gcc $(gcc -dumpfullversion), not the releases' 13.3.0"; exit 1; }
log() { local f=$out/$1; shift; "$@" > "$f" 2>&1 || { tail -60 "$f"; exit 1; }; }
mkdir -p "$out"; log apt.log sudo apt-get update
log apt2.log sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential autotools-dev \
  automake bison cmake curl ca-certificates libtool make patch pkg-config python3 xz-utils bsdmainutils
git clone -q --depth 1 --branch "$tag" https://github.com/dashpay/dash "$src"
[ "$(git -C "$src" rev-parse HEAD)" = "$commit" ] || { echo "$tag is $(git -C "$src" rev-parse HEAD)"; exit 1; }
cd "$src"; host=$(depends/config.guess)
log depends.log make -C depends -j"$(nproc)" NO_QT=1 NO_ZMQ=1 NO_USDT=1
log cmake.log cmake -S . -B build --toolchain "depends/$host/toolchain.cmake" -DBUILD_BENCH=ON -DBUILD_TESTS=OFF -DBUILD_GUI=OFF \
  -DBUILD_DAEMON=OFF -DBUILD_CLI=OFF -DBUILD_CONSENSUS_LIB=OFF -DREDUCE_EXPORTS=ON -DAPPEND_CFLAGS=-O2 -DAPPEND_CXXFLAGS=-O2
log build.log cmake --build build -j"$(nproc)" --target bench_bitcoin
install -m 755 "$(find build -name bench_dash -type f | head -1)" "$out/bench_dash"; sha256sum "$out/bench_dash"
