#!/usr/bin/env python3
"""licenses.py SOURCE COMMIT METADATA TREE BUILD ZIG RUST_DOC OUT: writes the third-party licenses of a
release archive into the directory OUT.

METADATA is `cargo metadata`'s output and TREE that of `cargo tree --prefix none -f '{p}'` for the
crates linked into the binaries. BUILD is the directory of the build scripts' output, ZIG the ziglang
package's and RUST_DOC the toolchain's share/doc/rust. THIRD-PARTY.txt names every crate and every C or
C++ library with its license, its source and the texts it comes with. Errors are a crate whose texts
don't grant its license, and a library that a build script links and NATIVE doesn't name for that
version of the crate."""

import json
import re
import shutil
import sys
from pathlib import Path

NAMES = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
KEPT = Path(__file__).resolve().parent / "licenses"

# A phrase of each license's grant. A crate's texts must have those its license expression asks for.
GRANTS = {
    "Apache-2.0": "grant of copyright license",
    "BSD-2-Clause": "redistribution and use in source and binary forms",
    "BSD-3-Clause": "redistribution and use in source and binary forms",
    "CC0-1.0": "cc0 1.0 universal",
    "MIT": "permission is hereby granted, free of charge",
    "MPL-2.0+": "mozilla public license version 2.0",
    "Unicode-3.0": "unicode license v3",
    "Unlicense": "this is free and unencumbered software",
    "Zlib": "this software is provided 'as-is'",
}

# The libraries each crate's build script links, and the C, C++ and assembly code in them with its
# texts, in the crate or in KEPT. For a new version, look at what it compiles before changing it here.
NATIVE = {
    "blake3 1.8.7": (
        {"static=blake3_avx512_assembly", "static=blake3_sse2_sse41_avx2_assembly", "static=blake3_neon"},
        [("BLAKE3's C and assembly code", "CC0-1.0 OR Apache-2.0", ["LICENSE_CC0", "LICENSE_A2"])],
    ),
    "blst 0.3.17": ({"static=blst"}, [("blst", "Apache-2.0", [KEPT / "Apache-2.0.txt"])]),
    "librocksdb-sys 0.19.0+11.8.1": (
        {"static=rocksdb", "stdc++"},
        [
            ("RocksDB", "Apache-2.0 AND BSD-3-Clause", ["rocksdb/LICENSE.Apache", "rocksdb/LICENSE.leveldb"]),
            ("xxHash, in RocksDB", "BSD-2-Clause", [KEPT / "xxHash.txt"]),
        ],
    ),
    "libsqlite3-sys 0.39.1": ({"static=sqlite3"}, [("SQLite", "public domain", [])]),
    "lz4-sys 1.11.1+lz4-1.10.0": ({"static=lz4"}, [("LZ4", "BSD-2-Clause", ["liblz4/lib/LICENSE"])]),
    "secp256k1-sys 0.14.1": (
        {"static=secp256k1"},
        [("libsecp256k1", "MIT", ["depend/secp256k1/COPYING"])],
    ),
    "zstd-sys 2.1.2+zstd.1.5.7": ({"static=zstd"}, [("Zstandard", "BSD-3-Clause", ["zstd/LICENSE"])]),
}
# Other people's work in a crate whose own license doesn't say so.
PORTED = ("code ported from Bitcoin Core and Dash Core", "MIT", "rdashd/LICENSE")
INSIDE = {
    "dash-spv": PORTED,
    "dash-statedigest": PORTED,
    "dashcore": PORTED,
    "key-wallet": PORTED,
    "unicode-normalization": ("Unicode's normalization data", "Unicode-3.0", KEPT / "Unicode-3.0.txt"),
}
# What the toolchains link into every Linux binary; another platform has others.
RUNTIME = [
    ("LLVM libc++", "Apache-2.0 WITH LLVM-exception", ["lib/libcxx/LICENSE.TXT"]),
    ("LLVM libc++abi", "Apache-2.0 WITH LLVM-exception", ["lib/libcxxabi/LICENSE.TXT"]),
    ("LLVM libunwind", "Apache-2.0 WITH LLVM-exception", ["lib/libunwind/LICENSE.TXT"]),
    ("Zig's compiler runtime", "MIT", ["LICENSE"]),
    (
        "glibc's start files",
        "LGPL-2.1-or-later with unlimited permission to distribute programs linked with them",
        [KEPT / "glibc-start-files.txt", "lib/libc/glibc/LICENSES"],
    ),
]
RUST = "rust-standard-library.html"
LINKS = re.compile(r"^cargo::?rustc-link-lib=(\S+)", re.MULTILINE)
RULE = "=" * 100


def fail(what):
    sys.exit(f"licenses.py: {what}")


def licenses_in(directory):
    return sorted(f for f in directory.iterdir() if f.is_file() and NAMES.match(f.name))


def words(text):
    return " ".join(text.split())


def grants(license_, paths):
    """Whether the texts have what the license expression asks for."""
    text = words(" ".join(path.read_text(encoding="utf-8", errors="replace") for path in paths)).lower()
    terms = re.sub(r"(\S+) WITH [\w.-]+", r"\1", license_)
    known = {"AND": "and", "OR": "or"}
    return eval(re.sub(r"[\w.+-]+", lambda t: known.get(t[0]) or str(GRANTS.get(t[0], "\0") in text), terms))


def crate_texts(package, license_, native, source):
    """The texts in the crate's package, else those of its repository, else the ones kept here."""
    directory = Path(package["manifest_path"]).parent
    found = licenses_in(directory)
    origin = package["source"] or ""
    if not found and origin.startswith("git+"):
        root = next(d for d in directory.parents if (d / ".cargo-ok").exists())
        found = licenses_in(root)
    if not found:
        found = [directory / text for _, _, texts in native for text in texts]
    if not found and license_ == "CC0-1.0" or not origin and "CC0-1.0" in license_:
        found.append(source / "LICENSE")
    if not found and not origin:
        found = [source / "rdashd/LICENSE"]
    if not grants(license_, found):
        fail(f"the texts of {package['name']} {package['version']} don't grant {license_}: {found}")
    return found


def libraries(build):
    """What the build scripts link, by the crate's name."""
    found = {}
    for output in Path(build).glob("*/output"):
        crate = output.parent.name.rpartition("-")[0]
        found.setdefault(crate, set()).update(LINKS.findall(output.read_text(errors="replace")))
    return {crate: libs for crate, libs in found.items() if libs}


def origin_of(package, source, commit):
    origin = package["source"]
    if origin is None:
        path = Path(package["manifest_path"]).parent.relative_to(source.resolve())
        return f"https://github.com/dashpay/rust-dashcore/tree/{commit}/{path}"
    if origin.startswith("git+"):
        url, _, revision = origin.removeprefix("git+").partition("#")
        return f"{url.partition('?')[0]} at {revision}"
    return f"https://crates.io/crates/{package['name']}/{package['version']}"


def main():
    source, commit, metadata, tree, build, zig, rust_doc, out = sys.argv[1:]
    source, zig, out = Path(source), Path(zig), Path(out)
    packages = {}
    for package in json.loads(Path(metadata).read_text())["packages"]:
        packages.setdefault((package["name"], package["version"]), []).append(package)
    linked = {tuple(line.split()[:2]) for line in Path(tree).read_text().splitlines() if line.strip()}

    texts, numbers = [], {}

    def number(path):
        text = path.read_text(encoding="utf-8", errors="replace").strip("\n")
        key = words(text) or fail(f"{path} is empty")
        if key not in numbers:
            texts.append(text)
            numbers[key] = len(texts)
        return numbers[key]

    entries = []

    def add(name, license_, where, paths):
        refs = sorted({number(path) for path in paths})
        entries.append((name, license_, where, "".join(f"[{n}]" for n in refs) or "none needed"))

    built = libraries(build)
    for name, version in sorted(linked):
        version = version.removeprefix("v")
        crate = f"{name} {version}"
        same = packages.get((name, version), [])
        if len(same) != 1:
            fail(f"{len(same)} packages are {crate}")
        package = same[0]
        license_ = (package["license"] or fail(f"{crate} names no license")).replace("/", " OR ")
        known, native = NATIVE.get(crate, (set(), []))
        links = built.pop(name, set())
        if not links <= known or bool(links) != bool(known):
            fail(f"{crate} links {sorted(links)}, NATIVE has {sorted(known)} for it")
        add(
            crate,
            license_,
            origin_of(package, source, commit),
            crate_texts(package, license_, native, source),
        )
        directory = Path(package["manifest_path"]).parent
        for library, library_license, paths in native:
            add(f"  {library}", library_license, f"compiled by {crate}", [directory / path for path in paths])
        if name in INSIDE:
            part, part_license, path = INSIDE[name]
            add(f"  {part}", part_license, f"in {crate}", [source / path])
    if built:
        fail(f"build scripts of crates that aren't linked link libraries: {built}")
    named = {name for name, _ in linked}
    unused = {crate for crate in [*NATIVE, *INSIDE] if crate.split()[0] not in named}
    if unused:
        fail(f"no longer linked, take out of the tables: {', '.join(sorted(unused))}")
    version = next(zig.parent.glob("ziglang-*.dist-info")).name.split("-")[1].removesuffix(".dist")
    for library, license_, paths in RUNTIME:
        add(library, license_, f"https://ziglang.org/download/{version}", [zig / path for path in paths])

    page = Path(rust_doc) / "COPYRIGHT-library.html"
    if "The Rust Standard Library" not in page.read_text(encoding="utf-8"):
        fail(f"{page} isn't the standard library's page")
    out.mkdir(parents=True)
    shutil.copyfile(page, out / RUST)
    with open(out / "THIRD-PARTY.txt", "w", encoding="utf-8") as file:
        print(
            "The software in the binaries of this archive, with its licenses. The numbers are those of the\n"
            "license texts below. The source of every crate, those under the MPL-2.0 included, is at the\n"
            f"address given with it. The Rust standard library's licenses are in {RUST}.\n",
            file=file,
        )
        for name, license_, where, refs in entries:
            print(f"{name}\n    {license_}; {refs}\n    {where}", file=file)
        for n, text in enumerate(texts, 1):
            print(f"\n{RULE}\n[{n}]\n{RULE}\n{text}", file=file)
    print(f"licenses: {len(entries)} components, {len(texts)} texts")


main()
