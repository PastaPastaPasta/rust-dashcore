"""Metrics 14 to 17 on one runner: networks of dashd, of rdashd and of both, in turn. Only for measuring branches."""
import json, os, pathlib, re, subprocess, sys, time

ARGS = ("-dbcache=300 -par=0 -txindex=1 -blockfilterindex=1 -peerblockfilters=1 -persistmempool=0 -checkmempool=0 "
        "-checkblockindex=0 -discover=0 -debug=0 -parbls=0 -rpcthreads=16 -maxsigcachesize=32").split()
KINDS = ("dashd", "rust")
PLAN = json.loads((pathlib.Path(__file__).resolve().parent / "plan.json").read_text())


def rounded(value):
    if isinstance(value, float):
        return round(value, 2)
    if isinstance(value, list):
        return [rounded(v) for v in value]
    return {k: rounded(v) for k, v in value.items()} if isinstance(value, dict) else value


def shown(result):
    """What goes into the public log: the numbers, without the network's hashes."""
    samples = [{k: v for k, v in s.items() if k != "quorum"} if isinstance(s, dict) else s for s in result["samples"]]
    return json.dumps(rounded({**result, "samples": samples}), separators=(",", ":"))


def main(tree, rdashd, dashd, lib, out):
    here = pathlib.Path(__file__).resolve().parent
    bench = here.parents[3] / "node-bench"
    functional, begin, bad = tree / "src/test/functional", time.time(), 0
    model = re.search(r"model name\s*: (.*)", pathlib.Path("/proc/cpuinfo").read_text())
    print("TIMINGS cpus", os.cpu_count(), model[1] if model else "", json.dumps(PLAN), flush=True)
    for r, (cpus, burn) in enumerate(PLAN["load"], PLAN["first"]):
        pin = lambda: os.sched_setaffinity(0, sorted(os.sched_getaffinity(0))[:cpus])
        if time.time() - begin > 60 * PLAN["minutes"]:
            break
        kinds = PLAN["kinds"]
        for i in range(len(kinds)):
            kind = kinds[(i + r) % len(kinds)]
            run = out / f"load-{kind}-{r}"
            run.mkdir(parents=True, mode=0o700)
            env = {**os.environ, "RDASHD": str(rdashd), "DASHD": str(dashd), "RDASHD_NODES": {"dashd": "", "rust": "1-5"}[kind],
                   "LAT_SEED": str(r), "LAT_BASE": str(bench / "scripts/masternode-timings.py"),
                   "PYTHONDONTWRITEBYTECODE": "1", "PYTHONPATH": f"{functional}:{lib}:{bench}"}
            env.pop("RDASHD_STARTS", None)
            cmd = [sys.executable, "-u", str(here / "mixed_timings.py"), "--measure=load", f"--reps={10 * PLAN['batches']}",
                   f"--exchange={run}", f"--configfile={tree / 'src/test/config.ini'}", f"--tmpdir={run / 'net'}",
                   *(f"--node-arg={a}" for a in ARGS)]
            start = time.time()
            busy = [subprocess.Popen([sys.executable, "-c", "while True: pass"], preexec_fn=pin) for _ in range(burn)]
            with open(run / "log", "w") as log:
                try:
                    rc = subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=1500,
                                        preexec_fn=pin).returncode
                except subprocess.TimeoutExpired:
                    rc = 124
            for p in busy:
                p.kill()
                p.wait()
            print(f"TIMINGS {run.name} rc={rc} {time.time() - start:.0f}s on {cpus} CPUs, busy {burn}", flush=True)
            if (run / "result.json").exists():
                result = json.loads((run / "result.json").read_text())
                print(f"RESULT {run.name} {shown(result)}", flush=True)
            else:
                bad += 1
                last = "\n".join((run / "log").read_text(errors="replace").splitlines()[-15:])
                print(re.sub(r"[0-9a-f]{40,}", "<hash>", last), flush=True)
    subprocess.run([sys.executable, str(here / "report.py")], env={**os.environ, "OUT": str(out)})
    return 1 if bad else 0
