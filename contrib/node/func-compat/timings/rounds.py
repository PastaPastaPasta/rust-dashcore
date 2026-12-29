"""Metrics 14 to 17 on one runner: networks of dashd, of rdashd and of both, in turn. Only for measuring branches."""
import hashlib, json, os, pathlib, re, subprocess, sys, time

ARGS = ("-dbcache=300 -par=0 -txindex=1 -blockfilterindex=1 -peerblockfilters=1 -persistmempool=0 -checkmempool=0 "
        "-checkblockindex=0 -discover=0 -debug=0 -parbls=0 -rpcthreads=16 -maxsigcachesize=32").split()
KINDS = ("mixed", "dashd", "rust")
REPS = {"dkg": 10, "chainlock": 60, "recsig": 200, "islock": 200}


# RL6 measures against the newest published v24.1 build; the test pin stays where it is.
RELEASE = "24.1.0-rc.4"
DASHD_SHA256 = "38f63867dc4b178e7930e67d66fd10759f2dddb887b30c8812b21ae9891281a1"


def release_dashd(repo):
    """RELEASE's dashd, fetched and checked by the repository's own script."""
    cache = pathlib.Path(os.environ.get("CACHE_DIR", pathlib.Path.home() / ".rust-dashcore-test"))
    subprocess.run([sys.executable, str(repo / "contrib/setup-dashd.py")], check=True, stdout=subprocess.DEVNULL,
                   env={**os.environ, "DASHVERSION": RELEASE, "CACHE_DIR": str(cache)})
    dashd = cache / f"dashcore-{RELEASE}/bin/dashd"
    if hashlib.sha256(dashd.read_bytes()).hexdigest() != DASHD_SHA256:
        sys.exit(f"{dashd} is not the checked {RELEASE} build")
    print("TIMINGS dashd", subprocess.run([dashd, "-version"], capture_output=True, text=True).stdout.splitlines()[0], flush=True)
    return dashd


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


def main(tree, rdashd, dashd, lib, out, first=7, rounds=6, minutes=115):
    here = pathlib.Path(__file__).resolve().parent
    bench = here.parents[3] / "node-bench"
    dashd = release_dashd(here.parents[3])
    functional, begin, bad = tree / "src/test/functional", time.time(), 0
    model = re.search(r"model name\s*: (.*)", pathlib.Path("/proc/cpuinfo").read_text())
    print("TIMINGS cpus", os.cpu_count(), model[1] if model else "", flush=True)
    for r in range(first, first + rounds):
        if time.time() - begin > 60 * minutes:
            break
        for measure, reps in REPS.items():
            for i in range(3):
                kind = KINDS[(i + r) % 3]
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
                        rc = subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=600).returncode
                    except subprocess.TimeoutExpired:
                        rc = 124
                print(f"TIMINGS {name} rc={rc} {time.time() - start:.0f}s load {os.getloadavg()[0]:.1f}", flush=True)
                if (run / "result.json").exists():
                    result = json.loads((run / "result.json").read_text())
                    print(f"RESULT {name} {shown(result)}", flush=True)
                else:
                    bad += 1
                    last = "\n".join((run / "log").read_text(errors="replace").splitlines()[-15:])
                    print(re.sub(r"[0-9a-f]{40,}", "<hash>", last), flush=True)
    subprocess.run([sys.executable, str(here / "report.py")], env={**os.environ, "OUT": str(out)})
    return 1 if bad else 0
