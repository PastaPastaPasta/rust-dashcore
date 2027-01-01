#!/usr/bin/env python3
"""Tests of release/crash-names.py with symbols made by as and ld. Run: python3 -I -B contrib/node/test-crash-names.py"""
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / "release" / "crash-names.py"
# rdashd::crash::handle and rdashd::run, 16 bytes each
HANDLE, RUN = "_ZN6rdashd5crash6handleEv", "_ZN6rdashd3runEv"
START = "2026-12-29T07:39:24Z rdashd version v1.2.3 (release build)\n"
REPORT = """2026-12-29T07:39:32Z Posix Signal: Segmentation fault
   0#: (0x00001008) rdashd    - ???
   1#: (0x00045D10) libc.so.6 - ???
   2#: (0x00134C4D) libc.so.6 - syscall
   3#: (0x00001020) rdashd    - ???
"""


def setUpModule():
    if missing := [tool for tool in ("as", "ld", "addr2line") if not shutil.which(tool)]:
        raise RuntimeError(f"needs binutils: {', '.join(missing)} not found")


class CrashNames(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = pathlib.Path(tmp.name)

    def symbols(self, release, *functions):
        directory = self.tmp / release
        directory.mkdir()
        code = "".join(f".globl {f}\n.type {f}, @function\n{f}: .skip 16\n.size {f}, 16\n" for f in functions)
        subprocess.run(["as", "-o", directory / "o"], input=code, text=True, check=True)
        subprocess.run(["ld", "-e", "0", "-Ttext=0x1000", "-o", directory / "rdashd.debug", directory / "o"], check=True)
        return directory / "rdashd.debug"

    def names(self, debug, log):
        command = [sys.executable, "-I", SCRIPT, debug]
        return subprocess.run(command, check=False, input=log, capture_output=True, text=True)

    def test_the_right_symbols_name_every_frame_of_rdashd(self):
        debug = self.symbols("rdashd-1.2.3-debug", HANDLE, RUN)
        for before in ["", START, "2026-12-28T00:00:00Z rdashd version v1.2.2 (release build)\n" + START]:
            out = self.names(debug, before + REPORT + "2026-12-29T07:40:00Z the next start\n")
            self.assertEqual((out.returncode, out.stderr), (0, ""))
            first, *report = out.stdout.splitlines()
            self.assertRegex(first, r"^Names from rdashd-1\.2\.3-debug/rdashd\.debug, sha256 [0-9a-f]{16}: ")
            want = REPORT.replace("(0x00001008) rdashd    - ???", "(0x00001008) rdashd    - rdashd::crash::handle()")
            # A return address right behind the end of the function that made the call.
            want = want.replace("(0x00001020) rdashd    - ???", "(0x00001020) rdashd    - rdashd::run()")
            self.assertEqual(report, want.splitlines())

    def test_the_commit_after_the_version_is_no_part_of_it(self):
        for release, version in [("1.2.3", "1.2.3+release.24add55cc8f2"), ("1.2.3-rc.2", "1.2.3-rc.2+24add55cc8f2")]:
            debug = self.symbols(f"rdashd-{release}-debug", HANDLE, RUN)
            self.assertEqual(self.names(debug, START.replace("1.2.3", version) + REPORT).returncode, 0)
        self.refused(debug, START + REPORT, "the log is of rdashd 1.2.3, the symbols are of rdashd-1.2.3-rc.2-debug")

    def refused(self, debug, log, why):
        out = self.names(debug, log)
        self.assertEqual(out.returncode, 1)
        self.assertIn(why, out.stderr)
        self.assertNotIn("rdashd::", out.stdout)

    def test_another_version_is_refused(self):
        debug = self.symbols("rdashd-1.2.4-debug", HANDLE, RUN)
        self.refused(debug, START + REPORT, "the log is of rdashd 1.2.3, the symbols are of rdashd-1.2.4-debug")

    def test_another_build_is_refused_without_a_start_line(self):
        debug = self.symbols("rdashd-1.2.3-debug", RUN, HANDLE)
        self.refused(debug, REPORT, "of another build or platform")

    def test_a_report_without_its_first_frame_is_refused(self):
        debug = self.symbols("rdashd-1.2.3-debug", HANDLE, RUN)
        cut = "".join(line for line in REPORT.splitlines(True) if " 0#" not in line)
        self.refused(debug, cut, "of another build or platform")


if __name__ == "__main__":
    unittest.main()
