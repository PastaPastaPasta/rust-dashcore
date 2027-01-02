#!/usr/bin/env bash
# Builds the release archives of the commit checked out here: one rdashd-<version>-<platform>.tar.gz
# for each platform, beside it the programs' symbols in rdashd-<version>-<platform>-debug.tar.gz, and
# SHA256SUMS over all. The same commit and label give the same bytes in any directory (check-repro.sh).
# It signs nothing.
#
# usage: RELEASE_LABEL=LABEL contrib/node/release/build.sh OUT_DIR [TARGET...]
#   LABEL is release, or rc.<number> for a test release, whose version is then <version>-rc.<number>.
#   rdashd and rdash-wallet name it, and the commit.
#   TARGET is x86_64-unknown-linux-gnu or aarch64-unknown-linux-gnu; default: both.
#
# Needs an x86_64 Linux host with glibc, git, rustup, Python 3.11 or later (venv), binutils (readelf),
# curl, xz and network access. Everything else is pinned: rustc by rust-toolchain.toml, the crates by
# Cargo.lock, by requirements.txt zig, which compiles the other C and C++ code and links, and the libclang
# that bindgen loads, and by gcc.txt the gcc that compiles libsecp256k1. The build sees none of the
# caller's environment, cargo configuration, build caches or uncommitted changes.
set -euo pipefail
export LC_ALL=C

# The oldest glibc the binaries start with. x86_64 has the floor of Core's release builds. For aarch64,
# glibc before 2.34 has start code without a permission to link it into programs that aren't under the LGPL.
declare -A GLIBC=([x86_64-unknown-linux-gnu]=2.31 [aarch64-unknown-linux-gnu]=2.34)

root=$(cd "$(dirname "$0")/../../.." && pwd)
[ $# -ge 1 ] || { sed -n '2,/^$/s/^# \{0,1\}//p' "$0" >&2; exit 2; }
[[ ${RELEASE_LABEL:-} =~ ^(release|rc\.[1-9][0-9]*)$ ]] ||
  { echo "build.sh: RELEASE_LABEL must be release or rc.<number>, not '${RELEASE_LABEL:-}'" >&2; exit 2; }
mkdir -p "$1"
out=$(cd "$1" && pwd)
shift
[ $# -gt 0 ] || set -- x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
[ "$(uname -sm)" = "Linux x86_64" ] || { echo "build.sh: the pinned tools are for x86_64 Linux" >&2; exit 2; }

python3 -c 'import tomllib, venv' || { echo "build.sh: needs Python 3.11 or later with venv" >&2; exit 2; }
for tool in readelf curl xz; do
  command -v "$tool" > /dev/null || { echo "build.sh: needs $tool" >&2; exit 2; }
done

commit=$(git -C "$root" rev-parse HEAD)
epoch=$(git -C "$root" log -1 --format=%ct "$commit")
work=$(mktemp -d "${TMPDIR:-/tmp}/rdashd-release.XXXXXX")
trap 'rm -rf "$work"' EXIT
scripts=$work/src/contrib/node/release
mkdir "$work"/{src,home,cargo,tmp}
git -C "$root" archive "$commit" | tar -x -C "$work/src"

python3 -m venv "$work/tools"
"$work/tools/bin/pip" install --quiet --disable-pip-version-check --no-deps --only-binary :all: \
  --require-hashes -r "$scripts/requirements.txt"
libclang=$(echo "$work"/tools/lib/python3*/site-packages/clang/native)
zig=$(echo "$work"/tools/lib/python3*/site-packages/ziglang)
[ -e "$libclang/libclang.so" ] || { echo "build.sh: no libclang in $libclang" >&2; exit 1; }

mkdir "$work/gcc"
while read -r sum url; do
  [ "$sum" != "#" ] || continue
  curl -sSfL --proto =https --retry 3 --max-time 900 -o "$work/gcc.tar.xz" "$url"
  echo "$sum  $work/gcc.tar.xz" | sha256sum --check --quiet
  tar --no-same-owner -xJf "$work/gcc.tar.xz" -C "$work/gcc" --strip-components=1
done < "$scripts/gcc.txt"

# Writes the C compiler for a target, $work/cc-<target>: gcc for libsecp256k1, whose signature checks take
# 7% (x86_64) and 10% (aarch64) fewer instructions than from clang, with zig's glibc headers; for all
# other code cargo-zigbuild's own, which is zig. The crate would try other headers after an error; the
# build stops instead.
c_compiler() {
  local arch=${1%%-*} glibc=${GLIBC[$1]} include=$zig/lib/libc/include
  local kernel=${arch/x86_64/x86} gcc=$work/gcc/$arch-linux/bin/$arch-linux-gcc
  "$gcc" --version > /dev/null
  cat > "$work/cc-$1" << EOF
#!/bin/sh
[ "\$CARGO_PKG_NAME" = secp256k1-sys ] ||
  exec "\$HOME"/.cache/cargo-zigbuild/*/wrappers/*/zigcc-$1.$glibc-*.sh "\$@"
case " \$* " in *wasm-sysroot*) echo "libsecp256k1 failed to compile" >&2; exit 1 ;; esac
exec "$gcc" --sysroot="$work/gcc" -D__GLIBC_MINOR__=${glibc#2.} \\
  -isystem "$include/$kernel-linux-gnu" -isystem "$include/generic-glibc" \\
  -isystem "$include/$kernel-linux-any" -isystem "$include/any-linux-any" "\$@"
EOF
  chmod +x "$work/cc-$1"
}

# Paths of this run stay out of the binaries: rustc's and the C compiler's `file!` strings. rustc
# names the standard library's sources by their own path where rust-src is installed, else as /rustc/.
tools_path="$work/tools/bin:$(dirname "$(command -v rustup)"):/usr/bin:/bin"
pinned_rustc() { (cd "$work/src" && env -u RUSTUP_TOOLCHAIN PATH="$tools_path" rustc "$@"); }
sysroot=$(pinned_rustc --print sysroot)
objcopy=$sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-objcopy
rustc_commit=$(pinned_rustc -vV | sed -n 's/^commit-hash: //p')
rust_flags="--remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$rustc_commit --remap-path-prefix=$work/src=/rdashd --remap-path-prefix=$work/cargo=/cargo -Cstrip=none"
c_flags="-g0 -ffile-prefix-map=$work=/build"
clean() {
  (cd "$work/src" && env -i \
    PATH="$tools_path" LC_ALL=C TZ=UTC \
    HOME="$work/home" TMPDIR="$work/tmp" CARGO_HOME="$work/cargo" \
    RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" SOURCE_DATE_EPOCH="$epoch" \
    RDASHD_BUILD_COMMIT="$commit" RDASHD_BUILD_LABEL="$RELEASE_LABEL" \
    LIBCLANG_PATH="$libclang" RUSTFLAGS="$rust_flags" CFLAGS="$c_flags" CXXFLAGS="$c_flags" \
    ${CARGO_BUILD_JOBS:+CARGO_BUILD_JOBS="$CARGO_BUILD_JOBS"} "$@")
}

version=$(clean cargo metadata --locked --no-deps --format-version 1 |
  python3 -c 'import json, sys
print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "rdashd"))')
build=$version+release.${commit:0:12}
if [ "$RELEASE_LABEL" != release ]; then
  version=$version-$RELEASE_LABEL
  build=$version+${commit:0:12}
fi

bins=(rdashd rdash-cli rdash-wallet)
archives=()
# Every platform's crates: build scripts run on this machine, whatever the target.
clean cargo fetch --locked
for target in "$@"; do
  clean rustup target add "$target"
  c_compiler "$target"
  clean env "CC_${target//-/_}=$work/cc-$target" \
    cargo zigbuild --profile dist --locked --offline --target "$target.${GLIBC[$target]}" "${bins[@]/#/-p}"

  name=rdashd-$version
  platform=${target/-unknown/}
  dir=$work/$platform/$name
  debug=$work/$platform/$name-debug
  mkdir -p "$dir"/{bin,share/doc} "$debug"
  for bin in "${bins[@]}"; do
    file=$work/src/target/$target/dist/$bin
    # The names only: the line numbers of zig's C++ runtime have paths of this run.
    "$objcopy" --only-keep-debug --strip-debug "$file" "$debug/$bin.debug"
    "$objcopy" --strip-all "$file"
    if grep -qaF -e "$work" -e "$sysroot" "$file" "$debug/$bin.debug"; then
      echo "build.sh: $bin for $platform names a directory of this machine" >&2
      exit 1
    fi
    needs=$(python3 "$scripts/glibc.py" "$file" "${GLIBC[$target]}")
    echo "$platform $bin: $needs"
    install -m 0755 "$file" "$dir/bin/"
  done
  grep -qaF "v$build" "$dir/bin/rdashd" ||
    { echo "build.sh: rdashd for $platform doesn't name its build, v$build" >&2; exit 1; }
  clean cargo metadata --locked --offline --format-version 1 --filter-platform "$target" > "$work/metadata.json"
  python3 "$scripts/sbom.py" "$work/src/Cargo.lock" "$commit" "${bins[@]}" \
    < "$work/metadata.json" > "$dir/share/sbom.cdx.json"
  clean cargo tree --locked --offline --target "$target" -e normal,no-proc-macro --prefix none -f '{p}' \
    "${bins[@]/#/-p}" > "$work/linked.txt"
  python3 "$scripts/licenses.py" "$work/src" "$commit" "$work/metadata.json" "$work/linked.txt" \
    "$work/src/target/$target/dist/build" "$zig" "$sysroot/share/doc/rust" "$dir/share/licenses"
  install -m 0644 "$work/src/LICENSE" "$dir/"
  install -m 0644 "$scripts/rdashd.service" "$scripts/org.dash.rdashd.plist" "$dir/share/"
  install -m 0644 "$work/src/dash-coreimport/scripts/source-report.py" "$dir/share/"
  install -m 0644 "$work/src/rdashd/README.md" "$dir/share/"
  install -m 0644 "$work"/src/rdashd/doc/*.md "$dir/share/doc/"
  sed -i "s/<version>-x86_64-linux-gnu/$version-$platform/g; s/<version>/$version/g" "$dir"/share/doc/*.md
  for part in "" -debug; do
    tar --sort=name --format=ustar --owner=0 --group=0 --numeric-owner --mtime="@$epoch" \
      --mode=u+rwX,go+rX,go-w -C "$work/$platform" -cf - "$name$part" | gzip -9n > "$out/$name-$platform$part.tar.gz"
    archives+=("$name-$platform$part.tar.gz")
  done
done
(cd "$out" && sha256sum "${archives[@]}" > SHA256SUMS)
echo "$out: commit $commit, v$build"
cat "$out/SHA256SUMS"
