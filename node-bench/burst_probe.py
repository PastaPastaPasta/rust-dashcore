#!/usr/bin/env python3
"""A probe for a branch of its own, never for node/integration: where the CPU time of a burst of 2,000 transactions from
one peer goes, dashd against rdashd (built with frame pointers).

burst_probe.py ROUNDS DASHD RDASHD OUT     M7_NODE and M7_AUX: the CPUs of the node and of the rest
"""
import collections, concurrent.futures as cf, json, os, re, statistics as st, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
TXS = 2000
EVENTS = "instructions:u,instructions:k,cycles:u,cycles:k,task-clock,context-switches"


def once(name, node, dashd, out, **env):
    kind = ["--impl", "dashd"] if name == "dashd" else ["--impl", "rust", "--rust-bin", node]
    p = subprocess.run([sys.executable, f"{HERE}/m7_probe.py", "run", "burst", *kind, "--dashd-bin", dashd, "--txs", str(TXS),
                        "--node-slice", os.environ.get("M7_NODE", "0-1"), "--aux-slice", os.environ.get("M7_AUX", "2-3"),
                        "--out", f"{out}/nb"], env={**os.environ, "M7_OUT": f"{out}/run.json", **env}, capture_output=True, text=True)
    if p.returncode:
        raise SystemExit(f"{name}: rc {p.returncode}\n{p.stdout[-2000:]}{p.stderr[-2000:]}")


def threads(rounds, nodes, out):
    """perf stat for each thread, over 2.6 s with the burst in it; medians of the rounds, per transaction."""
    got = collections.defaultdict(list)
    for r in range(rounds):
        for name, node in list(nodes.items())[:: -1 if r % 2 else 1]:
            to = f"{out}/stat-{r}-{name}"
            hook = f"exec sudo -n $PERF stat --per-thread -x, -e {EVENTS} -p $1 -o {to} -- sleep 2.6"
            once(name, node, nodes["dashd"], out, M7_HOOK=hook, M7_HOOK_S="0.8")
            c = collections.Counter()
            for line in open(to):
                p = line.strip().split(",")
                if len(p) > 4 and p[1][:1].isdigit():
                    who = re.sub(r"\.\d+$", "", p[0].rsplit("-", 1)[0])
                    c[p[3], who] += float(p[1]) / TXS
                    c[p[3], "ALL"] += float(p[1]) / TXS
            for k, v in c.items():
                got[name, *k].append(v)
    for event in EVENTS.split(","):
        for name in nodes:
            row = {who: st.median(v) for (n, e, who), v in got.items() if n == name and e == event}
            print(f"{event:17} {name:7}", " ".join(f"{who} {v:.4g}" for who, v in sorted(row.items(), key=lambda x: -x[1])[:7])
                  or "not counted on this machine")


def stacks(file):
    """[(thread, period, [names, the innermost first])] of a recording."""
    got = []
    p = subprocess.Popen(["sudo", "-n", os.environ["PERF"], "script", "--no-inline", "-i", file, "-F", "comm,period,ip,sym"],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    for line in p.stdout:
        if m := re.match(r"\s+([0-9a-f]{4,16}) (.*)$", line):
            if got:
                got[-1][2].append(("K:" if int(m[1], 16) >= 1 << 63 else "") + m[2].strip())
        elif m := re.match(r"\s*(\S.*?)\s+(\d+)\s*$", line):
            got.append((m[1], int(m[2]), []))
    return got


def functions(rounds, nodes, out, event):
    for name, node in nodes.items():
        files = []
        for r in range(rounds):
            files.append(f"{out}/rec-{r}-{name}")
            once(name, node, nodes["dashd"], out, M7_PERF=files[-1], M7_PERF_ARGS=f"-e {event} -F 4900 --call-graph fp")
        with cf.ProcessPoolExecutor(2) as pool:
            all_ = [s for part in pool.map(stacks, files) for s in part]
        json.dump(all_, open(f"{out}/{name}.stacks.json", "w"))
        total = sum(p for _, p, _ in all_)
        print(f"== {name}: {len(all_)} samples; per cent of the node's CPU time in the burst")
        for thread in [t for t, _ in collections.Counter(c for c, _, _ in all_).most_common(4)]:
            mine = [(p, s) for c, p, s in all_ if c == thread]
            print(f"-- {thread}: {100 * sum(p for p, _ in mine) / total:.1f}%, in the kernel "
                  f"{100 * sum(p for p, s in mine if s and s[0].startswith('K:')) / total:.1f}%")
            for what, pick in ("with all it calls", set), ("alone", lambda s: s[:1]):
                c = collections.Counter()
                for p, s in mine:
                    for f in pick(s):
                        c[f] += p
                print(f"   {what}:")
                for f, v in c.most_common(70 if pick is set else 25):
                    if v > .008 * total or pick is not set and v > .003 * total:
                        print(f"   {100 * v / total:5.1f}% {f[:200]}")


def main(rounds, dashd, rdashd, out):
    os.makedirs(out, exist_ok=True)
    os.environ.setdefault("PERF", "perf")
    subprocess.run([sys.executable, f"{HERE}/m7_probe.py", "rounds", rounds, dashd, rdashd, f"{out}/plain", str(TXS)],
                   env=os.environ | {"M7_MODES": "burst"}, check=True)
    nodes = {"dashd": dashd, "rdashd": rdashd}
    threads(5, nodes, out)
    seen = subprocess.run(["sudo", "-n", os.environ["PERF"], "stat", "-x,", "-e", "cycles", "true"], capture_output=True, text=True).stderr
    functions(6, nodes, out, "cpu-clock" if "not" in seen else "cycles")
    print("BURST-DONE")


if __name__ == "__main__":
    main(*sys.argv[1:])
