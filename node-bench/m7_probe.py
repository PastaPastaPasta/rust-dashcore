#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: metric 7 from one peer, dashd against rdashd.

m7_probe.py run MODE <node-bench workload arguments>    one run: burst | single | rpc | idle | blocks
m7_probe.py rounds N DASHD RDASHD OUT [TXS]             N rounds, both nodes in turn, and a table
"""
import collections, json, os, socket, statistics as st, struct, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
TICK = os.sysconf("SC_CLK_TCK")


def usage(pid):
    """(user ms, system ms, switches, {thread: ms}) of the process so far."""
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    threads, switches = collections.Counter(), 0
    for t in os.listdir(f"/proc/{pid}/task"):
        d = f"/proc/{pid}/task/{t}/"
        try:
            name, run = open(d + "comm").read().strip(), int(open(d + "schedstat").read().split()[0])
            for line in open(d + "status"):
                if "ctxt_switches" in line:
                    switches += int(line.split()[1])
        except (FileNotFoundError, ProcessLookupError):
            continue
        threads[name] += run / 1e6
    return int(f[11]) * 1e3 / TICK, int(f[12]) * 1e3 / TICK, switches, threads


def varint(n):
    return bytes([n]) if n < 253 else b"\xfd" + struct.pack("<H", n)


def one(mode, argv):
    from nodebench import coinjoin, fixture, tipfeed, workloads as w
    from nodebench.cli import main
    from nodebench.impls import CHAIN_LABEL

    class TxPeer(tipfeed.TipPeer):
        def __init__(self, txs):
            h = coinjoin.transcripts()
            self.p2a, self.p2b, self.reader = h.p2a, h.p2b, h.Reader
            self.magic = h.p2a.MAGICS[CHAIN_LABEL["regtest"]]
            self.parent_height, self.sporks, self.node_sporks = 0, (), []
            self.received, self.error = collections.Counter(), None
            self.changed, self.sending = threading.Condition(), threading.Lock()
            self.ready, self.served, self.pong, self.sock, self.first = False, set(), None, None, None
            self.txs = {bytes.fromhex(t["txid"])[::-1]: self.p2a.frame("tx", bytes.fromhex(t["hex"]), self.magic)
                        for t in txs}
            self.listener = socket.create_server(("127.0.0.1", 0))
            self.port = self.listener.getsockname()[1]
            self.thread = threading.Thread(target=self._run, daemon=True)

        def headers_after(self, payload):
            return []

        def inv(self, ids):
            self._send("inv", varint(len(ids)) + b"".join(struct.pack("<I", 1) + x for x in ids))

        def _on_getdata(self, payload):
            r = self.reader(payload)
            asked = [r.take(36)[4:] for _ in range(r.count())]
            asked = [x for x in asked if x in self.txs]
            with self.changed:
                self.first = self.first or time.monotonic()
            with self.sending:
                self.sock.sendall(b"".join(self.txs[x] for x in asked))
            with self.changed:
                self.served.update(asked)
                self.changed.notify_all()

    def work_peer(ctx, a):
        fixture.N_TXS = 5000
        fixture.ensure(ctx)
        txs = fixture.load_txs()[: a.txs]
        with TxPeer(txs) as peer:
            base = w.fixture_config

            def config(*args, **kw):
                cfg = base(*args, **kw)
                cfg.par = int(os.environ.get("M7_PAR", cfg.par))
                if mode != "rpc":
                    cfg.connect = [f"127.0.0.1:{peer.port}"]
                cfg.extra = [*cfg.extra, "-v2transport=0"]
                return cfg

            w.fixture_config = config

            def work(node):
                pid, out = node.proc.pid, {}
                ids = list(peer.txs)
                if mode != "rpc":
                    peer.wait_connected(60)
                    peer.sync(b"readyyyy", "the first ping")
                time.sleep(2)
                perf = os.environ.get("M7_PERF")
                if perf:
                    perf = subprocess.Popen(["sudo", "-n", "perf", "record", "-q", *os.environ.get("M7_PERF_ARGS", "-F 1499 --call-graph dwarf,12288").split(), "-p", str(pid),
                                             "-o", perf, "--", "sleep", "9"], stderr=subprocess.DEVNULL)
                    time.sleep(1.5)
                hook = os.environ.get("M7_HOOK")
                if hook:
                    subprocess.Popen(["bash", "-c", hook, "hook", str(pid)])
                    time.sleep(float(os.environ.get("M7_HOOK_S", "8")))
                before, t0 = usage(pid), time.monotonic()
                if mode == "burst":
                    peer.inv(ids)
                    peer.wait(lambda: len(peer.served) == len(ids), "every getdata", 300)
                    peer.sync(b"finished", "the last transaction")
                    out["from_first_s"] = time.monotonic() - peer.first
                elif mode == "single":
                    ms = []
                    for i, x in enumerate(ids):
                        t = time.monotonic()
                        peer.inv([x])
                        peer.wait(lambda: x in peer.served, "the getdata", 60)
                        peer.sync(struct.pack("<Q", i + 1), "the transaction")
                        ms.append((time.monotonic() - t) * 1e3)
                    ms.sort()
                    out.update({f"p{q}_ms": ms[len(ms) * q // 100] for q in (50, 95, 99)})
                elif mode == "idle":  # each asks the validation thread one short question, then finds no file
                    for _ in range(5 * len(txs)):
                        try:
                            node.rpc.importmempool("/no/such/file")
                        except Exception:
                            pass
                elif mode == "blocks":
                    for t in txs:
                        node.rpc.sendrawtransaction(t["hex"])
                    to = node.rpc.getblock(node.rpc.getbestblockhash(), 2)["tx"][0]["vout"][0]["scriptPubKey"]
                    to = to.get("address") or to["addresses"][0]
                    before, t0 = usage(pid), time.monotonic()
                    for _ in range(len(txs) // 4):
                        node.rpc.generatetoaddress(1, to)
                else:
                    for t in txs:
                        node.rpc.sendrawtransaction(t["hex"])
                wall, after = time.monotonic() - t0, usage(pid)
                if perf:
                    perf.wait()
                n = {"idle": 5 * len(txs), "blocks": len(txs) // 4}.get(mode, len(txs))
                threads = {k: round((v - before[3][k]) / n, 4) for k, v in after[3].items()}
                out.update(wall_s=wall, n=n, user_ms=(after[0] - before[0]) / n, sys_ms=(after[1] - before[1]) / n,
                           switches=(after[2] - before[2]) / n,
                           threads=dict(sorted(((k, v) for k, v in threads.items() if v >= .002), key=lambda x: -x[1])))
                size = node.rpc.getmempoolinfo()["size"]
                if mode not in ("idle", "blocks") and size != n:
                    raise RuntimeError(f"{size} of {n} accepted")
                with open(os.environ["M7_OUT"], "w") as f:
                    json.dump(out, f)
                return n

            n = w.regtest_run(ctx, a, work)
        return {"ops": n, "unit": "tx", "inputs": w.fixture_inputs(txs=f"first {n}, from one peer")}

    w.WORKLOADS["mempool-accept"] = (work_peer, "from one peer")
    return main(["workload", "mempool-accept", *argv])


def rounds(n, dashd, rdashd, out, txs="4000"):
    modes = os.environ.get("M7_MODES", "burst,single,rpc").split(",")
    # LABEL=binary for more than one build; LABEL:NAME=VALUE=binary sets a variable for it
    nodes = {"dashd": dashd, **dict(p.rsplit("=", 1) if "=" in p else ("rdashd", p) for p in rdashd.split(","))}
    node_cpus, aux = os.environ.get("M7_NODE", "0-1"), os.environ.get("M7_AUX", "2-3")
    os.makedirs(out, exist_ok=True)
    got = collections.defaultdict(list)
    for r in range(int(n)):
        for mode in modes:
            order = list(nodes)
            for name in order if r % 2 == 0 else order[::-1]:
                file = os.path.join(out, f"{mode}-{r}-{name}.json".replace(":", "_"))
                env = {**os.environ, "M7_OUT": file, "M7_LEND_STATS": file + ".lend"}
                kind = ["--impl", "dashd"] if name == "dashd" else ["--impl", "rust", "--rust-bin", nodes[name]]
                if ":" in name:
                    env.update([name.split(":", 1)[1].split("=", 1)])
                p = subprocess.run([sys.executable, __file__, "run", mode, *kind, "--dashd-bin", dashd, "--txs",
                                    str(int(txs) // (1 if mode == "burst" else 2)), "--node-slice", node_cpus,
                                    "--aux-slice", aux, "--out", os.path.join(out, "nb")],
                                   env=env, capture_output=True, text=True)
                if p.returncode:
                    print(p.stdout[-3000:], p.stderr[-3000:])
                    raise SystemExit(f"{mode} {name}: rc {p.returncode}")
                d = json.load(open(file))
                got[mode, name].append(d)
                print(r, mode, name, {k: round(v, 3) for k, v in d.items() if isinstance(v, float)}, flush=True)
    for mode in modes:
        print(f"== {mode}")
        for name in nodes:
            runs = got[mode, name]
            row = {k: round(st.median(x[k] for x in runs), 3) for k in runs[0] if isinstance(runs[0][k], float)}
            row["cpu_ms"] = round(st.median(x["user_ms"] + x["sys_ms"] for x in runs), 3)
            row["tx_s"] = round(st.median(x["n"] / x.get("from_first_s", x["wall_s"]) for x in runs))
            print(f"{name:8}", row)
            print("        ", runs[-1]["threads"])
            stats = os.path.join(out, f"{mode}-{int(n) - 1}-{name}.json.lend".replace(":", "_"))
            if os.path.exists(stats):
                print("        ", open(stats).read().strip())
            if name != "dashd":
                base = got[mode, "dashd"]
                for k, f in {"cpu": lambda x: x["user_ms"] + x["sys_ms"], "wall": lambda x: x["wall_s"],
                             "from first": lambda x: x.get("from_first_s", x["wall_s"]),
                             "p50": lambda x: x.get("p50_ms", 1), "p95": lambda x: x.get("p95_ms", 1)}.items():
                    ratio = [f(a) / f(b) for a, b in zip(runs, base)]
                    print(f"         {k}/dashd {st.median(ratio):.2f} [{' '.join(f'{x:.2f}' for x in ratio)}]")
    print("M7-DONE")


if __name__ == "__main__":
    if sys.argv[1] == "run":
        sys.exit(one(sys.argv[2], sys.argv[3:]))
    rounds(*sys.argv[2:])
