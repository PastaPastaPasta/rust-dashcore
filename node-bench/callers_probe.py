#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: RPC with several callers, NAME=PROGRAM ... in turn on one
machine: 4 and 16 callers of small calls, and one small caller beside 4 that ask for a full block with verbosity 2.

callers_probe.py OUT ROUNDS SECONDS NAME=PROGRAM ..."""
import atexit, base64, collections, http.client, json, os, re, signal, statistics as st, struct, subprocess, sys, time

out, rounds, seconds, programs = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), [a.split("=", 1) for a in sys.argv[4:]]
HERE = os.path.dirname(os.path.abspath(__file__))
NODE, CLIENT = "0-1", "2-3"
SPENDS, OUTS = 9000, 5
HEAD = {"Authorization": "Basic " + base64.b64encode(b"u:p").decode(), "Content-Type": "application/json"}
os.makedirs(out)
signal.signal(signal.SIGTERM, lambda *_: sys.exit("terminated"))
client = out + "/callers"
subprocess.run(["rustc", "--edition", "2024", "-O", "-o", client, HERE + "/callers.rs"], check=True)


class Node:
    def __init__(self, name, program, port):
        self.name, self.program, self.port, self.dir = name, program, port, f"{out}/{name}"
        os.makedirs(self.dir, mode=0o700)

    def start(self):
        self.p = subprocess.Popen(["taskset", "-c", NODE, self.program, "-regtest", f"-datadir={self.dir}", f"-rpcport={self.port}", "-rpcuser=u",
                                   "-rpcpassword=p", "-listen=0", "-connect=0", "-disablewallet", "-printtoconsole=0"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        atexit.register(self.p.kill)
        for _ in range(480):
            if self.p.poll() is not None:
                raise SystemExit(f"{self.name} has ended")
            try:
                self.call("getblockcount")
                return
            except (OSError, http.client.HTTPException, AssertionError, ValueError):
                time.sleep(0.25)
        raise SystemExit(f"{self.name} doesn't answer")

    def batch(self, calls):
        """One connection for a list of calls."""
        c, got = http.client.HTTPConnection("127.0.0.1", self.port, timeout=300), []
        for method, *args in calls:
            c.request("POST", "/", json.dumps({"method": method, "params": args, "id": 1}).encode(), HEAD)
            reply = json.loads(c.getresponse().read())
            assert reply["error"] is None, (self.name, method, reply["error"])
            got.append(reply["result"])
        c.close()
        return got

    def call(self, *call):
        return self.batch([call])[0]

    def cpu(self):
        return time.clock_gettime(~self.p.pid << 3 | 2)

    def stop(self):
        self.call("stop")
        self.p.wait(300)


def tx(outpoints, outputs, script):
    """A transaction that spends pay-to-script-hash outputs of OP_TRUE."""
    raw = struct.pack("<iB", 2, len(outpoints))
    for txid, n in outpoints:
        raw += bytes.fromhex(txid)[::-1] + struct.pack("<I", n) + b"\x02\x01\x51" + b"\xff" * 4
    n = len(outputs)
    raw += (bytes([n]) if n < 253 else b"\xfd" + struct.pack("<H", n)) + b"".join(struct.pack("<q", v) + bytes([len(script)]) + script for v in outputs)
    return (raw + b"\0" * 4).hex()


def chain(node):
    """A chain whose last block is as full as it gets, and an output that is there."""
    pay = node.call("decodescript", "51")["p2sh"]
    script = bytes.fromhex(node.call("validateaddress", pay)["scriptPubKey"])
    for _ in range(3):
        node.call("generatetoaddress", 50, pay)
    fans = []
    for h in range(1, 1 + SPENDS // 3000):
        block = node.call("getblock", node.call("getblockhash", h), 2)
        n, value = next((v["n"], v["valueSat"]) for v in block["tx"][0]["vout"] if v["scriptPubKey"]["hex"] == script.hex())
        fans.append((node.call("sendrawtransaction", tx([(block["tx"][0]["txid"], n)], [(value - 10**6) // 3000] * 3000, script)), (value - 10**6) // 3000))
    node.call("generatetoaddress", 1, pay)
    raws = [tx([(txid, n)], [(value - 2000) // OUTS] * OUTS, script) for txid, value in fans for n in range(3000)]
    # not through the mempool, where dashd takes long for each
    return node.call("generateblock", pay, raws)["hash"]


nodes = {name: Node(name, program, 28600 + 2 * i) for i, (name, program) in enumerate(programs)}
order = list(nodes)
first = nodes[order[0]]
for node in nodes.values():
    node.start()
full = chain(first)
top = first.call("getblockcount")
blocks = [first.call("getblock", first.call("getblockhash", h), 0) for h in range(1, top + 1)]
for name in order[1:]:
    assert set(nodes[name].batch([("submitblock", b) for b in blocks])) == {None}
    assert nodes[name].call("getbestblockhash") == full
info = first.call("getblock", full, 1)
print("the full block:", info["size"], "bytes,", len(info["tx"]), "transactions; reply with verbosity 2:",
      {n: len(json.dumps(x.call("getblock", full, 2))) for n, x in nodes.items()}, flush=True)
for node in nodes.values():
    node.stop()
body = {"count": ("getblockcount",), "txout": ("gettxout", info["tx"][1], 0), "block": ("getblock", full, 2)}
body = {k: json.dumps({"method": m, "params": a, "id": 1}, separators=(",", ":")) for k, (m, *a) in body.items()}
CASES = {f"{c} x{n}": [f"{n}:{body[c]}"] for c in ("count", "txout") for n in (1, 4, 16)}
CASES["count beside 4 blocks"] = ["1:" + body["count"], "4:" + body["block"]]
if "CASES" in os.environ:
    CASES = {c: CASES[c] for c in os.environ["CASES"].split(",")}
rows, pooled = collections.defaultdict(list), collections.defaultdict(list)
for r in range(rounds):
    for node in nodes.values():
        node.start()
    time.sleep(3)
    for c, (case, groups) in enumerate(CASES.items()):
        k = (r + c) % len(order)
        for name in order[k:] + order[:k]:
            node, long = nodes[name], "beside" in case
            before = node.cpu()
            p = subprocess.run(["taskset", "-c", CLIENT, client, str(node.port), str(seconds * (10 if long else 1)), *groups], capture_output=True, text=True)
            cpu = node.cpu() - before
            if p.returncode:
                raise SystemExit(f"{name} {case}: {p.stderr[-1500:]}")
            got = [line.split() for line in p.stdout.splitlines()]
            lat = sorted(int(x) / 1e6 for x in got[0][3].split(","))
            pooled[case, name] += lat
            row = {"calls/s": float(got[0][1]), "p50 ms": st.median(lat), "p99 ms": lat[int(0.99 * (len(lat) - 1))], "n": len(lat),
                   "cpu us/call": cpu * 1e6 / sum(int(g[0]) for g in got)}
            if long:
                row |= {"blocks/s": float(got[1][1]), "block p50 ms": st.median(int(x) for x in got[1][3].split(",")) / 1e6}
            rows[case, name].append(row)
            print("ROW", json.dumps([r, case, name, row]), flush=True)
    for node in nodes.values():
        node.stop()
print(f"== medians of {rounds} rounds; ratios are medians [least..most] of the rounds' ratios")
last = order[-1]
for case in CASES:
    for name in order:
        got = rows[case, name]
        lat = sorted(pooled[case, name])
        text = " ".join(f"{k} {st.median(x[k] for x in got):.3f}" for k in got[0] if k != "n") + f" | all {len(lat)}: p50 {st.median(lat):.3f} p99 {lat[int(.99 * (len(lat) - 1))]:.3f}"
        for base in (order[0], last):
            if name != base:
                for k in ("calls/s", "cpu us/call", "p99 ms"):
                    q = [a[k] / b[k] for a, b in zip(got, rows[case, base])]
                    text += f" | {k} /{base} {st.median(q):.3f} [{min(q):.2f}..{max(q):.2f}]"
        print(f"{case:22} {name:6} {text}", flush=True)
