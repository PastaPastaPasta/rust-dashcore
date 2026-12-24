#!/usr/bin/env bash
# rdashd, rdash-cli and rdash-wallet for x86_64-pc-windows-gnu, the target of Dash Core's own
# Windows release, from Linux with mingw-w64.
#
# Usage: contrib/node/check-windows.sh [--build [CARGO ARGS]]
#   (none)   cargo check of the three binaries and what they are made of.
#   --build  builds and links them; the arguments go to cargo (--release).
#
# Needs: rustup target add x86_64-pc-windows-gnu; apt install g++-mingw-w64-x86-64-posix.
set -euo pipefail

cd "$(dirname "$0")/../.."
target=x86_64-pc-windows-gnu
# RocksDB uses std::thread, which mingw's other thread model lacks, and has more sections than a
# plain object file holds.
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc-posix
export CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++-posix
export CXXFLAGS_x86_64_pc_windows_gnu=-Wa,-mbig-obj
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=$CXX_x86_64_pc_windows_gnu
# No mingw DLLs beside the binaries. cc links the C++ library dynamically whatever the linker is told.
export CXXSTDLIB_STATIC_x86_64_pc_windows_gnu=1
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C link-arg=-static"
packages=(-p rdashd -p rdash-cli -p rdash-wallet)
case "${1:-}" in
    "") cargo check --locked --target "$target" "${packages[@]}" --bins --lib ;;
    --build)
        shift
        cargo build --locked --target "$target" "${packages[@]}" --bins "$@"
        rc=0
        for exe in "${CARGO_TARGET_DIR:-target}/$target"/*/{rdashd,rdash-cli,rdash-wallet}.exe; do
            [ -e "$exe" ] || continue
            dlls="$(x86_64-w64-mingw32-objdump -p "$exe" | sed -n 's/^\s*DLL Name: \(lib.*\)/\1/p')"
            [ -z "$dlls" ] || { echo "error: $exe needs $dlls, which Windows does not have" >&2; rc=1; }
        done
        exit "$rc" ;;
    *) sed -n '2,/^set -euo/p' "$0" | sed '$d' >&2; exit 2 ;;
esac
