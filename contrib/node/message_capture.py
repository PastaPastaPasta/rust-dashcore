#!/usr/bin/env python3
"""message_capture.py RELEASE_BIN RDASHD_BIN CORE_TREE OUT: -capturemessages of a dashd and an rdashd that are
connected to each other, read by Core's own parser (US-DEV-08). Run it in a network of its own."""
import json, os, subprocess, sys, time
from pathlib import Path

rel, rust, tree, out = map(Path, sys.argv[1:5])
out.mkdir()
nodes = {"dashd": (rel / "dashd", 21001, 21101), "rdashd": (rust / "rdashd", 21002, 21102)}


def cli(n, *a):
    r = subprocess.run([rel / "dash-cli", "-regtest", f"-datadir={out / n}", f"-rpcport={nodes[n][2]}", *a], capture_output=True, text=True)
    if r.returncode:
        raise RuntimeError(r.stderr)
    return r.stdout.strip()


def wait(what, f):
    for _ in range(300):
        try:
            if f():
                return
        except RuntimeError:
            pass
        time.sleep(0.1)
    sys.exit("timeout: " + what)


procs = []
try:
    for n, (exe, p2p, rpc) in nodes.items():
        (out / n).mkdir()
        procs.append(subprocess.Popen([exe, "-regtest", f"-datadir={out / n}", f"-port={p2p}", f"-rpcport={rpc}", "-capturemessages", "-listen=1",
                                       "-bind=127.0.0.1", "-listenonion=0", "-v2transport=0", "-dnsseed=0", "-fixedseeds=0", "-disablewallet=1"],
                                      stdout=subprocess.DEVNULL, stderr=open(out / f"{n}.err", "w")))
    for n in nodes:
        wait(n, lambda: cli(n, "getblockcount") == "0")
    cli("rdashd", "addnode", f"127.0.0.1:{nodes['dashd'][1]}", "onetry")
    wait("peers", lambda: all(json.loads(cli(n, "getpeerinfo")) for n in nodes))
    time.sleep(2)
    for n in ("dashd", "rdashd", "dashd"):
        cli(n, "generatetodescriptor", "3", "raw(51)#8lvh9jxk")
        wait("blocks", lambda: cli("dashd", "getbestblockhash") == cli("rdashd", "getbestblockhash"))
    time.sleep(3)
    for n in nodes:
        cli(n, "stop")
    for p in procs:
        p.wait(60)
finally:
    for p in procs:
        p.kill()
        p.wait()
seen = {}
for n in nodes:
    files = sorted((out / n / "regtest/message_capture").glob("*/*.dat"))
    r = subprocess.run([sys.executable, tree / "contrib/message-capture/message-capture-parser.py", "-o", out / f"{n}.json", *files], capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"{n}: the parser failed: {r.stderr[-800:]}")
    seen[n] = json.loads((out / f"{n}.json").read_text())
    print(n, len(seen[n]), "messages,", sum(1 for m in seen[n] if "error" in m), "errors")
key = lambda m: json.dumps({k: v for k, v in m.items() if k not in ("time", "direction")}, sort_keys=True)
bad = 0
for a, b in (("dashd", "rdashd"), ("rdashd", "dashd")):
    sent = [key(m) for m in seen[a] if m["direction"] == "sent"]
    got = [key(m) for m in seen[b] if m["direction"] == "recv"]
    same = sent == got != []
    print(f"{a} sent {len(sent)}, {b} received {len(got)}: {'equal' if same else 'DIFFERENT'}")
    bad += not same
sys.exit(bad)
