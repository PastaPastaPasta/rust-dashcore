#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: RL6's metrics 6, 8, 9 and 13 in milliseconds and per
second, dashd against rdashd in turn on one runner.

rl6_probe.py template|calls|mix ROUNDS DASHD RDASHD OUT [NODE_CPUS OTHER_CPUS]
rl6_probe.py sigs ROUNDS BENCH_DASH DIR OUT      DIR: bls_core and onecheck of the release build

Beside the times it gives each node's CPU time and thread switches (DEC-3635). For a start they cover the whole
process, else the measured calls alone. A thread that ends within a measured call takes its switches along.
rl6_probe.py node ARGUMENTS                      node-bench's run with these counts, for the parts above
"""
import collections, csv, glob, json, math, os, resource, statistics as st, subprocess, sys, time
from functools import partial

HERE = os.path.dirname(os.path.abspath(__file__))
CALLS = ("getblockchaininfo getbestblockhash getblockcount getblockhash getblockheader getblock_v0 getblock_v1 getblock_v2 "
         "getrawtransaction_v0 getrawtransaction_v1 gettxout getmempoolinfo getnetworkinfo getpeerinfo getaddressbalance "
         "getaddressutxos getaddresstxids masternode_count masternodelist protx_list quorum_list").split()
N = 1000
WORK = {"template": {"9-start": ["startup"], **{f"8-gbt{n}": ["gbt", "--gbt-mempool", str(n), "--gbt-calls", "12"]
                                               for n in (1000, 5000, 10000, 29000)}},
        "calls": {f"13-{c}": ["rpc", "--call", c, "--calls", str(N)] for c in CALLS}}
T95 = {2: 12.71, 3: 4.3, 4: 3.18, 5: 2.78, 6: 2.57, 7: 2.45, 8: 2.36, 9: 2.31}


def spent(pid):
    """(CPU ms, thread switches) of the running process so far."""
    switches = 0
    for path in glob.glob(f"/proc/{pid}/task/*/status"):
        try:
            switches += sum(int(line.split()[1]) for line in open(path) if "ctxt_switches" in line)
        except (FileNotFoundError, ProcessLookupError):
            pass
    return time.clock_gettime(~pid << 3 | 2) * 1e3, switches  # the kernel's id of a process's CPU clock


def children():
    """As spent, of all the programs that have ended."""
    u = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (u.ru_utime + u.ru_stime) * 1e3, u.ru_nvcsw + u.ru_nivcsw


def node_bench(argv):
    """node-bench's run, with `spent` in the markers around measured work and, for the calls of rpc-regtest, in the
    file RL6_CALLS."""
    sys.path.insert(0, HERE)
    import random
    from nodebench import fixture, impls, load, workloads
    from nodebench.cli import main
    now, start, mark, sequential = {}, impls.Node.start, workloads.Markers.mark, load.run_sequential

    def started(node):
        start(node)
        now["pid"] = node.proc.pid
        return node

    def marked(markers, event, **kw):
        if event == "spawn":
            now["spawn"] = children()
        elif event == "begin":
            kw["spent"] = spent(now["pid"])
        mark(markers, event, **kw)
        if event == "end":
            try:
                markers.events[-1]["spent"] = spent(now["pid"])
            except OSError:  # the measured work was the node's whole life
                pass
        elif event == "exit":
            markers.events[-1]["life"] = [b - a for a, b in zip(now["spawn"], children())]

    def counted(rpc, calls):
        before = spent(now["pid"])
        lat = sequential(rpc, calls)
        with open(os.environ["RL6_CALLS"], "a") as f:
            took = [(b - a) / len(calls) for a, b in zip(before, spent(now["pid"]))]
            f.write(json.dumps([calls[0][0], calls[0][1], len(calls), took]) + "\n")
        return lat

    def rpc(ctx, a):
        """The rpc workload, after as many calls that aren't measured and a pause: the first reads of the address index
        make rdashd's database compact it once."""
        def work(node):
            heights = list(range(1, fixture.load_meta()["height"] + 1))
            args = workloads.build_workload(node.rpc, heights, random.Random(42), True)[a.call]
            calls = [args[i % len(args)] for i in range(a.calls)]
            for m, p in calls:
                node.rpc.call(m, *p)
            time.sleep(3)
            with ctx.markers.work():
                for m, p in calls:
                    node.rpc.call(m, *p)

        workloads.regtest_run(ctx, a, work, addressindex=True)
        return {"ops": a.calls, "unit": f"rpc {a.call}", "inputs": workloads.fixture_inputs(call=a.call)}

    workloads.WORKLOADS["rpc"] = (rpc, "after a warm-up")
    impls.Node.start, workloads.Markers.mark = started, marked
    if "RL6_CALLS" in os.environ:
        load.run_sequential = counted
    return main(argv)


def bench(args, impl, dashd, rdashd, cpus, aux, to):
    # RL6_OLD: another rdashd in dashd's place, to compare two builds.
    old = os.environ.get("RL6_OLD")
    kind = ["--impl", "dashd"] if impl == "dashd" and not old else ["--impl", "rust", "--rust-bin", old if impl == "dashd" else rdashd]
    p = subprocess.run([sys.executable, os.path.abspath(__file__), "node", *args, *kind, "--dashd-bin", dashd, "--node-slice", cpus, "--aux-slice", aux,
                        "--out", to], capture_output=True, text=True,
                       env=os.environ | ({"RL6_CALLS": to + ".calls"} if args[0] == "run" else {}))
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
            pair, calls, cost = {}, {}, {}
            for node in order(r):
                to = f"{out}/{what}-{r}-{node}"
                bench(["workload", *args, "--json", to + ".json"], node, dashd, rdashd, cpus, aux, to)
                run = json.load(open(to + ".json"))
                if args[0] == "gbt" and run["inputs"]["mempool_txs"] != int(args[2]) + int(args[4]):
                    raise SystemExit(f"{what}: the fixture gave {run['inputs']['mempool_txs']} transactions only")
                marks = run["markers"]
                begin, end = ([m["mono"] for m in marks if m["event"] == e] for e in ("begin", "end"))
                ms = [(b - a) * 1e3 / (N if part == "calls" else 1) for a, b in zip(begin, end, strict=True)]
                life = next(m["life"] for m in marks if m["event"] == "exit")
                spans = [m["spent"] for m in marks if m["event"] in ("begin", "end") and "spent" in m]
                cost[node] = life if what == "9-start" else [
                    sum(b[i] - a[i] for a, b in zip(spans[::2], spans[1::2], strict=True)) / (len(ms) * (N if part == "calls" else 1))
                    for i in (0, 1)]
                every[what, node] += ms
                calls[node] = ms
                pair[node] = st.mean(ms)
            got[what].append(pair)
            for i, unit in enumerate(("cpu ms", "switches")):
                keys[f"{what} {unit}{'/op' if part == 'calls' else ''}"].append({n: v[i] for n, v in cost.items()})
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
    costs(keys)
    report(keys)


def costs(keys):
    rows = {k: v for k, v in keys.items() if " cpu ms" in k or " switches" in k}
    print("== CPU time in ms and thread switches, medians of the rounds: dashd, rdashd")
    for k, v in rows.items():
        print(f"{k:42} {st.median(p['dashd'] for p in v):11.4f} {st.median(p['rust'] for p in v):11.4f}")


def mix(rounds, dashd, rdashd, out, cpus="0-1", aux="2-3"):
    """node-bench's rpc-regtest: each call's latency, and six calls with 1, 16 and 64 callers for 5 s."""
    os.makedirs(out)
    got, keys = collections.defaultdict(list), collections.defaultdict(list)
    for r in range(int(rounds)):
        pair, cost = {}, {}
        for node in order(r):
            to = f"{out}/{r}-{node}"
            bench(["run", "rpc-regtest", "--clients", "1,16,64"], node, dashd, rdashd, cpus, aux, to)
            pair[node] = json.load(open(max(glob.glob(to + "/*.json"), key=os.path.getsize)))["metrics"]
            lines = [json.loads(line) for line in open(to + ".calls")]
            names = [k[4:-3] for k in pair[node] if k.startswith("rpc_") and k.endswith("_ms") and "_p99" not in k]
            if len(lines) != 2 * len(names):  # each call has a run that warms it up first
                raise SystemExit(f"{len(lines)} runs for {len(names)} calls")
            cost[node] = dict(zip(names, (line[3] for line in lines[1::2])))
        for what in pair["dashd"]:
            if what.startswith("rpc_"):
                got[what].append({n: m[what]["value"] for n, m in pair.items()})
        for c in CALLS:
            for i, unit in enumerate(("cpu ms/op", "switches/op")):
                keys[f"13-{c} mix {unit}"].append({n: v[c][i] for n, v in cost.items()})
        print(r, "done", flush=True)
    for end, head, better in ((("_p99_ms",), "p99 in ms, one caller", "lower"), (("_ms",), "p50 in ms, one caller", "lower"),
                              (("_c1", "_c16", "_c64"), "calls/s with 1, 16 and 64 callers", "higher")):
        rows = {k: v for k, v in got.items() if k.endswith(end) and not (end == ("_ms",) and "_p99" in k)}
        table(rows, head, better)
    costs(keys)
    report({f"13-{c} p50 ms": got[f"rpc_{c}_ms"] for c in CALLS} | keys)


def sigs(rounds, core, ours, out, cpu="2"):
    os.makedirs(out)
    pin = ["taskset", "-c", cpu]

    def of_core(name, per_op, tag):
        path = f"{out}/{tag}.csv"
        subprocess.run([*pin, core, f"-filter={name}", "-min-time=3000", f"-output-csv={path}"], check=True,
                       stdout=subprocess.DEVNULL)
        return per_op / float(next(csv.DictReader(open(path), skipinitialspace=True))["median"])

    def bls(ours, name, per_op, tag):
        home = f"{out}/{tag}"
        subprocess.run([*pin, f"{ours}/bls_core", "--bench", f"^bls_core/{name}$", "--measurement-time", "3",
                        "--warm-up-time", "1"], check=True, stdout=subprocess.DEVNULL, env=os.environ | {"CRITERION_HOME": home})
        ns = json.load(open(f"{home}/bls_core/{name}/new/estimates.json"))["median"]["point_estimate"]
        return per_op * 1e9 / ns

    def ecdsa(ours, *_):
        def run(n):
            start = time.perf_counter()
            subprocess.run([*pin, f"{ours}/onecheck", "uncompressed", str(n)], check=True)
            return time.perf_counter() - start
        few = run(1000)  # start and keys, taken off
        return 30000 / (run(31000) - few)

    got, keys = collections.defaultdict(list), collections.defaultdict(list)
    for r in range(int(rounds)):
        for name, per_op in {"ECDSAVerify": 1, "BLS_Verify_Normal": 1, "BLS_Verify_LargeBlock1000": 1000,
                             "BLS_Verify_LargeAggregatedBlock1000": 1000}.items():
            check = ecdsa if name == "ECDSAVerify" else bls
            f = {"dashd": partial(check, core) if os.path.isdir(core) else of_core, "rust": partial(check, ours)}
            rates, cost = {}, {}
            for n in order(r):
                before, begin = children(), time.perf_counter()
                rates[n] = f[n](name, per_op, f"{r}-{name}-{n}")
                wall = (time.perf_counter() - begin) * 1e3
                cpu_ms, switches = (b - a for a, b in zip(before, children()))
                # A check's time, less the share in which the program didn't run.
                cost[n] = 1e3 / rates[n] * min(1, cpu_ms / wall), switches / wall * 1e3
            got[name].append(rates)
            for i, unit in enumerate(("cpu ms/op", "switches/s")):
                keys[f"{name} {unit}"].append({n: v[i] for n, v in cost.items()})
            print(r, name, {n: round(v) for n, v in got[name][-1].items()}, flush=True)
    table(got, "checks/s: dashd, rdashd", "higher")
    costs(keys)
    report(got | keys)


if __name__ == "__main__":  # rpc-regtest's callers are processes that load this file again
    part, args = sys.argv[1], sys.argv[2:]
    if part == "node":
        sys.exit(node_bench(args))
    {"mix": mix, "sigs": sigs}.get(part, lambda *a: workloads(part, *a))(*args)
    print("RL6-DONE")
