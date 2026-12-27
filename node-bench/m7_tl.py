#!/usr/bin/env python3
"""tl.py TRACE [show N]: what each of the node's threads does for one lone transaction (scheduler events).

A run: a thread is woken (sched_waking), gets a CPU (switch in) and gives it up (switch out). A cycle starts when the
peer's inv has woken the socket thread and ends with the wake of the peer by the pong."""
import re, statistics as st, sys
from collections import Counter, defaultdict
NODE = {"net": "net", "d-net": "net", "msghand": "msg", "d-msghand": "msg", "dashd-v": "V", "dashd-signals": "sig", "d-scheduler": "sig", "python3": "peer"}
SW = re.compile(r"\[(\d+)\] \S+ +([\d.]+): sched_switch: prev_comm=(.*?) prev_pid=(\d+) .*? ==> next_comm=(.*?) next_pid=(\d+)")
WK = re.compile(r"^ *(.*?)-(\d+) +\[(\d+)\] \S+ +([\d.]+): sched_waking: comm=(.*?) pid=(\d+)")
woken, on, runs = {}, {}, []
for line in open(sys.argv[1]):
    m = SW.search(line)
    if m:
        t = float(m[2]) * 1e6
        if m[3] in NODE and m[4] in on:
            runs.append((NODE[m[3]], m[4], woken.pop((m[4], "run"), None), on.pop(m[4]), t))
        if m[5] in NODE:
            on[m[6]] = t
            if m[6] in woken:
                woken[m[6], "run"] = woken.pop(m[6])
        continue
    m = WK.search(line)
    if m and m[5] in NODE and m[6] not in on:
        woken.setdefault(m[6], (float(m[4]) * 1e6, NODE.get(m[1], "-")))
runs.sort(key=lambda r: r[3])
# drop runs whose wake is unknown (preempted): keep them, marked
idx = [i for i, r in enumerate(runs) if r[0] == "V"] if any(r[0] == "V" for r in runs) else None
if len(sys.argv) > 2:
    a = len(runs) // 2; t0 = runs[a][3]
    for r in runs[a:a + int(sys.argv[3])]:
        w = r[2]
        print(f"{r[0]:5}{r[1]:>9} woken {w[0] - t0 if w else float('nan'):9.0f} by {w[1] if w else '?':5} on {r[3] - t0:9.0f}  off {r[4] - t0:9.0f}  ran {r[4] - r[3]:6.0f}")

def phases():
    """Medians in us over the lone transactions of the middle 80%."""
    got = defaultdict(list)
    names = [r[0] for r in runs]
    for i, r in enumerate(runs):
        if r[0] != "msg" or not r[2]:
            continue
        after = [x for x in runs[i + 1:i + 9] if x[2] and r[3] <= x[2][0] <= r[4] + 1]
        if not any(x[0] in ("V", "sig") for x in after) and r[2][1] == "net":
            out = next((x for x in after if x[0] == "net"), None)
            told = next((x for x in reversed(runs[max(0, i - 8):i]) if x[0] == "net" and x[3] <= r[2][0] <= x[4] + 1), None)
            if out and told:
                got["INV net: on -> wakes msg"].append(r[2][0] - told[3])
                got["INV msg: woken -> on"].append(r[3] - r[2][0])
                got["INV msg: on -> wakes net with the getdata"].append(out[2][0] - r[3])
                got["INV msg: whole run"].append(r[4] - r[3])
                got["INV net: woken -> on"].append(out[3] - out[2][0])
                got["INV net: whole run of the getdata"].append(out[4] - out[3])
        rust = names.count("V") > len(names) / 20
        nxt = [x for x in runs[i + 1:i + 9]]
        if rust:
            v = next((x for x in nxt if x[0] == "V" and x[2] and r[3] <= x[2][0] <= r[4] + 1), None)
            if not v:
                continue
            back = next((x for x in nxt if x[0] == "msg" and x[2]), None)
            pong_from = back[2][0] if back and back[2][1] == "V" and back[2][0] <= v[4] + 1 else None
            last = back if pong_from else r
            pong = next((x for x in nxt if x[0] == "net" and x[2] and x[2][1] == "msg" and x[2][0] >= (back or r)[3]), None)
            if not pong or not pong_from:
                continue
            got["msg: on -> wakes V"].append(v[2][0] - r[3])
            got["V: woken -> on"].append(v[3] - v[2][0])
            got["V: on -> wakes msg"].append(pong_from - v[3])
            got["msg: woken -> on again"].append(back[3] - pong_from)
            got["msg: on again -> wakes net"].append(pong[2][0] - back[3])
        else:
            s = next((x for x in nxt if x[0] == "sig" and x[2] and r[3] <= x[2][0] <= r[4]), None)
            pong = next((x for x in nxt if x[0] == "net" and x[2] and x[2][1] == "msg" and x[2][0] >= r[3]), None)
            if not s or not pong:
                continue
            got["msg: on -> wakes the scheduler"].append(s[2][0] - r[3])
            got["msg: that -> wakes net"].append(pong[2][0] - s[2][0])
        prev = next((x for x in reversed(runs[max(0, i - 8):i]) if x[0] == "net" and x[3] <= r[2][0] <= x[4] + 1), None)
        if prev and prev[2]:
            got["net: woken by the tx -> on"].append(prev[3] - prev[2][0])
            got["net: on -> wakes msg"].append(r[2][0] - prev[3])
        got["msg: woken -> on"].append(r[3] - r[2][0])
        got["TOTAL msg woken -> wakes net with the pong"].append(pong[2][0] - r[2][0])
    for k, v in got.items():
        v.sort()
        print(f"  {k:46} n {len(v):5}  p25 {v[len(v) // 4]:6.0f}  p50 {v[len(v) // 2]:6.0f}  p75 {v[len(v) * 3 // 4]:6.0f}")
    print("  runs", dict(Counter(names)))


phases()
