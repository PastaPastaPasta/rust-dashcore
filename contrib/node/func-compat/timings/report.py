"""report.py: CPU time of a network's five masternodes for each InstantSend lock, less the idle network's, from OUT/*/result.json."""
import glob, json, math, os, re, statistics as st

runs = {}
for p in glob.glob(os.environ["OUT"] + "/*/result.json"):
    kind, r = re.fullmatch(r"load-(\w+)-(\d+)", p.split("/")[-2]).groups()
    runs[kind, int(r)] = {s["span"]: s for s in json.load(open(p))["samples"]}
both = sorted(r for k, r in runs if k == "dashd" and ("rust", r) in runs)


def ratio(pairs):
    logs = [math.log(b / a) for a, b in pairs]
    t = {2: 12.71, 3: 4.303, 4: 3.182, 5: 2.776, 6: 2.571}.get(len(logs), 2.45)
    h = t * st.stdev(logs) / math.sqrt(len(logs)) if len(logs) > 1 else float("nan")
    g = st.mean(logs)
    return f"{math.exp(g):.3f} [{math.exp(g - h):.3f}, {math.exp(g + h):.3f}]"


def row(name, get, digits):
    pairs = [(get(runs["dashd", r]), get(runs["rust", r])) for r in both]
    d, m = (st.median(x) for x in zip(*pairs))
    print(f"| {name} | {len(pairs)} | {d:.{digits}f} | {m:.{digits}f} | {ratio(pairs)} |")


idle = lambda run: sum(run["idle"]["cpu"]) / run["idle"]["seconds"]
print("| Five masternodes | runs | median dashd | median rdashd | rdashd / dashd [95%] |\n|---|---|---|---|---|")
row("idle, CPU ms a second", lambda run: 1000 * idle(run), 1)
for name in ("ten at once",):
    row(f"{name}: CPU ms a lock, less idle",
        lambda run: 1000 * (sum(run[name]["cpu"]) - idle(run) * run[name]["seconds"]) / run[name]["locks"], 2)
    row(f"{name}: CPU ms a lock, whole", lambda run: 1000 * sum(run[name]["cpu"]) / run[name]["locks"], 2)
    for key, what in (("waits", "all ten"), ("singles", "one lock")):
        for q in (.5, .9, .95):
            row(f"{name}: until {what}, {q:.0%} ms", lambda run: sorted(run[name][key])[int(q * len(run[name][key]))], 0)
everything = {k: sorted(w for r in both for w in runs[k, r]["ten at once"]["waits"]) for k in ("dashd", "rust")}
for ms in (300, 400, 500, 600, 800, 1000, 1200):
    print(f"batches over {ms} ms: dashd {sum(w > ms for w in everything['dashd'])}, rdashd {sum(w > ms for w in everything['rust'])} of {len(everything['dashd'])}")

print("\nCPU ms a lock by thread, five masternodes, median of the runs, idle included: dashd, rdashd")
for name in ("ten at once",):
    mean = {k: {} for k in ("dashd", "rust")}
    for k in mean:
        for t in {t for r in both for t in runs[k, r][name]["threads"]}:
            mean[k][t] = st.median(runs[k, r][name]["threads"].get(t, 0) / runs[k, r][name]["locks"] for r in both)
    top = sorted(mean["dashd"].keys() | mean["rust"].keys(), key=lambda t: -max(m.get(t, 0) for m in mean.values()))[:9]
    print(f"{name}: " + "; ".join(f"{t} {mean['dashd'].get(t, 0):.2f} / {mean['rust'].get(t, 0):.2f}" for t in top))
