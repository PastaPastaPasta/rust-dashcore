#!/usr/bin/env python3
"""Runs feature_platform_quorum.py: three evonodes, rdashd as the second, dashd v24.0.7 the others.

    live-quorum.py --out DIR --rdashd target/debug/rdashd [--rdash-cli target/debug/rdash-cli]

It exports func-compat's mixed test tree, copies the script into it and runs it there. DIR gets
the nodes' data directories and test.log. Not part of the gate: run it when rdashd's masternode
RPCs, or the pinned dashd, change.
"""

import argparse
import importlib.util
import os
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
RDC = HERE.parents[2]
SCRIPT = "feature_platform_quorum.py"
# The Core branch with the "mn:K" mask on v24.0.7's tests.
CORE_BRANCH, RELEASE = "node/o12b-mixed-b10-v2407", "24.0.7"


def func_compat():
    spec = importlib.util.spec_from_file_location("func_compat", HERE.parent / "func-compat/func-compat.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rdashd", type=Path, default=RDC / "target/debug/rdashd")
    parser.add_argument("--rdash-cli", type=Path, default=RDC / "target/debug/rdash-cli")
    parser.add_argument("--core", type=Path, default=Path.home() / "workspace/dash")
    parser.add_argument("--work", type=Path, help="where the test tree goes (default: DIR/work)")
    parser.add_argument("--portseed", type=int, default=450)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(mode=0o700, parents=True)
    fc = func_compat()
    work = args.work or out / "work"
    functional = fc.build(args.core, work, "v24.0", True, CORE_BRANCH, RELEASE) / "src/test/functional"
    shutil.copy2(HERE / SCRIPT, functional / SCRIPT)
    env = {**os.environ, "RDASHD": str(fc.without_mnxcheck(args.rdashd.resolve(), out)),
           "RDASH_CLI": str(args.rdash_cli.resolve()), "RDASHD_NODES": "mn:1", "RDASHD_OBSERVER": "0",
           "PYTHONPATH": str(fc.pylib(work))}
    cmd = [sys.executable, str(functional / SCRIPT), f"--tmpdir={out / 'nodes'}", "--nocleanup",
           f"--portseed={args.portseed}"]
    with open(out / "test.log", "w", encoding="utf8") as log:
        status = subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, check=False).returncode
    print((out / "test.log").read_text(encoding="utf8")[-3000:])
    return status


if __name__ == "__main__":
    sys.exit(main())
