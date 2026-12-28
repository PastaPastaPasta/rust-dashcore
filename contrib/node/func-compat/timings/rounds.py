"""Metrics 14 to 17 on one runner: networks of dashd, of rdashd and of both, in turn. Only for measuring branches."""
import json, os, shutil, pathlib, re, subprocess, sys, time

ARGS = ("-dbcache=300 -par=0 -txindex=1 -blockfilterindex=1 -peerblockfilters=1 -persistmempool=0 -checkmempool=0 "
        "-checkblockindex=0 -discover=0 -debug=instantsend -debug=llmq-sigs -debug=llmq -logtimemicros=1 -parbls=0 -rpcthreads=16 -maxsigcachesize=32").split()
KINDS = ("dashd", "rust")
REPS = {"load": 750}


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


def main(tree, rdashd, dashd, lib, out, rounds=60, minutes=115):
    here = pathlib.Path(__file__).resolve().parent
    bench = here.parents[3] / "node-bench"
    burn = [subprocess.Popen([sys.executable, "-c", "while True: pass"]) for _ in range(int(os.environ.get("BURN", 3 * os.cpu_count())))]
    functional, begin, bad = tree / "src/test/functional", time.time(), 0
    model = re.search(r"model name\s*: (.*)", pathlib.Path("/proc/cpuinfo").read_text())
    print("TIMINGS cpus", os.cpu_count(), model[1] if model else "", flush=True)
    for r in range(1, rounds + 1):
        if time.time() - begin > 60 * minutes:
            break
        for measure, reps in REPS.items():
            for i in range(len(KINDS)):
                kind = KINDS[(i + r) % len(KINDS)]
                mask = {"mixed": "1,3,5" if r % 2 else "2,4", "dashd": "", "rust": "1-5"}[kind]
                name = f"{measure}-{kind}-{r}"
                run = out / name
                run.mkdir(parents=True, mode=0o700)
                env = {**os.environ, "RDASHD": str(rdashd), "DASHD": str(dashd), "RDASHD_NODES": mask, "LAT_SEED": str(r),
                       "LAT_BASE": str(bench / "scripts/masternode-timings.py"), "PYTHONDONTWRITEBYTECODE": "1",
                       "PYTHONPATH": f"{functional}:{lib}:{bench}"}
                env.pop("RDASHD_STARTS", None)
                cmd = [sys.executable, "-u", str(here / "mixed_timings.py"), f"--measure={measure}", f"--reps={reps}",
                       f"--exchange={run}", f"--configfile={tree / 'src/test/config.ini'}", f"--tmpdir={run / 'net'}",
                       *(f"--node-arg={a}" for a in ARGS)]
                start = time.time()
                with open(run / "log", "w") as log:
                    try:
                        rc = subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=1200).returncode
                    except subprocess.TimeoutExpired:
                        rc = 124
                print(f"TIMINGS {name} rc={rc} {time.time() - start:.0f}s load {os.getloadavg()[0]:.1f}", flush=True)
                if (run / "result.json").exists():
                    spans = json.loads((run / "result.json").read_text())["samples"]
                    print(f"RESULT {name} every lock; longest wait ms", [round(max(s["waits"])) for s in spans], flush=True)
                    shutil.rmtree(run / "net", ignore_errors=True)
                else:
                    bad += 1
                    lines = (run / "log").read_text(errors="replace").splitlines()
                    told = [x for x in lines if "LOST" in x or x.startswith("TRACE")] + lines[-12:]
                    print(re.sub(r"([0-9a-f]{8})[0-9a-f]{32,}", r"\1..", "\n".join(told)), flush=True)
    for b in burn:
        b.kill()
    return 1 if bad else 0
