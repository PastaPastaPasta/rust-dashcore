#!/usr/bin/env python3
"""-dbcache under load: rdashd and dashd import the same coin-heavy regtest chain at several cache sizes.

    coins_load.py --dashd .../dashd --rdashd target/release/rdashd --work DIR [--sizes 4,100,450,2000]

Builds DIR/chain.dat once, with dashd: --make blocks that each create 57,000 coins (19 transactions of 3,000 outputs),
then --spend blocks that each spend 41,800 of them in random order. All pay to P2SH of OP_TRUE, so no signature is
checked and the coins are the work. With the defaults 2.28 million coins are made and 1.05 million spent.

Then each node, on a new data directory, imports that file (`-loadblock`, `-stopafterblockimport`) at each cache size,
under `perf stat`. Printed for each run: instructions, CPU seconds, wall seconds, the peak of the whole resident memory
and of its heap part (RssAnon), how many times the coins were written and how many each time, and the seconds of the
shutdown. A second start then reports the height, the coin count and the coins' muhash. Exit status 0: these three are
the same in all runs. The rest is for the reader.
"""

import argparse
import base64
import collections
import datetime
import hashlib
import http.client
import json
import os
import pathlib
import random
import re
import socket
import struct
import subprocess
import tempfile
import time

TXS, OUTPUTS, INPUTS = 19, 3000, 2200
REDEEM = b"\x51"
SCRIPT = b"\xa9\x14" + hashlib.new("ripemd160", hashlib.sha256(REDEEM).digest()).digest() + b"\x87"
OFFLINE = ["-regtest", "-listen=0", "-connect=0", "-dnsseed=0", "-disablewallet", "-printtoconsole=0"]


class Node:
    def __init__(self, binary, datadir, *options):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.cookie = datadir / "regtest/.cookie"
        self.process = subprocess.Popen([binary, f"-datadir={datadir}", *OFFLINE, "-server=1", f"-rpcport={self.port}", *options])

    def __enter__(self):
        while True:
            try:
                self.call("getblockcount")
                return self
            except (OSError, ValueError, RuntimeError, http.client.HTTPException):
                if self.process.poll() is not None:
                    raise SystemExit("the node ended before it answered") from None
                time.sleep(0.1)

    def __exit__(self, *_):
        if self.process.poll() is None:
            self.call("stop")
            self.process.wait()

    def call(self, method, *params):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=900)
        connection.request("POST", "/", json.dumps({"method": method, "params": params}),
                           {"Authorization": "Basic " + base64.b64encode(self.cookie.read_bytes()).decode()})
        reply = json.loads(connection.getresponse().read())
        if reply["error"]:
            raise RuntimeError(f"{method}: {reply['error']}")
        return reply["result"]


def count(n):
    return bytes([n]) if n < 253 else b"\xfd" + struct.pack("<H", n)


def transaction(inputs, value, outputs):
    return (struct.pack("<i", 2) + count(len(inputs))
            + b"".join(txid + struct.pack("<I", index) + b"\x02\x01" + REDEEM + b"\xff" * 4 for txid, index in inputs)
            + count(outputs) + (struct.pack("<Q", value) + count(len(SCRIPT)) + SCRIPT) * outputs + bytes(4))


def make_chain(dashd, work, make, spend):
    datadir = pathlib.Path(tempfile.mkdtemp(dir=work, prefix="source-"))
    with Node(dashd, datadir, "-dbcache=2000") as node:
        address = node.call("decodescript", REDEEM.hex())["p2sh"]
        coinbases = collections.deque()
        for _ in range((make * TXS + 100) // 50 + 1):
            for block in node.call("generatetoaddress", 50, address):
                tx = node.call("getblock", block, 2)["tx"][0]
                out = next(o for o in tx["vout"] if o["scriptPubKey"]["hex"] == SCRIPT.hex())
                coinbases.append((bytes.fromhex(tx["txid"])[::-1], out["n"], round(out["value"] * 10**8)))
        value = min(v for _, _, v in coinbases) // OUTPUTS
        coins = []
        for _ in range(make):
            txs = [transaction([coinbases.popleft()[:2]], value, OUTPUTS) for _ in range(TXS)]
            node.call("generateblock", address, [tx.hex() for tx in txs])
            for tx in txs:
                txid = hashlib.sha256(hashlib.sha256(tx).digest()).digest()
                coins += [(txid, index) for index in range(OUTPUTS)]
        random.Random(7).shuffle(coins)
        for _ in range(spend):
            txs = [transaction([coins.pop() for _ in range(INPUTS)], value, 1) for _ in range(TXS)]
            node.call("generateblock", address, [tx.hex() for tx in txs])
    partial = work / "chain.part"
    with partial.open("wb") as chain:
        for part in sorted((datadir / "regtest/blocks").glob("blk*.dat")):
            chain.write(part.read_bytes())
    partial.rename(work / "chain.dat")


def seconds(first, last):
    first, last = (datetime.datetime.fromisoformat(line.split(" ", 1)[0]) for line in (first, last))
    return round((last - first).total_seconds(), 2)


def run(binary, work, size, name):
    datadir = pathlib.Path(tempfile.mkdtemp(dir=work, prefix=f"{name}-{size}-"))
    counters = datadir / "perf"
    began = time.monotonic()
    perf = subprocess.Popen(
        ["perf", "stat", "-x,", "-e", "instructions:u,task-clock", "-o", counters, binary, f"-datadir={datadir}", *OFFLINE, "-server=0",
         f"-loadblock={work / 'chain.dat'}", "-stopafterblockimport", "-par=4", f"-dbcache={size}", "-maxmempool=5",
         "-checkmempool=0", "-checkblockindex=0", "-debug=bench", "-logtimemicros=1"])
    peak = {"VmRSS": 0, "RssAnon": 0}
    child = None
    while perf.poll() is None:
        try:
            child = child or int(pathlib.Path(f"/proc/{perf.pid}/task/{perf.pid}/children").read_text().split()[0])
            status = dict(re.findall(r"^(\w+):\s+(\d+) kB", pathlib.Path(f"/proc/{child}/status").read_text(), re.M))
            peak = {key: max(old, int(status.get(key, 0)) >> 10) for key, old in peak.items()}
        except (OSError, IndexError):
            pass
        time.sleep(0.05)
    wall = time.monotonic() - began
    if perf.returncode:
        raise SystemExit(f"{name} at -dbcache={size} ended with {perf.returncode}")
    fields = [line.split(",") for line in counters.read_text().splitlines() if line[:1].isdigit()]
    counted = {f[2]: float(f[0]) for f in fields}
    log = (datadir / "regtest/debug.log").read_text(errors="replace").splitlines()
    ends = [line for line in log if "Shutdown: " in line]
    writes = [int(m[1]) for line in log if (m := re.search(r"write coins cache to disk \((\d+) coins.*started", line)) and m[1] != "0"]
    with Node(binary, datadir) as node:
        info = node.call("gettxoutsetinfo", "muhash")
    print(f"{name:7} -dbcache={size:<5} {counted['instructions:u'] / 1e9:6.1f} G instructions, {counted['task-clock'] / 1000:6.1f} s CPU, "
          f"{wall:6.1f} s, peak {peak['VmRSS']} MiB ({peak['RssAnon']} heap), {len(writes)} writes {writes[:4]}, "
          f"shutdown {seconds(ends[0], ends[-1])} s, load {os.getloadavg()[0]:.0f}", flush=True)
    return info["height"], info["txouts"], info["muhash"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ("dashd", "rdashd", "work"):
        parser.add_argument(f"--{name}", type=lambda path: pathlib.Path(path).resolve(), required=True)
    parser.add_argument("--sizes", default="4,100,450,2000")
    parser.add_argument("--make", type=int, default=40)
    parser.add_argument("--spend", type=int, default=25)
    args = parser.parse_args()
    if not (args.work / "chain.dat").exists():
        make_chain(args.dashd, args.work, args.make, args.spend)
    ends = {run(binary, args.work, int(size), binary.name.split("-")[0])
            for size in args.sizes.split(",") for binary in (args.dashd, args.rdashd)}
    print("the same coins in every run:" if len(ends) == 1 else "DIFFERENT coins:", *(f"{h} {n} {m[:16]}" for h, n, m in ends))
    raise SystemExit(len(ends) != 1)


if __name__ == "__main__":
    main()
