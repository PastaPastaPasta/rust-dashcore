#!/usr/bin/env bash
# Build dashd (and dash-cli, dash-wallet, test_dash) from a Dash Core worktree for StateDigest
# recordings (O8 spec §11, §13): the pinned release with the `node/state-digest-*` commit on top.
#
# The worktree must be one of its own: depends/ is built inside it. The binaries aren't
# reproducible (ccache, `git describe` in the version); build-info.txt has the commit, the flags
# and the hashes.
#
# Usage: contrib/node/statedigest/build.sh --src <core worktree> --build <dir> --out <dir>
#   --src DIR       Dash Core worktree, clean
#   --build DIR     CMake build tree (a second run is incremental)
#   --out DIR       where the binaries and build-info.txt go
#   --sources DIR   depends' downloads (default <build>-sources)
#   --jobs N        jobs (default ${CARGO_BUILD_JOBS:-12})
set -euo pipefail

src='' build='' out='' sources='' jobs="${CARGO_BUILD_JOBS:-12}"
while [ $# -gt 0 ]; do
    case "$1" in
        --src) src="$2" ;;
        --build) build="$2" ;;
        --out) out="$2" ;;
        --sources) sources="$2" ;;
        --jobs) jobs="$2" ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift 2
done
[ -n "${src}" ] && [ -n "${build}" ] && [ -n "${out}" ] || { echo "need --src, --build and --out" >&2; exit 2; }
[ -z "$(git -C "${src}" status --porcelain --untracked-files=no)" ] || { echo "${src} is not clean" >&2; exit 1; }
mkdir -p "${build}" "${out}" "${sources:=${build}-sources}"
src="$(realpath "${src}")" build="$(realpath "${build}")" sources="$(realpath "${sources}")"

host="$("${src}/depends/config.guess")"
no="NO_QT=1 NO_ZMQ=1 NO_UPNP=1 NO_NATPMP=1 NO_USDT=1"
# shellcheck disable=SC2086
make -C "${src}/depends" -j"${jobs}" HOST="${host}" ${no} SOURCES_PATH="${sources}"
flags="-O2 -g1"
options="-DCMAKE_BUILD_TYPE=None -DBUILD_BENCH=OFF -DBUILD_FUZZ_BINARY=OFF -DBUILD_UTIL=OFF -DINSTALL_MAN=OFF"
# shellcheck disable=SC2086
cmake -S "${src}" -B "${build}" --toolchain "${src}/depends/${host}/toolchain.cmake" ${options} \
    -DCMAKE_C_FLAGS="${flags}" -DCMAKE_CXX_FLAGS="${flags}"
cmake --build "${build}" -j"${jobs}"

bins=(dashd dash-cli dash-wallet test_dash)
for b in "${bins[@]}"; do
    found="$(find "${build}" -name "$b" -type f -perm -u+x 2>/dev/null | head -1)"
    [ -n "${found}" ] || { echo "no $b in ${build}" >&2; exit 1; }
    cp -f "${found}" "${out}/$b"
done
{
    echo "commit $(git -C "${src}" rev-parse HEAD)"
    echo "branch $(git -C "${src}" rev-parse --abbrev-ref HEAD)"
    echo "describe $(git -C "${src}" describe --abbrev=12)"
    echo "depends_id $(git -C "${src}" rev-parse HEAD:depends)"
    echo "host ${host}"
    echo "flags ${flags}"
    echo "cmake ${options}"
    echo "depends ${no}"
    echo "compiler $(${CXX:-g++} --version | head -1)"
    for b in "${bins[@]}"; do echo "sha256 $(sha256sum "${out}/$b" | cut -d' ' -f1) $b"; done
} > "${out}/build-info.txt"
cat "${out}/build-info.txt"
