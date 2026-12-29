#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: what one RPC call costs, by threads, one caller on one
connection, NAME=PROGRAM NAME=PROGRAM ... in turn on one machine.

calls_probe.py OUT ROUNDS NAME=PROGRAM ..."""
import atexit, base64, collections, glob, http.client, json, os, re, shutil, statistics as st, subprocess, sys, time

out, rounds, programs = sys.argv[1], int(sys.argv[2]), [a.split("=", 1) for a in sys.argv[3:]]
os.makedirs(out, exist_ok=True)
BLOCK, BLOCKS = 500, 12
NODE, CLIENT = {0, 1}, {2, 3}
ADDR = "yWdXnYxGbouNoo8yMvcbZmZ3Gdp6BpySxL"
HEAD = {"Authorization": "Basic " + base64.b64encode(b"u:p").decode(), "Content-Type": "application/json"}
NCPU = os.cpu_count()
if NCPU < 4:
    NODE, CLIENT = {0}, {1}
os.sched_setaffinity(0, CLIENT)


class Node:
    def __init__(self, name, program, port, blocks):
        self.name, self.dir, self.last = name, f"{out}/{name}", time.monotonic()
        os.makedirs(self.dir, mode=0o700)
        self.p = subprocess.Popen([program, "-regtest", f"-datadir={self.dir}", f"-rpcport={port}", "-rpcuser=u", "-rpcpassword=p", "-listen=0",
                                   "-connect=0", "-txindex", "-addressindex", "-spentindex", "-timestampindex", "-disablewallet",
                                   "-printtoconsole=0"], preexec_fn=lambda: os.sched_setaffinity(0, NODE),
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        atexit.register(self.p.kill)
        for _ in range(240):
            try:
                self.c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
                self.call("getblockcount")
                break
            except (OSError, AssertionError, ValueError, SystemExit):
                time.sleep(0.25)
        if self.p.poll() is not None:
            raise SystemExit(f"{name} has ended; another program answers on its port")
        for _ in range(blocks // 50):
            self.call("generatetoaddress", 50, ADDR)

    def call(self, method, *args):
        return self.send(json.dumps({"method": method, "params": args, "id": 1}).encode())

    def send(self, body):
        try:
            self.c.request("POST", "/", body, HEAD)
            reply = json.loads(self.c.getresponse().read())
        except OSError as e:
            raise SystemExit(f"{self.name}: {e!r} after {time.monotonic() - self.last:.1f} s without a call")
        self.last = time.monotonic()
        assert reply["error"] is None, reply["error"]
        return reply["result"]

    def fresh(self):
        """A new connection if this one was idle for long: both nodes close one after 30 seconds."""
        if time.monotonic() - self.last > 10:
            self.c.close()
            self.call("getblockcount")

    def threads(self):
        """{thread name: [CPU ns, switches]}"""
        got = collections.defaultdict(lambda: [0, 0])
        for task in glob.glob(f"/proc/{self.p.pid}/task/*"):
            try:
                name = re.sub(r"[.:]?\d+$", "", open(task + "/comm").read().strip())
                got[name][0] += int(open(task + "/schedstat").read().split()[0])
                got[name][1] += sum(int(x) for x in re.findall(r"ctxt_switches:\s+(\d+)", open(task + "/status").read()))
            except (FileNotFoundError, ProcessLookupError):
                pass
        return got

    def stop(self):
        self.call("stop")
        self.p.wait(120)


def perf(node, body, n):
    """Instructions of one call in user space and in the kernel, or None where the machine doesn't count them."""
    node.fresh()
    done = f"{out}/perf-done"
    p = subprocess.Popen(["sudo", "-n", "perf", "stat", "-x", ",", "-e", "instructions:u,instructions:k", "-p", str(node.p.pid),
                          "--", "sh", "-c", f"until [ -e {done} ]; do sleep 0.05; done"],
                         stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
    time.sleep(0.7)
    for _ in range(n):
        node.send(body)
    open(done, "w").close()
    text = p.communicate(timeout=30)[1]
    os.remove(done)
    got = {m[2]: int(m[1]) / n for m in re.finditer(r"^(\d+),,instructions:([uk])", text, re.M)}
    return [got["u"], got["k"]] if len(got) == 2 else None


rows = collections.defaultdict(list)
order = [n for n, _ in programs]
for r in range(rounds):
    nodes = {}
    for i, (name, program) in enumerate(programs):
        shutil.rmtree(f"{out}/{name}", ignore_errors=True)
        nodes[name] = Node(name, program, 28600 + 2 * i, 150)
    CALLS = {}
    for name, node in nodes.items():
        node.fresh()
        tx = node.call("getblock", node.call("getblockhash", 9))["tx"][0]
        CALLS[name] = {"getblockcount": [], "getblockhash": [9], "gettxout": [tx, 0], "getaddressbalance": [{"addresses": [ADDR]}],
                       "getaddresstxids": [{"addresses": [ADDR], "start": 1, "end": 10}]}
    body = {n: {c: json.dumps({"method": c, "params": a, "id": 1}).encode() for c, a in calls.items()} for n, calls in CALLS.items()}
    for node in nodes.values():
        node.fresh()
        for c in body[node.name]:
            for _ in range(1000):
                node.send(body[node.name][c])
    time.sleep(3)
    for c in CALLS[order[0]]:
        lat, cost = {n: [] for n in order}, {n: collections.defaultdict(lambda: [0, 0]) for n in order}
        for k in range(BLOCKS):
            for name in (order[k % len(order):] + order[:k % len(order)]):
                node, b = nodes[name], body[name][c]
                node.fresh()
                before = node.threads()
                for _ in range(BLOCK):
                    t = time.perf_counter_ns()
                    node.send(b)
                    lat[name].append(time.perf_counter_ns() - t)
                for t, v in node.threads().items():
                    for i in (0, 1):
                        cost[name][t][i] += (v[i] - before[t][i]) / (BLOCK * BLOCKS)
        for name in order:
            instr = perf(nodes[name], body[name][c], 1500) if shutil.which("perf") else None
            row = {"mean us": st.mean(lat[name]) / 1e3, "p50 us": st.median(lat[name]) / 1e3, "cpu us": sum(v[0] for v in cost[name].values()) / 1e3,
                   "switches": sum(v[1] for v in cost[name].values()), "instr u": instr and instr[0], "instr k": instr and instr[1],
                   "threads": {t: [round(v[0] / 1e3, 2), round(v[1], 2)] for t, v in sorted(cost[name].items()) if v[0] > 200 or v[1] > 0.05}}
            if not row["cpu us"] or not row["switches"]:
                raise SystemExit(f"{name} {c}: no CPU time or thread switches counted")
            rows[c, name].append(row)
            print("ROW", json.dumps([r, c, name, row]), flush=True)
    for node in nodes.values():
        node.fresh()
        node.stop()
print(f"== medians of {rounds} rounds")
for c in dict.fromkeys(c for c, _ in rows):
    for name in order:
        got = rows[c, name]
        med = {k: st.median(x[k] for x in got) if all(x[k] is not None for x in got) else float("nan") for k in ("mean us", "p50 us", "cpu us", "switches", "instr u", "instr k")}
        base = rows[c, order[0]]
        print(f"{c:18}{name:8}" + " ".join(f"{k} {v:9.2f}" for k, v in med.items()) + "  against " + order[0] + " "
              + " ".join(f"{k.split()[0]} {st.median(a[k] / b[k] for a, b in zip(got, base)):.3f}" for k in ("mean us", "p50 us", "cpu us")),
              "|", got[-1]["threads"])
