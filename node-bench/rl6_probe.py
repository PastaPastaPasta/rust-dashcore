#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: RL6's metrics 6, 8, 9 and 13 in milliseconds and per
second, dashd against rdashd in turn on one runner.

rl6_probe.py template|calls|mix ROUNDS DASHD RDASHD OUT [NODE_CPUS OTHER_CPUS]
rl6_probe.py sigs ROUNDS BENCH_DASH DIR OUT      DIR: bls_core and onecheck of the release build
"""
import collections, csv, glob, json, math, os, statistics as st, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
CALLS = ("getblockchaininfo getbestblockhash getblockcount getblockhash getblockheader getblock_v0 getblock_v1 getblock_v2 "
         "getrawtransaction_v0 getrawtransaction_v1 gettxout getmempoolinfo getnetworkinfo getpeerinfo getaddressbalance "
         "getaddressutxos getaddresstxids masternode_count masternodelist protx_list quorum_list").split()
N = 1000
WORK = {"template": {"9-start": ["startup"], **{f"8-gbt{n}": ["gbt", "--gbt-mempool", str(n), "--gbt-calls", "12"]
                                               for n in (1000, 5000, 10000, 29000)}},
        "calls": {f"13-{c}": ["rpc", "--call", c, "--calls", str(N)] for c in CALLS}}
T95 = {2: 12.71, 3: 4.3, 4: 3.18, 5: 2.78, 6: 2.57, 7: 2.45, 8: 2.36, 9: 2.31}


def bench(args, impl, dashd, rdashd, cpus, aux, to):
    kind = ["--impl", "dashd"] if impl == "dashd" else ["--impl", "rust", "--rust-bin", rdashd]
    p = subprocess.run([f"{HERE}/run", *args, *kind, "--dashd-bin", dashd, "--node-slice", cpus, "--aux-slice", aux,
                        "--out", to], capture_output=True, text=True)
    if p.returncode:
        print(p.stdout[-3000:], p.stderr[-3000:])
        raise SystemExit(f"{args} {impl}: rc {p.returncode}")


def table(got, head, better="lower"):
    """got: {what: [{node: value}, one for each round]}"""
    print(f"== {head}; rdashd/dashd ({better} is better): geometric mean [95%], each round")
    for what, pairs in got.items():
        ratios = [p["rust"] / p["dashd"] for p in pairs]
        logs = [math.log(x) for x in ratios]
        m = st.mean(logs)
        half = T95.get(len(logs), 2.26) * st.stdev(logs) / math.sqrt(len(logs)) if len(logs) > 1 else float("nan")
        print(f"{what:36} {st.median(p['dashd'] for p in pairs):11.3f} {st.median(p['rust'] for p in pairs):11.3f}  "
              f"{math.exp(m):.3f} [{math.exp(m - half):.3f}, {math.exp(m + half):.3f}]  {' '.join(f'{x:.2f}' for x in ratios)}")


def percentile(values, q):  # as tools/rl6_report.py has it
    values = sorted(values)
    k = (len(values) - 1) * q / 100
    low = math.floor(k)
    return values[low] + (values[math.ceil(k)] - values[low]) * (k - low)


def report(keys):
    """One line for collect.py. keys: {the report's key: [{node: value}, one for each round]}"""
    print("RL6-JSON", json.dumps({k: {n: [p[i] for p in v] for n, i in (("dashd", "dashd"), ("rdashd", "rust"))}
                                  for k, v in keys.items()}))


def order(r):
    return ("dashd", "rust") if r % 2 == 0 else ("rust", "dashd")


def workloads(part, rounds, dashd, rdashd, out, cpus="0-1", aux="2-3"):
    os.makedirs(out)
    got, every = collections.defaultdict(list), collections.defaultdict(list)
    keys = collections.defaultdict(list)
    for r in range(int(rounds)):
        for what, args in WORK[part].items():
            pair, calls = {}, {}
            for node in order(r):
                to = f"{out}/{what}-{r}-{node}"
                bench(["workload", *args, "--json", to + ".json"], node, dashd, rdashd, cpus, aux, to)
                run = json.load(open(to + ".json"))
                if args[0] == "gbt" and run["inputs"]["mempool_txs"] != int(args[2]) + int(args[4]):
                    raise SystemExit(f"{what}: the fixture gave {run['inputs']['mempool_txs']} transactions only")
                marks = run["markers"]
                begin, end = ([m["mono"] for m in marks if m["event"] == e] for e in ("begin", "end"))
                ms = [(b - a) * 1e3 / (N if part == "calls" else 1) for a, b in zip(begin, end, strict=True)]
                every[what, node] += ms
                calls[node] = ms
                pair[node] = st.mean(ms)
            got[what].append(pair)
            if part == "calls":
                keys[f"{what} ms/op"].append(pair)
            else:
                keys[f"{what} ms"].append({n: st.median(v) for n, v in calls.items()})
            if what.startswith("8-"):
                keys[f"{what} p95 ms"].append({n: percentile(v, 95) for n, v in calls.items()})
            print(r, what, {n: round(v, 4) for n, v in pair.items()}, flush=True)
    table(got, "ms for one, mean of each run: dashd, rdashd (medians of the rounds)")
    if part == "calls":
        table({k: [{n: 1e3 / x for n, x in p.items()} for p in v] for k, v in got.items()}, "calls/s, one caller", "higher")
    else:
        print("== p50 and p95 in ms over all starts or templates")
        for what in WORK[part]:
            row = {n: sorted(every[what, n]) for n in ("dashd", "rust")}
            print(f"{what:12}", " | ".join(f"{n} {st.median(v):.2f}, {v[max(0, -(-95 * len(v) // 100) - 1)]:.2f} of {len(v)}"
                                          for n, v in row.items()))
    report(keys)


def mix(rounds, dashd, rdashd, out, cpus="0-1", aux="2-3"):
    """node-bench's rpc-regtest: each call's latency, and six calls with 1, 16 and 64 callers for 5 s."""
    os.makedirs(out)
    got = collections.defaultdict(list)
    for r in range(int(rounds)):
        pair = {}
        for node in order(r):
            to = f"{out}/{r}-{node}"
            bench(["run", "rpc-regtest", "--clients", "1,16,64"], node, dashd, rdashd, cpus, aux, to)
            pair[node] = json.load(open(max(glob.glob(to + "/*.json"), key=os.path.getsize)))["metrics"]
        for what in pair["dashd"]:
            if what.startswith("rpc_"):
                got[what].append({n: m[what]["value"] for n, m in pair.items()})
        print(r, "done", flush=True)
    for end, head, better in ((("_p99_ms",), "p99 in ms, one caller", "lower"), (("_ms",), "p50 in ms, one caller", "lower"),
                              (("_c1", "_c16", "_c64"), "calls/s with 1, 16 and 64 callers", "higher")):
        rows = {k: v for k, v in got.items() if k.endswith(end) and not (end == ("_ms",) and "_p99" in k)}
        table(rows, head, better)
    report({f"13-{c} p50 ms": got[f"rpc_{c}_ms"] for c in CALLS})


def sigs(rounds, core, ours, out, cpu="2"):
    os.makedirs(out)
    pin = ["taskset", "-c", cpu]

    def of_core(name, per_op, tag):
        path = f"{out}/{tag}.csv"
        subprocess.run([*pin, core, f"-filter={name}", "-min-time=3000", f"-output-csv={path}"], check=True,
                       stdout=subprocess.DEVNULL)
        return per_op / float(next(csv.DictReader(open(path), skipinitialspace=True))["median"])

    def bls(name, per_op, tag):
        home = f"{out}/{tag}"
        subprocess.run([*pin, f"{ours}/bls_core", "--bench", f"^bls_core/{name}$", "--measurement-time", "3",
                        "--warm-up-time", "1"], check=True, stdout=subprocess.DEVNULL, env=os.environ | {"CRITERION_HOME": home})
        ns = json.load(open(f"{home}/bls_core/{name}/new/estimates.json"))["median"]["point_estimate"]
        return per_op * 1e9 / ns

    def ecdsa(*_):
        def run(n):
            start = time.perf_counter()
            subprocess.run([*pin, f"{ours}/onecheck", "uncompressed", str(n)], check=True)
            return time.perf_counter() - start
        few = run(1000)  # start and keys, taken off
        return 30000 / (run(31000) - few)

    got = collections.defaultdict(list)
    for r in range(int(rounds)):
        for name, per_op in {"ECDSAVerify": 1, "BLS_Verify_Normal": 1, "BLS_Verify_LargeBlock1000": 1000,
                             "BLS_Verify_LargeAggregatedBlock1000": 1000}.items():
            f = {"dashd": of_core, "rust": ecdsa if name == "ECDSAVerify" else bls}
            got[name].append({n: f[n](name, per_op, f"{r}-{name}-{n}") for n in order(r)})
            print(r, name, {n: round(v) for n, v in got[name][-1].items()}, flush=True)
    table(got, "checks/s: dashd, rdashd", "higher")
    report(got)


part, args = sys.argv[1], sys.argv[2:]
{"mix": mix, "sigs": sigs}.get(part, lambda *a: workloads(part, *a))(*args)
print("RL6-DONE")
