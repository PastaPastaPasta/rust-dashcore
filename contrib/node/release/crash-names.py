#!/usr/bin/env python3
"""Names the functions in a crash report of a release build of rdashd.

usage: crash-names.py DEBUG_FILE [LOG]

DEBUG_FILE is rdashd.debug, in its directory from the rdashd-<version>-<platform>-debug.tar.gz of exactly the
release and platform that crashed: a file of another build has other addresses. The report doesn't name the
platform. LOG is debug.log, or the report from it or from stderr, "Posix Signal: ..." and the lines after it;
default: stdin. Prints the reports only, or stops with an error where DEBUG_FILE can't be the right one.

Needs addr2line (binutils), which reads the files of either platform.
"""
import fileinput
import hashlib
import pathlib
import re
import subprocess
import sys

# Without what follows a "+", the commit.
VERSION = re.compile(r"\brdashd version v([^\s+]+)")
FRAME = re.compile(r"^(\s*(\d+)#: \(0x([0-9A-F]+)\) (\S+)\s+- )(.*)$")
# Frame 0 is the handler, 1 the C library's way into it, 2 the instruction that got the signal. The
# others are return addresses: the call is before them.
HANDLER = "rdashd::crash::"
SIGNALLED = 2


def function(debug: pathlib.Path, address: int) -> str:
    command = ["addr2line", "-Cf", "-e", str(debug), hex(address)]
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout.splitlines()[0]


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print(__doc__, file=sys.stderr)
        return 2
    debug = pathlib.Path(sys.argv[1]).resolve()
    release = debug.parent.name
    checksum = hashlib.sha256(debug.read_bytes()).hexdigest()
    print(f"Names from {release}/{debug.name}, sha256 {checksum[:16]}: right only for this very release and platform")
    logged = None
    in_report = fits = False
    with fileinput.input(sys.argv[2:], errors="replace") as log:
        for line in log:
            line = line.rstrip("\n")
            if version := VERSION.search(line):
                logged = version[1]
            if "Posix Signal: " in line:
                in_report, fits = True, False
                print(line)
                continue
            frame = FRAME.match(line)
            in_report = in_report and bool(frame)
            if not in_report:
                continue
            if frame[4] == "rdashd":
                address = int(frame[3], 16) - (int(frame[2]) > SIGNALLED)
                name = function(debug, address)
                if not fits:
                    if logged and release.startswith("rdashd-") and release != f"rdashd-{logged}-debug":
                        sys.exit(f"crash-names.py: the log is of rdashd {logged}, the symbols are of {release}")
                    if int(frame[2]) != 0 or not name.startswith(HANDLER):
                        sys.exit("crash-names.py: the symbols are of another build or platform than this report")
                    fits = True
                line = frame[1] + name
            print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
