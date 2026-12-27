#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: metrics 8, 9 and 13 on the regtest fixture, dashd
against rdashd in turn on a quiet runner.

PART=89|13 vs241_probe.py ROUNDS DASHD RDASHD OUT [NODE_CPUS OTHER_CPUS]
"""
import collections, json, math, os, statistics as st, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
CALLS = ("getblockchaininfo getbestblockhash getblockcount getblockhash getblockheader getblock_v0 getblock_v1 getblock_v2 "
         "getrawtransaction_v0 getrawtransaction_v1 gettxout getmempoolinfo getnetworkinfo getpeerinfo getaddressbalance "
         "getaddressutxos getaddresstxids masternode_count masternodelist protx_list quorum_list").split()
WORK = {"9-start": ["startup"], **{f"8-gbt{n}": ["gbt", "--gbt-mempool", str(n), "--gbt-calls", os.environ.get("GBT_CALLS", "12")]
                                  for n in (1000, 5000, 10000, 29000)},
        **{f"13-{c}": ["rpc", "--call", c, "--calls", os.environ.get("CALLS", "1000")] for c in CALLS}}

PARTS = {"89": ("8", "9"), "8": ("8",), "13": ("13",)}[os.environ["PART"]]


def run(node, what, r, dashd, rdashd, out, cpus, aux):
    to = f"{out}/{what}-{r}-{node}"
    kind = ["--impl", "dashd"] if node == "dashd" else ["--impl", "rust", "--rust-bin", rdashd]
    p = subprocess.run([f"{HERE}/run", "workload", *WORK[what], *kind, "--dashd-bin", dashd,
                        "--node-slice", cpus, "--aux-slice", aux, "--out", to, "--json", to + ".json"], capture_output=True, text=True)
    if p.returncode:
        print(p.stdout[-3000:], p.stderr[-3000:])
        raise SystemExit(f"{what} {node}: rc {p.returncode}")
    marks = json.load(open(to + ".json"))["markers"]
    begin, end = ([m["mono"] for m in marks if m["event"] == e] for e in ("begin", "end"))
    ms = [(b - a) * 1e3 for a, b in zip(begin, end, strict=True)]
    if len(ms) > 1:
        print("   ", what, node, " ".join(f"{x:.1f}" for x in ms), flush=True)
    return st.mean(ms)


def main(rounds, dashd, rdashd, out, cpus="0-1", aux="2-3"):
    os.makedirs(out)
    got = collections.defaultdict(list)
    for r in range(int(rounds)):
        for what in [w for w in WORK if w.split("-")[0] in PARTS]:
            ms = {n: run(n, what, r, dashd, rdashd, out, cpus, aux) for n in (("dashd", "rust") if r % 2 == 0 else ("rust", "dashd"))}
            got[what].append(ms)
            print(r, what, {n: round(v, 1) for n, v in ms.items()}, flush=True)
    print("== ms of the marked work: dashd, rdashd (medians); rdashd/dashd: geometric mean [95%], each round")
    for what, pairs in got.items():
        ratios = [p["rust"] / p["dashd"] for p in pairs]
        logs = [math.log(x) for x in ratios]
        m, t = st.mean(logs), {2: 12.71, 3: 4.3, 4: 3.18, 5: 2.78, 6: 2.57, 7: 2.45, 8: 2.36, 9: 2.31}.get(len(logs), 2.26)
        half = t * st.stdev(logs) / math.sqrt(len(logs)) if len(logs) > 1 else float("nan")
        print(f"{what:26} {st.median(p['dashd'] for p in pairs):9.1f} {st.median(p['rust'] for p in pairs):9.1f}  "
              f"{math.exp(m):.3f} [{math.exp(m - half):.3f}, {math.exp(m + half):.3f}]  {' '.join(f'{x:.2f}' for x in ratios)}")
    print("VS241-DONE")


main(*sys.argv[1:])
