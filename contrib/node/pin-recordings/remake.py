#!/usr/bin/env python3
"""Make the recordings of Dash Core's behaviour again, with another release: the front of the
recorders in contrib/node and of the crates' own scripts, for the day the pin moves.

  remake.py --release DIR --tag TAG --core GIT --work DIR [options] [KIND...]
  remake.py --list

--release  the unpacked release (its bin/ has dashd, dash-cli, dash-wallet)
--tag      its tag, which the Core checkout GIT has (the functional tests and the sources are its)
--work     scratch space, made if it is missing; logs, times.json and what each kind made stay there

Some kinds need more, and are refused without it:
--recorder DIR   the release with the StateDigest patch, from contrib/node/statedigest/build.sh
--tarball FILE   the release's Linux archive
--win-zip FILE   its Windows one (with `wine` on PATH)
--mn-setup FILE  cj1-transcripts' setup.json, which names the regtest masternode network
--heavy CMD      put before every command that compiles

Every kind records into WORK/out/KIND. Only a kind that ends well, and made every file that the
repository has of it, is copied there, so a failed one leaves them as they were. A file that a release
no longer gives has to be removed by hand first. --keep copies nothing, so it can't be used with a kind
and the one it comes after. Kinds that don't build on each other run at the same time (--jobs). A kind
that fails doesn't stop the others; the exit code says that one did. `git diff` then shows what the
release changed."""

import argparse
import fnmatch
import functools
import gzip
import hashlib
import json
import os
import random
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

NODE = Path(__file__).resolve().parents[1]
REPO = NODE.parents[1]
CONFIG = """[environment]
PACKAGE_NAME=Dash Core
PACKAGE_BUGREPORT=https://github.com/dashpay/dash/issues
SRCDIR={0}
BUILDDIR={0}
EXEEXT=
RPCAUTH={0}/share/rpcauth/rpcauth.py
[components]
ENABLE_WALLET=true
USE_SQLITE=true
USE_BDB=true
ENABLE_CLI=true
ENABLE_BITCOIND=true
ENABLE_ZMQ=true
"""
PACKAGES = ["dash-hash==1.5.1", "py-ecc==8.0.0"]
# v24.1 takes every block of the other chains in ft-list.txt once v24 has the height it had there.
REFUSED_CHAINS = ["feature_llmq_simplepose.py"]
# Those of a group use one RPC port, so they run one after the other.
WALLET_STATES = [
    [("wl2a-keystore/dashd.json", "wl2a-keystore/capture.py"),
     ("wl2a-coins/dashd-1.jsonl", "wl2a-coins/capture.py", 1, 140),
     ("wl2a-coins/dashd-2.jsonl", "wl2a-coins/capture.py", 2, 140)],
    [("wl2a-legacy/dashd.json", "wl2a-legacy/capture.py"),
     ("wl2a-keystore/imports.json", "wl2a-keystore/capture_imports.py")],
    [("wl4-descriptors/dashd.json", "wl4-descriptors/capture.py")],
]
# Those with the long waits have a job of their own.
P2P = [
    ("p2a",), ("p4b",), ("p5a",), ("p6b-cfilters",), ("bl503",), ("g3",), ("g4",), ("g9",), ("g9", "--rotation"),
    ("p2b", "inbound-gates", "inbound-versions", "inbound-serve", "inbound-serve-minwork", "inbound-serve-download"),
    ("p2b", "inbound-evict"), ("p2b", "inbound-evict-21"),
    ("p3", "blocks-1100", "blocks-stall", "cmpct-swap"), ("p3", "cmpct-announce", "cmpct-buckets"),
    ("p4a", "inbound-permissions", "inbound-whitelist", "inbound-bans", "inbound-serve-8000", "inbound-capture",
     "inbound-qfcommit"),
    ("p4a", "inbound-evict-groups"), ("p4a", "inbound-evict-mn"), ("p4a", "inbound-ban-expiry"),
]
MNSYNC = ["mnsync-disabled", "mnsync-four-peers", "mnsync-blocksonly", "mnsync-governance", "mnsync-allow-sync"]
KINDS = {}


def kind(name, after=(), needs=()):
    def add(f):
        KINDS[name] = (f, after, needs)
        return f
    return add


class Run:
    """One kind's log, output directory and commands."""

    def __init__(self, a, name):
        self.a, self.name = a, name
        self.out, self.scratch = a.work / "out" / name, a.work / "scratch" / name
        self.log = open(a.work / "log" / f"{name}.log", "w")

    def __call__(self, *argv, heavy=False, cwd=REPO, stdout=None, **env):
        argv = [str(x) for x in ([*shlex.split(self.a.heavy)] if heavy else []) + list(argv)]
        print("$", " ".join([*(f"{k}={v}" for k, v in env.items()), *argv]), file=self.log, flush=True)
        env = {**os.environ, **{k: str(v) for k, v in env.items()}}
        subprocess.run(argv, cwd=cwd, env=env, stdout=stdout or self.log, stderr=self.log, check=True)

    def python(self, script, *argv, **env):
        self(self.a.python, "-B", script, *argv, **env)

    def install(self, target, source=None, made=("*",)):
        """Copies the files of the output directory (or `source` in it) over those in the repository,
        if it has all of those there that match `made`."""
        source = self.out / (source or "")
        have = {str(f.relative_to(source)) for f in source.rglob("*") if f.is_file() and f.stat().st_size}
        tracked = subprocess.check_output(["git", "-C", REPO / target, "ls-files", "-z"], text=True).split("\0")
        wanted = {f for f in tracked if f and any(fnmatch.fnmatchcase(f, m) for m in made)}
        if not wanted or wanted - have:
            raise RuntimeError(f"not made: {', '.join(sorted(wanted - have)) or f'anything of {target}'}")
        if self.a.keep:
            return
        with tempfile.TemporaryDirectory(prefix=".install-", dir=REPO / target) as staged:
            shutil.copytree(source, staged, dirs_exist_ok=True)
            for f in sorted(have):
                (REPO / target / f).parent.mkdir(parents=True, exist_ok=True)
                os.replace(Path(staged) / f, REPO / target / f)


def side_by_side(jobs, at_once=3):
    """Runs the jobs, `at_once` at a time, and raises the first failure once all have ended."""
    with ThreadPoolExecutor(at_once) as pool:
        running = [pool.submit(job) for job in jobs]
    for job in running:
        job.result()


_given, _giving = [], threading.Lock()


def free_ports(count):
    """The first of `count` ports in a row that nobody listens on and no other job of this run was
    given, below the ephemeral ones and above the P2P ports of Core's functional tests. Their RPC ports
    start at 21000 too, so one of those tests may still take a port before its job does."""
    with _giving:
        while True:
            base = random.randrange(21000, 32000)
            if any(base < start + n and start < base + count for start, n in _given):
                continue
            try:
                for port in range(base, base + count):
                    with socket.socket() as s:
                        s.bind(("127.0.0.1", port))
            except OSError:
                continue
            _given.append((base, count))
            return base


def retryable_bind_failure(scratch):
    """Whether a dashd of `scratch` named a P2P port that is in use, or could not bind its RPC port, for
    which it gives no reason."""
    return any(re.search(line, f.read_text(errors="replace"))
               for name, line in (("stderr.txt", r"Unable to bind to .* is probably already running"),
                                  ("debug.log", r"Binding RPC on address \S+ port \d+ failed"))
               for f in scratch.rglob(name))


@kind("sporks")
def sporks(run, a):
    """Spork messages, served and received, and those of a handshake (sp0-transcripts, g0-transcripts)."""
    dashd, sha = a.dashd, hashlib.sha256(a.dashd.read_bytes()).hexdigest()
    run.python(NODE / "sp0-transcripts/capture.py", run.out / "masternode", "sporks-serve", "sporks-receive",
               P2A_DASHD=dashd, P2A_CAPTURE_DIR=run.scratch / "a", P2A_PORT_BASE=free_ports(20))
    run.python(NODE / "g0-transcripts/capture.py", run.out / "p2p",
               P2A_DASHD=dashd, G0_DASHD_SHA256=sha, P2A_CAPTURE_DIR=run.scratch / "b", P2A_PORT_BASE=free_ports(20))
    run.install("dashd-masternode/tests/fixtures/dashd-v24", "masternode", ["sporks-serve.txt", "sporks-receive.txt"])
    run.install("dashd-p2p/tests/fixtures/dashd-v24", "p2p", ["handshake-sporks.txt"])


@kind("p2p")
def p2p(run, a):
    """Every other recorded connection, from the handshake to the masternode sync (p2a-transcripts and others)."""
    sha = hashlib.sha256(a.dashd.read_bytes()).hexdigest()

    def record(place, out, recorder, *scenarios):
        front = [scenarios[0], run.out / out] if scenarios[:1] == ("--rotation",) else [run.out / out, *scenarios]
        for attempt in range(3):
            scratch = run.scratch / f"{place}-{attempt}"
            try:
                run.python(NODE / f"{recorder}-transcripts/capture.py", *front, P2A_DASHD=a.dashd,
                           G9_ROTATION_DASHD=a.dashd, P2A_DASHD_SHA256=sha, G4_DASHD_SHA256=sha,
                           P2A_CAPTURE_DIR=scratch, P2A_PORT_BASE=ports[place])
                return
            except subprocess.CalledProcessError:
                if attempt == 2 or not retryable_bind_failure(scratch):
                    raise
                ports[place] = free_ports(100)
    jobs = [("p2p", *job) for job in P2P] + [("masternode", "sp1", name) for name in MNSYNC]
    ports = [free_ports(100) for _ in jobs]
    side_by_side([functools.partial(record, i, *job) for i, job in enumerate(jobs)], at_once=8)
    run.install("dashd-p2p/tests/fixtures/dashd-v24", "p2p", [
        "announce.txt", "blocks*", "cmpct-*", "evict-*", "fetch-*", "handshake-[!s]*", "headers*", "inbound-*", "serve-*",
        "tx-*.txt"])
    run.install("dashd-masternode/tests/fixtures/dashd-v24-rc4", "masternode", ["mnsync-*"])


@kind("multi-blocks")
def multi_blocks(run, a):
    """The blocks that several peers serve in node-l1's tests (p3-multi-blocks)."""
    run.python(NODE / "p3-multi-blocks/make_fixture.py", "--dashd", a.dashd, "--output", run.out / "p3_multi_blocks.bin",
               P2A_DASHD_SHA256=hashlib.sha256(a.dashd.read_bytes()).hexdigest(), P2A_CAPTURE_DIR=run.scratch,
               P2A_PORT_BASE=free_ports(10))
    run.install("node-l1/fixtures")


@kind("islocks")
def islocks(run, a):
    """InstantSend locks on the wire, IS1 to IS4 (lk1b-transcripts)."""
    run.python(NODE / "lk1b-transcripts/capture.py", "--build-source", a.tree, "--out", run.out,
               LK1B_DASHD=a.dashd, LK1B_CORE_TAG=a.tag, LK1B_CORE_COMMIT=a.commit, LK1B_CAPTURE_DIR=run.scratch)
    run.install("dashd-node/tests/fixtures/lk1b-dashd")


@kind("superblocks", after=["sporks"])
def superblocks(run, a):
    """Governance objects, votes and superblocks, R1 to R10 (gv1b-transcripts)."""
    run.python(NODE / "gv1b-transcripts/capture.py", "--dashd", a.dashd, "--build-source", a.tree, "--out", run.out,
               GV1B_CAPTURE_DIR=run.scratch)
    run.install("dashd-governance/tests/fixtures/dashd")


@kind("signer", after=["superblocks"])
def signer(run, a):
    """What a masternode signs for governance, G1 to G12, on the chain of `superblocks` (gs1-transcripts)."""
    script, env = NODE / "gs1-transcripts/capture.py", {"GS1_CAPTURE_DIR": run.scratch, "GV1B_CAPTURE_DIR": run.scratch}
    run.python(script, "--dashd", a.dashd, "--build-setup", "--core", a.core, "--out", run.out, "--no-provenance", **env)
    run.python(script, "--dashd", a.dashd, "--out", run.out, **env)
    run.install("test-vectors/gs1")


@kind("wallet-replies")
def wallet_replies(run, a):
    """The wallet calls' replies (wallet-rpc-replies)."""
    for calls, name in (("calls", "replies"), ("coinjoin_calls", "coinjoin-replies")):
        run.python(NODE / "wallet-rpc-replies/record.py", a.dashd, run.scratch / calls, run.out / f"{name}.jsonl.gz", calls)
    run.install("dashd-rpc/tests/data/wallet")


@kind("wallet-states")
def wallet_states(run, a):
    """What dashd's wallets do and say, for dashd-wallet's tests (wl4-descriptors, wl2a-*)."""
    def record(group):
        for target, script, *more in group:
            made, datadir = run.out / target, run.scratch / target.replace("/", "-")
            made.parent.mkdir(exist_ok=True)
            datadir.mkdir(mode=0o700)
            with open(made, "w") as f:
                run.python(NODE / script, a.dashd, datadir, *more, stdout=f)

    side_by_side([lambda group=group: record(group) for group in WALLET_STATES])
    run.install("contrib/node", made=[target for group in WALLET_STATES for target, *_ in group])


@kind("options", needs=["tarball", "win_zip"])
def options(run, a):
    """The option table, the help texts and the command-line cases (dash-args/gen)."""
    gen = REPO / "dash-args/gen"

    def capture(archive, flag, *more):
        with (zipfile.ZipFile if archive.suffix == ".zip" else tarfile.open)(archive) as f:
            first = (f.namelist() if archive.suffix == ".zip" else [f.next().name])[0]
        if first.split("/")[0] != f"dashcore-{a.tag.removeprefix('v')}":
            raise RuntimeError(f"{archive} holds {first}, not {a.tag}")
        sha = hashlib.sha256(archive.read_bytes()).hexdigest()
        run.python(gen / "capture_core_outputs.py", flag, archive, "--sha256", sha,
                   "--work", run.scratch / flag.strip("-"), "--out", run.out, *more)

    capture(a.tarball, "--tarball", "--core-src", a.tree / "src")
    capture(a.win_zip, "--win-zip")
    table = run.scratch / "generated.rs"
    run.python(gen / "gen_options.py", "--core-src", a.tree / "src", "--core-tag", a.tag, "--core-commit", a.commit,
               "--help-dir", run.out / "help", "--help-dir-windows", run.out / "help-win64", "--out", table)
    run.install("dash-args/tests/data/core-v24")
    if not a.keep:
        shutil.copyfile(table, REPO / "dash-args/src/options/generated.rs")


@kind("rpc-table")
def rpc_table(run, a):
    """The table of the RPC calls and their help (dash-rpc-spec/generator); it builds Core."""
    gen, tree = REPO / "dash-rpc-spec/generator", a.work / f"core-build-{a.commit[:12]}"
    if not (tree / "built").exists():
        run("bash", gen / "build-core.sh", a.core, a.tag, tree, heavy=True)
        (tree / "built").touch()
    table = REPO / "dash-rpc-spec/src/generated.rs"
    before = table.read_bytes()
    try:
        run("python3", "-I", gen / "generate.py", "regenerate", tree / "core", a.dashd, "--work", run.scratch)
        shutil.copyfile(table, run.out / "generated.rs")
    finally:
        if a.keep or not (run.out / "generated.rs").exists():
            table.write_bytes(before)


@kind("islock-store", needs=["recorder"])
def islock_store(run, a):
    """The InstantSend store and the quorums that sign, op by op (lk1b-captures)."""
    tool = NODE / "lk1b-captures/isdump"
    run("cargo", "build", "--locked", "--release", heavy=True, cwd=tool, CC="clang", CXX="clang++")

    def one(name, seed):
        run("bash", NODE / "lk1b-captures/run.sh", a.core, a.recorder, run.scratch / name, run.out / f"{name}.json", name,
            ISDUMP=tool / "target/release/isdump", LK1B_PORTSEED=seed)
    side_by_side([lambda: one("main", 2411), lambda: one("rot", 2611)])
    run.install("dashd-node/tests/data/lk1b-is", made=["main.json", "rot.json"])


@kind("chains", needs=["recorder"])
def chains(run, a):
    """The chain of a functional test that v24.1 refuses, with Core's state at each block (statedigest)."""
    rig, bin = NODE / "statedigest", REPO / "target/debug"
    run("cargo", "build", "--locked", "-p", "dash-conformance", "--bin", "dash-conformance", heavy=True)
    run("cargo", "build", "--locked", "-p", "dash-statedigest", "--example", "statedigest-check", heavy=True)
    run("cargo", "build", "--locked", "-p", "dash-oracle-sys", "--features", "oracle", "--example",
        "canonical_mnlist_check", heavy=True)

    def record(test):
        run.python(rig / "record-ft.py", "--build", a.tree, "--bin", a.recorder, "--out", run.out, "--python", a.python,
                   test, DASHWALLET=a.recorder / "dash-wallet")

    def extract(rec):
        run.python(rig / "extract.py", "--rec", rec.parents[1], "--node", rec.name, "--bin", a.recorder,
                   "--conformance", bin / "dash-conformance", "--check", bin / "examples/canonical_mnlist_check",
                   "--scratch", run.scratch, "--twice")

    side_by_side([lambda t=t: record(t) for t in REFUSED_CHAINS])
    side_by_side([lambda r=r: extract(r) for r in sorted(run.out.glob("*/rec/node*"))])
    names = run.scratch / "ft-list.txt"
    names.write_text("\n".join(REFUSED_CHAINS) + "\n")
    run("bash", rig / "store-vectors.sh", run.out, bin / "examples/statedigest-check", run.scratch / "stored",
        STATEDIGEST_FT_LIST=names)
    run.install("test-vectors/statedigest/regtest-v24", run.scratch / "stored",
                [f"{t.removesuffix('.py')}/*" for t in REFUSED_CHAINS])


def record_by_test(run, a, target, test):
    """Runs one of rdashd's ignored tests that record."""
    run("cargo", "test", "--locked", "-p", "rdashd", "--test", target, "--", "--ignored", "--exact", test,
        heavy=True, DASHD_V24_PATH=a.dashd, RECORD_DIR=run.out)


@kind("evo-replies", after=["chains"])
def evo_replies(run, a):
    """All replies of `protx` and `quorum` on the recorded chains (rpc_diff_evo's goldens)."""
    record_by_test(run, a, "rpc_diff_evo", "golden::record_goldens")
    run.install("test-vectors/rp2a")


@kind("platform")
def platform(run, a):
    """What Platform's calls answer on two recorded chains (platform-p1)."""
    record_by_test(run, a, "platform_calls", "record")
    run.install("test-vectors/platform-p1", made=["chainlocks.jsonl.zst", "asset-locks.jsonl.zst"])


def sb4_build(a):
    return Path(os.environ.get("SB4_BUILD", a.work / "sb4-tree"))


@kind("chain-scenarios")
def chain_scenarios(run, a):
    """dash-chain's scenarios and real headers, judged by Core (sb4-core-scenarios); builds Core with its tests."""
    rig, built = NODE / "sb4-core-scenarios", a.work / f"sb4-build-{a.commit[:12]}"
    tree = {"SB4_BUILD": sb4_build(a), "DASH_SRC": a.core}
    run("bash", rig / "build.sh", built, a.tag, heavy=True, **tree)
    run("bash", rig / "check-seam.sh", built, a.tag, **tree)
    run("python3", "-I", rig / "regen.py", "--bin", built, "--core", a.tag, "--out", run.out, heavy=True, **tree)
    run.install("dash-chain/tests/data/core-scenarios")


@kind("list-codecs", after=["chain-scenarios"])
def list_codecs(run, a):
    """Masternode lists and their diffs, in Core's codecs (ev2a-codec-probe); uses the build of `chain-scenarios`."""
    rig, codec, probe = NODE / "ev2a-codec-probe", "dash-dml/tests/data/codec", run.scratch / "ev2a_codec_probe"
    run("bash", rig / "build.sh", sb4_build(a) / a.commit, run.scratch, a.tag, heavy=True, DASH_SRC=a.core)
    rows = [line.split() for line in (REPO / codec / "lists.txt").read_text().splitlines() if line.startswith("list mainnet")]
    heights = [int(name.removeprefix("mainnet")) + 1 for _, name, *_ in rows]
    with gzip.open(run.scratch / "samples.jsonl.gz", "wt") as f:
        f.writelines(json.dumps({"height": h, "prev_list": row[4]}) + "\n" for h, row in zip(heights, rows))
    run.python(rig / "regen.py", "--probe", probe, "--samples", run.scratch / "samples.jsonl.gz", "--heights",
               ",".join(map(str, heights)), "--out", run.out)
    cases = [line.split() for line in (REPO / codec / "budget.txt").read_text().splitlines() if line.startswith("canon ")]
    (run.scratch / "cases.txt").write_text("".join(f"{case} {data}\n" for _, case, data, *_ in cases))
    run.python(rig / "budget.py", "--probe", probe, "--cases", run.scratch / "cases.txt", "--out", run.out / "budget.txt")
    run.install(codec, made=["*.txt"])


@kind("template")
def template(run, a):
    """The block template on a recorded chain (gen-template-s3.py)."""
    port = free_ports(2)
    run.python(REPO / "dash-oracle-sys/scripts/gen-template-s3.py", "--dashd", a.dashd, "--pin", "v24.0", "--work",
               run.scratch / "chain", "--port", port, "--out", run.out / "template-s3-v24.0.json")
    run.install("dash-oracle-sys/tests/data", made=["template-s3-v24.0.json"])


@kind("mining")
def mining(run, a):
    """The blocks that dashd mines without masternodes, on seven sets of heights (mn0-captures)."""
    run.python(NODE / "mn0-captures/capture_mn0_evo.py", a.dashd, run.scratch / "chains", run.out / "mn0-evo-regtest.json")
    run.install("dashd-mining/tests/data", made=["mn0-evo-regtest.json"])


@kind("chain-params")
def chain_params(run, a):
    """Chain parameters and masternode payments (bs5-chainparams); needs the library of dash-oracle-sys/pins.txt."""
    rig, tree = NODE / "bs5-chainparams", {"DASH_SRC": a.core, "BS5_BUILD": run.scratch / "build", "BS5_COPY": run.scratch}
    run("bash", rig / "build.sh", "v24.0", run.scratch / "dumps", heavy=True, **tree)
    asked = [("chainparams_cases", run.scratch / "cases.json"), ("mn_payment_cases", run.scratch / "mn.json")]
    run("python3", "-I", rig / "run.py", "--cases-only", asked[0][1], "--mn-cases-only", asked[1][1])
    for example, cases in asked:
        with open(cases.with_suffix(".jsonl"), "w") as answers:
            run("cargo", "run", "-q", "-p", "dash-oracle-sys", "--features", "oracle", "--example", example, "--", cases,
                stdout=answers)
    run("python3", "-I", rig / "run.py", "--dash-src", a.core, "--dumps", run.scratch / "dumps", "--oracle-jsonl",
        run.scratch / "cases.jsonl", "--mn-jsonl", run.scratch / "mn.jsonl", "--out", run.scratch, "--corpus", run.out)
    run("bash", rig / "selftest.sh", run.scratch / "dumps", **tree)
    run.install("dash-chainparams/corpus", made=["chainparams_v24_0.json5", "brr_oracle_payments.json5"])


@kind("consensus")
def consensus(run, a):
    """What Core's consensus functions answer (cs2-diff), with its own chain parameters; needs the same library."""
    run("bash", NODE / "cs2-diff/run.sh", "record", run.out, heavy=True)
    run.install("dash-consensus/tests/data", made=["chainparams/*", "oracle/[!v]*"])


@kind("migrated-wallets")
def migrated_wallets(run, a):
    """Legacy wallets and what `migratewallet` makes of them (wl3-capture-wallets.py)."""
    run.python(REPO / "dash-coreimport/scripts/wl3-capture-wallets.py", "--bindir", a.dashd.parent, "--outdir",
               run.out, "--runs", "migrate")
    run.install("dash-coreimport/tests/data/wallet", made=["migrate-*"])


@kind("coinjoin", needs=["mn_setup"])
def coinjoin(run, a):
    """A CoinJoin session with a promotion and a demotion (cj1-transcripts)."""
    run.python(NODE / "cj1-transcripts/capture.py", "--dashd", a.dashd, "--setup", a.mn_setup, "--fixtures", run.out,
               "capture", "rebalance", CJ1_SCRATCH=run.scratch, P2A_QUIET="0.3")
    run.install("dashd-coinjoin/tests/fixtures/dashd-v24", made=["server-rebalance.txt"])


def check_recorder(a):
    """The recorder is the release's commit with the one patch on top, as its build-info.txt says."""
    info = [line.split() for line in (a.recorder / "build-info.txt").read_text().splitlines()]
    commit = next(f[1] for f in info if f[0] == "commit")
    parents = subprocess.check_output(["git", "-C", a.core, "rev-list", "--parents", "-n1", commit], text=True).split()[1:]
    if parents != [a.commit]:
        sys.exit(f"{a.recorder} is built from {commit}, which is not one commit on {a.tag}")
    for _, sha, name in (f for f in info if f[0] == "sha256"):
        if hashlib.sha256((a.recorder / name).read_bytes()).hexdigest() != sha:
            sys.exit(f"{a.recorder / name} is not the one in build-info.txt")


def prepare(a):
    for name in ("log", "out", "scratch"):
        (a.work / name).mkdir(mode=0o700, parents=True, exist_ok=True)
    a.commit = subprocess.check_output(["git", "-C", a.core, "rev-parse", f"{a.tag}^{{commit}}"], text=True).strip()
    a.dashd = (a.release / "bin/dashd").resolve()
    version = subprocess.check_output([a.dashd, f"-datadir={a.work / 'scratch'}", "-version"], text=True).splitlines()[0]
    if version != f"Dash Core version {a.tag}":
        sys.exit(f"{a.dashd} is {version!r}, not {a.tag}")
    a.tree = a.work / f"core-{a.commit[:12]}"
    if not (a.tree / "test/config.ini").exists():
        a.tree.mkdir(exist_ok=True)
        archive = subprocess.Popen(["git", "-C", a.core, "archive", a.commit, "test", "share/rpcauth", "contrib", "src"],
                                   stdout=subprocess.PIPE)
        subprocess.run(["tar", "-x", "-C", a.tree], stdin=archive.stdout, check=True)
        if archive.wait():
            sys.exit("git archive failed")
        (a.tree / "test/config.ini").write_text(CONFIG.format(a.tree))
    a.python = a.work / "venv/bin/python3"
    if not a.python.exists():
        subprocess.run([sys.executable, "-m", "venv", a.work / "venv"], check=True)
        subprocess.run([a.python, "-m", "pip", "-q", "install", *PACKAGES], check=True)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--list", action="store_true")
    for name in ("release", "core", "work", "recorder", "tarball", "win-zip", "mn-setup"):
        p.add_argument(f"--{name}", type=lambda v: Path(v).expanduser().resolve())
    p.add_argument("--tag")
    p.add_argument("--heavy", default="")
    p.add_argument("--jobs", type=int, default=3)
    p.add_argument("--keep", action="store_true", help="leave the repository's files as they are")
    p.add_argument("kinds", nargs="*", metavar="KIND")
    a = p.parse_args()
    if a.list:
        for name, (f, after, needs) in KINDS.items():
            more = [f"after {', '.join(after)}"] * bool(after) + [f"needs --{n.replace('_', '-')}" for n in needs]
            print(f"{name:17} {f.__doc__}{' [' + '; '.join(more) + ']' if more else ''}")
        return
    names = list(dict.fromkeys(a.kinds or KINDS))
    if a.jobs < 1:
        p.error("--jobs: at least one")
    if unknown := set(names) - KINDS.keys():
        p.error(f"unknown: {', '.join(sorted(unknown))}")
    needed = {"release", "tag", "core", "work"}.union(*(KINDS[n][2] for n in names))
    if missing := sorted(n for n in needed if not getattr(a, n)):
        p.error("missing: " + ", ".join(f"--{n.replace('_', '-')}" for n in missing))
    if a.keep and (later := [n for n in names if set(KINDS[n][1]) & set(names)]):
        p.error(f"--keep: {', '.join(later)} would read the repository's old files")
    prepare(a)
    if "recorder" in needed:
        check_recorder(a)

    ended, results, lock = {n: threading.Event() for n in names}, {}, threading.Lock()

    def one(name):
        f, after, _ = KINDS[name]
        for other in after:
            if other in ended:
                ended[other].wait()
        started, run = time.monotonic(), None
        try:
            if any(results.get(o, {}).get("ok") is False for o in after):
                raise RuntimeError(f"not run: {', '.join(after)} failed")
            run = Run(a, name)
            for d in (run.out, run.scratch):
                if d.exists():
                    raise RuntimeError(f"{d} is from an earlier run: move it away first")
                d.mkdir(mode=0o700)
            f(run, a)
            ok, note = True, ""
        except (Exception, SystemExit) as e:
            ok, note = False, str(e)
        try:
            with lock:
                results[name] = {"ok": ok, "seconds": round(time.monotonic() - started), "note": note}
                print(f"{'ok  ' if ok else 'FAIL'} {name:17} {results[name]['seconds']:6} s  {note}", flush=True)
                (a.work / "times.json").write_text(json.dumps(results, indent=1) + "\n")
        finally:
            ended[name].set()

    # Every kind has a thread, so one that waits for another takes no place; `slots` is the limit.
    slots = threading.Semaphore(a.jobs)

    def limited(name):
        for other in KINDS[name][1]:
            if other in ended:
                ended[other].wait()
        with slots:
            one(name)

    threads = [threading.Thread(target=limited, args=(n,)) for n in names]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    sys.exit(len(results) < len(names) or any(not r["ok"] for r in results.values()))


if __name__ == "__main__":
    main()
