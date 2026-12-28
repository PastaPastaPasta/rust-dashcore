#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: where a small template spends its time.

rl6_split.py ROUNDS DASHD RDASHD OUT [NODE_CPUS OTHER_CPUS]

Both nodes run with -debug=bench, whose CreateNewBlock() line gives the selection and the block check. Each round builds
templates after 6.1 s of idling ("idle"), then one after another under a mock time ("busy"), then asks for the cached one.
"""
import collections, json, math, os, re, socket, statistics as st, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
POOLS, CALLS = (100, 1000), 12
LINE = re.compile(rb"CreateNewBlock\(\) packages: ([0-9.]+)ms .*validity: ([0-9.]+)ms \(total ([0-9.]+)ms\)")
PARTS = "select check built reply_first reply_rest whole parse".split()
T95 = {2: 12.71, 3: 4.3, 4: 3.18, 5: 2.78, 6: 2.57, 7: 2.45}


class Raw:
    def __init__(self, rpc):
        rpc.getblockcount()
        self.s = socket.create_connection((rpc.host, rpc.port))
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.auth = rpc.headers["Authorization"]

    def template(self):
        body = json.dumps({"jsonrpc": "1.0", "id": 1, "method": "getblocktemplate", "params": []}).encode()
        req = (f"POST / HTTP/1.1\r\nHost: x\r\nAuthorization: {self.auth}\r\nContent-Type: application/json\r\n"
               f"Content-Length: {len(body)}\r\n\r\n").encode() + body
        t0 = time.perf_counter()
        self.s.sendall(req)
        buf = bytearray(self.s.recv(1 << 20))
        t1 = time.perf_counter()
        while b"\r\n\r\n" not in buf:
            buf += self.s.recv(1 << 20)
        at = buf.index(b"\r\n\r\n") + 4
        n = next(int(h.split(b":")[1]) for h in bytes(buf[:at]).split(b"\r\n") if h.lower().startswith(b"content-length"))
        while len(buf) < at + n:
            buf += self.s.recv(1 << 20)
        t2 = time.perf_counter()
        reply = json.loads(bytes(buf[at:]))
        t3 = time.perf_counter()
        assert reply["error"] is None, reply["error"]
        return reply["result"], [(b - a) * 1e3 for a, b in ((t0, t1), (t1, t2), (t2, t3))]


def one(pool):
    rows = collections.defaultdict(list)

    def work(ctx, a):
        def run(node):
            from nodebench import fixture
            txs = fixture.load_txs()
            node.rpc.batch([("sendrawtransaction", [t["hex"]]) for t in txs[:pool]])
            raw, extra, last, mock = Raw(node.rpc), iter(txs[-2 * CALLS - 2:]), None, int(time.time()) + 100
            log = open(os.path.join(node.cfg.datadir, "regtest", "debug.log"), "rb")
            for mode in ("idle", "busy"):
                for i in range(CALLS + (mode == "busy")):
                    node.rpc.sendrawtransaction(next(extra)["hex"])
                    if mode == "idle":
                        time.sleep(6.1)
                    else:
                        mock += 6
                        node.rpc.setmocktime(mock)
                    log.seek(0, 2)
                    result, (first, rest, parse) = raw.template()
                    assert result["longpollid"] != last, "a cached template"
                    last = result["longpollid"]
                    for _ in range(100):
                        at = log.tell()
                        if m := LINE.search(log.read()):
                            break
                        log.seek(at)
                        time.sleep(0.01)
                    select, check, built = map(float, m.groups())
                    if mode == "busy" and i == 0:
                        continue  # the first after the clock's jump
                    rows[mode].append([select, check, built, first - built, rest, first + rest, parse])
            for _ in range(CALLS):
                result, (first, rest, parse) = raw.template()
                assert result["longpollid"] == last, "a new template"
                rows["cached"].append([0, 0, 0, first, rest, first + rest, parse])
            with ctx.markers.work(call=0):
                pass
            return pool
        size = w.regtest_run(ctx, a, run)
        return {"ops": 1, "unit": "getblocktemplate", "inputs": w.fixture_inputs(mempool_txs=size)}

    from nodebench import cli, workloads as w
    w.WORKLOADS["gbt"] = (work, "in pieces")
    config = w.fixture_config
    w.fixture_config = lambda *a, **k: with_bench(config(*a, **k))
    rc = cli.main()
    json.dump(rows, open(os.environ["SPLIT_JSON"], "w"))
    return rc


def with_bench(cfg):
    cfg.extra = [*cfg.extra, "-debug=bench"]
    return cfg


def rounds(n, dashd, rdashd, out, cpus="0-1", aux="2-3"):
    import subprocess
    os.makedirs(out)
    got = collections.defaultdict(list)
    for r in range(int(n)):
        for node in ("dashd", "rust") if r % 2 == 0 else ("rust", "dashd"):
            kind = ["--impl", "dashd"] if node == "dashd" else ["--impl", "rust", "--rust-bin", rdashd]
            for pool in POOLS:
                to = f"{out}/{r}-{node}-{pool}"
                p = subprocess.run([sys.executable, __file__, "one", str(pool), "workload", "gbt", *kind, "--dashd-bin", dashd,
                                    "--node-slice", cpus, "--aux-slice", aux, "--out", to], capture_output=True, text=True,
                                   env=os.environ | {"SPLIT_JSON": to + ".rows"})
                if p.returncode:
                    print(p.stdout[-3000:], p.stderr[-3000:])
                    raise SystemExit(f"{node}: rc {p.returncode}")
                for mode, rows in json.load(open(to + ".rows")).items():
                    got[pool, mode, node].append([st.median(c) for c in zip(*rows, strict=True)])
        print(r, "done", flush=True)
    print("== ms, median of the rounds' medians: dashd, rdashd, difference [95%]")
    for pool, mode in ((p, m) for p in POOLS for m in ("idle", "busy", "cached")):
        for i, part in enumerate(PARTS):
            d, u = ([row[i] for row in got[pool, mode, node]] for node in ("dashd", "rust"))
            diff = [b - a for a, b in zip(d, u, strict=True)]
            half = T95.get(len(diff), 2.4) * st.stdev(diff) / math.sqrt(len(diff)) if len(diff) > 1 else 0
            print(f"{pool:5} {mode:7} {part:12} {st.median(d):8.2f} {st.median(u):8.2f}  {st.mean(diff):+.2f} "
                  f"[{st.mean(diff) - half:+.2f}, {st.mean(diff) + half:+.2f}]")
    print("RL6-DONE")


if sys.argv[1] == "one":
    size = int(sys.argv[2])
    sys.argv = ["run", *sys.argv[3:]]
    sys.exit(one(size))
rounds(*sys.argv[1:])
