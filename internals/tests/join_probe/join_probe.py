"""join.py TAG GAP_S [node-bench run arguments]: times of each dsa's answer, sessions GAP_S apart; median by kind."""
import json, os, statistics, sys, time
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "node-bench"))
from nodebench import coinjoin, cli
from nodebench.scenarios import masternode as m
tag, gap = sys.argv[1], float(sys.argv[2])
OUT = os.path.join(os.environ["NODE_BENCH_ROOT"], "join-" + tag)
os.makedirs(OUT, exist_ok=True)

def saturation(net, mixes, perf_path):
    rows = []
    with coinjoin.Link(net.node.cfg.p2pport, coinjoin.POOL_MAX_PARTICIPANTS) as link:
        cpu = m.cpu_seconds(net.node); t0 = time.monotonic()
        for mix in mixes:
            end = time.monotonic() + gap
            while time.monotonic() < end:
                for _ in link.receive(max(0, end - time.monotonic())): pass
            sent, got = {}, {}
            s = coinjoin.Session(mix, net.masternode["pro_tx_hash"])
            def out(msgs):
                for i, cmd, body in msgs:
                    if cmd == "dsa": sent[i] = time.time_ns()
                    link.send(i, cmd, body)
            out(s.start(time.monotonic()))
            deadline = time.monotonic() + 60
            while not s.done:
                if time.monotonic() > deadline: raise coinjoin.SessionFailed("timeout")
                for i, cmd, body in link.receive(5):
                    if cmd == "dssu" and i not in got: got[i] = time.time_ns()
                    out(s.on_message(i, cmd, body, time.monotonic()))
            rows.append(dict(sent=sent, got=got, times=s.times))
        wall, cpu = time.monotonic() - t0, m.cpu_seconds(net.node) - cpu
    json.dump(rows, open(OUT + "/rows.json", "w"))
    f = [(r["got"][0] - r["sent"][0]) / 1e6 for r in rows]
    o = [(min(r["got"][i] for i in r["got"] if i) - min(r["sent"][i] for i in r["sent"] if i)) / 1e6 for r in rows]
    a = [(max(r["got"].values()) - min(r["sent"].values())) / 1e6 for r in rows]
    q = lambda x: f"p50 {statistics.median(x):.3f} p25 {statistics.quantiles(x, n=4)[0]:.3f} p90 {statistics.quantiles(x, n=10)[8]:.3f}"
    open(OUT + "/summary", "w").write(f"first dsa ms {q(f)}\nnext dsas, first answer ms {q(o)}\nall joined ms {q(a)}\n")
    print("JOIN " + json.dumps({"tag": tag, "first_us": sorted(round(x * 1000) for x in f)}), flush=True)
    return wall, cpu, {"error": "not counted"}

m.coinjoin_saturation = saturation

def latency(ctx, net, mixes):
    with coinjoin.Link(net.node.cfg.p2pport, m.COINJOIN_LATENCY_PARTICIPANTS) as link:
        return [coinjoin.run_session(link, x, net.masternode["pro_tx_hash"]) for x in mixes]

m.coinjoin_latency = latency
sys.argv = ["run"] + sys.argv[3:]
sys.exit(cli.main())
