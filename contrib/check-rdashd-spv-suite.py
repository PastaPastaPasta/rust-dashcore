#!/usr/bin/env python3
"""Verify that a `SPV_IMPL=rdashd cargo test -p dash-spv --test dashd_sync -- --show-output`
run actually exercised every suite test against rdashd or logged it as out."""

import os
import re
import sys
from pathlib import Path

TEST_OK = re.compile(r"^test (tests_\S+) \.\.\. ok$")
IN_LINE = re.compile(r"^\[rdashd-in\] (\S+)$")
OUT_LINE = re.compile(r"^\[rdashd-out\] (\S+): ")
RATCHET_LINE = re.compile(r"^rdashd -spv suite: (\d+) out$")


def base_name(full: str) -> str:
    parts = full.split("::")
    return "::".join(parts[:2]) if len(parts) >= 2 else full


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <cargo-test-output>", file=sys.stderr)
        return 2

    if "SKIP_DASHD_TESTS" in os.environ:
        print("FAIL: SKIP_DASHD_TESTS is set", file=sys.stderr)
        return 1

    lines = Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace").splitlines()
    suite_cases: set[str] = set()
    in_cases: set[str] = set()
    out_cases: set[str] = set()
    ratchet_out: int | None = None

    for line in lines:
        if m := TEST_OK.match(line):
            suite_cases.add(m.group(1))
        elif m := IN_LINE.match(line):
            in_cases.add(m.group(1))
        elif m := OUT_LINE.match(line):
            out_cases.add(m.group(1))
        elif m := RATCHET_LINE.match(line):
            ratchet_out = int(m.group(1))

    errors: list[str] = []
    if ratchet_out is None:
        errors.append("missing `rdashd -spv suite: N out` line from ratchet test")
    if not suite_cases:
        errors.append("no `test tests_* ... ok` lines found")
    if not in_cases:
        errors.append("no `[rdashd-in]` lines found (was SPV_IMPL=rdashd set?)")

    both = sorted(in_cases & out_cases)
    if both:
        errors.append(f"tests reported as both in and out: {both}")

    uncovered = sorted(suite_cases - in_cases - out_cases)
    if uncovered:
        errors.append(
            f"{len(uncovered)} suite test(s) neither spawned rdashd nor logged [rdashd-out]: {uncovered}"
        )

    distinct_in = {base_name(t) for t in in_cases}
    distinct_out = {base_name(t) for t in out_cases}
    if ratchet_out is not None and len(distinct_out) != ratchet_out:
        errors.append(
            f"distinct [rdashd-out] tests ({len(distinct_out)}) != ratchet ({ratchet_out})"
        )

    if errors:
        for err in errors:
            print(f"FAIL: {err}", file=sys.stderr)
        return 1

    print(
        f"rdashd -spv suite verified: {len(distinct_in)} in, {len(distinct_out)} out "
        f"({len(out_cases)} out cases, {len(suite_cases)} suite cases)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
