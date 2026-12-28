"""report.py: batches of ten InstantSend locks from OUT/*/result.json, one line for each network."""
import glob, json, os, re

for p in sorted(glob.glob(os.environ["OUT"] + "/*/result.json"), key=lambda p: (int(p.split("/")[-2].rsplit("-", 1)[1]), p)):
    s = {x["span"]: x for x in json.load(open(p))["samples"]}
    t, w = s["ten at once"], sorted(s["ten at once"]["waits"])
    idle = sum(s["idle"]["cpu"]) / s["idle"]["seconds"]
    print(f"{p.split('/')[-2]}: {len(w)} batches, {t['seconds']:.0f} s, over 1200 ms {100 * sum(x > 1200 for x in w) / len(w):.1f}%, "
          f"50/90/99% {w[len(w) // 2]:.0f} {w[int(.9 * len(w))]:.0f} {w[int(.99 * len(w))]:.0f} ms, "
          f"CPU ms a lock {1000 * (sum(t['cpu']) - idle * t['seconds']) / t['locks']:.2f}, idle {1000 * idle:.0f} ms/s")
    print("   threads, ms a lock: " + "; ".join(f"{k} {v / t['locks']:.2f}" for k, v in sorted(t["threads"].items(), key=lambda x: -x[1])[:12]))
