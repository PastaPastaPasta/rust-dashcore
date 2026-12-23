"""Masternode metrics (PRD metrics 14-18): CoinJoin servicing is runnable, the other four are pending.

mn-coinjoin-regtest covers metric 18: dsa -> dsc success latency, sessions per
hour at saturation and CPU per session, for sessions of one denomination and
one input per participant under the pre-V24 rules. The network, the scripted
participants and the session rules are in nodebench/coinjoin.py; README
"CoinJoin masternode" has the setup.

mn-dkg, mn-recsig, mn-islock and mn-chainlock are drafts. They need several
masternodes of one local regtest network running at once. Two ways to get one:

1. The pre-generated network contrib/setup-dashd.py already downloads
   (dashpay/regtest-blockchain `regtest-mn`: network.json + one datadir per
   node, registered masternodes with BLS operator keys). Start every node on
   localhost with its datadir and -masternodeblsprivkey, -llmqtestparams etc.
   from network.json, then mine to the next DKG window.
2. Dash Core's functional framework (test/functional/test_framework,
   DashTestFramework.set_dash_test_params(num_nodes, masternodes_count, ...)
   with -llmqtestparams=3:2 / -llmqtestinstantsendparams), which already does
   MN registration, quorum formation (mine_quorum / mine_cycle_quorum),
   ChainLock and InstantSend activation. A bench "test" script in that
   framework records the timings below and writes node-bench JSON. Per-node
   binaries are selectable, so a mixed network (k Rust MNs + dashd MNs) uses
   the same script.

In both, the node under test plays (a) one of the masternodes and (b) the
non-MN observer whose view is timed; dashd-only and mixed networks are run
back to back on the same CPU slices.

Before the four become runnable (B1b / the masternode milestone) their end
points must match PRD metrics 14-17 exactly - recovery on the node under test
(not an observer), the received ISDLOCK and CLSIG messages rather than state
polled through RPC. See README "PRD coverage".
"""

import statistics
import time

from .. import coinjoin
from .. import proc as procmod
from . import common, scenario

PENDING = "needs the Rust node to run as a masternode (BLS operator, LLMQ, DKG); method defined, not runnable yet"

DEFS = {
    "mn-dkg": ("DKG round time", {
        "dkg_round_s": "From the block at the DKG start height (quorum height) to the block whose coinbase carries "
                       "the final commitment, on a 5-member llmq_test quorum with threshold 3 "
                       "(-llmqtestparams=5:3), blocks mined on demand as soon as each phase completes (phase "
                       "timing from `quorum dkgstatus`). 10 rounds; median.",
        "dkg_phase_<n>_s": "Per phase (initialize, contribute, complain, justify, commit, finalize) durations.",
    }),
    "mn-recsig": ("Recovered-signature latency", {
        "recsig_ms": "`quorum sign` sent to every member for a fresh (id, msgHash) → `quorum hasrecsig` true on "
                     "the observer. 200 requests; median and p99.",
    }),
    "mn-islock": ("InstantSend lock latency", {
        "islock_ms": "sendrawtransaction on the observer → its getrawtransaction(txid, true).instantlock == true "
                     "(polled at 5 ms; also the islock ZMQ notification when available). 200 independent txs; "
                     "median and p99.",
    }),
    "mn-chainlock": ("ChainLock creation latency", {
        "chainlock_ms": "generatetoaddress(1) on the observer → getbestchainlock().blockhash equals the new block. "
                        "50 blocks; median and p99.",
    }),
}


def _pending(ctx):  # never called: the registry reports PENDING first
    raise SystemExit(PENDING)


for _name, (_title, _metrics) in DEFS.items():
    scenario(f"{_name}-regtest", "masternode", _title, metrics=_metrics, pending=PENDING)(_pending)


COINJOIN_LATENCY_PARTICIPANTS = 3
COINJOIN_METRICS = {
    "coinjoin_round_s": f"One session of {COINJOIN_LATENCY_PARTICIPANTS} participants on the real clock: from the "
                        "first dsa sent to the last participant's dsc with MSG_SUCCESS. The session isn't full, so "
                        "it contains the protocol's 30 s queue timeout. `reps` rounds; median.",
    "coinjoin_serve_ms": "The same rounds without the queue wait: from the first ready dsq received to the last dsc "
                         "(information).",
    "coinjoin_join_ms": "Same rounds: from the first dsa sent to the last participant's dssu accepting it "
                        "(information).",
    "coinjoin_entries_ms": "Same rounds: from the first ready dsq received to the last participant's dsf "
                           "(information).",
    "coinjoin_signing_ms": "Same rounds: from the first dsf received to the last dsc (information).",
    "coinjoin_sessions_per_hour": "Sessions of regtest's pool maximum "
                                  f"({coinjoin.POOL_MAX_PARTICIPANTS} participants, so the queue is ready without the "
                                  "timeout), back to back: `sessions` over the time from the first dsa to the last "
                                  "dsc.",
    "coinjoin_cpu_ms_per_session": "User+sys CPU time of the node process over the back-to-back sessions, divided by "
                                   "their number.",
}


def check_mixed(net, mixes):
    """Every mixing transaction must be in the node's mempool. Returns for each mix how many of its collaterals are
    there too: the masternode charges some at random after a success."""
    pool = set(net.node.rpc.getrawmempool())
    lost = [m.txid for m in mixes if m.txid not in pool]
    if lost:
        raise coinjoin.SessionFailed(f"{len(lost)} of {len(mixes)} mixing transactions are not in the node's mempool, "
                                     f"first {lost[0][:16]}")
    return [sum(coinjoin.collateral_txid(c) in pool for c in m.clients) for m in mixes]


def cpu_seconds(node):
    p = procmod.read_proc(node.pid)
    return p["cpu_user_s"] + p["cpu_sys_s"]


def coinjoin_latency(ctx, net, mixes):
    """One Session per mix, each checked in the node's mempool before the next."""
    done = []
    with coinjoin.Link(net.node.cfg.p2pport, COINJOIN_LATENCY_PARTICIPANTS) as link:
        for mix in mixes:
            done.append(coinjoin.run_session(link, mix, net.masternode["pro_tx_hash"]))
            check_mixed(net, [mix])
            ctx.log(f"  round {len(done)}/{len(mixes)}: {done[-1].seconds('joining', 'done'):.3f} s, "
                    f"{done[-1].seconds('entered', 'done') * 1000:.1f} ms after the ready queue")
    return done


def coinjoin_saturation(net, mixes):
    """(wall seconds, node CPU seconds) of the full sessions `mixes`, back to back."""
    with coinjoin.Link(net.node.cfg.p2pport, coinjoin.POOL_MAX_PARTICIPANTS) as link:
        cpu, start = cpu_seconds(net.node), time.monotonic()
        for mix in mixes:
            coinjoin.run_session(link, mix, net.masternode["pro_tx_hash"])
        return time.monotonic() - start, cpu_seconds(net.node) - cpu


@scenario("mn-coinjoin-regtest", "masternode", "CoinJoin round latency, saturated session rate and CPU per session",
          metrics=COINJOIN_METRICS, defaults={"reps": 20, "sessions": 120, "dbcache": 300}, accepts=("par",),
          required={"coinjoin_round_s", "coinjoin_sessions_per_hour", "coinjoin_cpu_ms_per_session"})
def mn_coinjoin(ctx):
    a, r = ctx.args, ctx.result
    if a.reps < 1 or a.sessions < 1:
        raise SystemExit("mn-coinjoin-regtest needs at least one round (--reps) and one session (--sessions)")
    with coinjoin.network(ctx, dbcache_mib=a.dbcache, par=a.par or 0) as net:
        mixes = coinjoin.prepare_mixes(net, [COINJOIN_LATENCY_PARTICIPANTS] * a.reps +
                                       [coinjoin.POOL_MAX_PARTICIPANTS] * a.sessions)
        coinjoin.leave_dkg(net)
        ctx.log(f"  {sum(len(m.clients) for m in mixes)} participants funded and signed; measuring")
        common.barrier(ctx, "start")
        rounds = coinjoin_latency(ctx, net, mixes[:a.reps])
        wall, cpu = coinjoin_saturation(net, mixes[a.reps:])
        charged = check_mixed(net, mixes)
    for name, start, end, scale, unit in (("coinjoin_round_s", "joining", "done", 1, "s"),
                                          ("coinjoin_serve_ms", "entered", "done", 1000, "ms"),
                                          ("coinjoin_join_ms", "joining", "queued", 1000, "ms"),
                                          ("coinjoin_entries_ms", "entered", "signed", 1000, "ms"),
                                          ("coinjoin_signing_ms", "signed", "done", 1000, "ms")):
        r.metric(name, [s.seconds(start, end) * scale for s in rounds], unit, gate=name == "coinjoin_round_s",
                 target_2x=False, definition=COINJOIN_METRICS[name])
    r.metric("coinjoin_sessions_per_hour", [3600 * a.sessions / wall], "sessions/h", better="higher",
             target_2x=False, definition=COINJOIN_METRICS["coinjoin_sessions_per_hour"])
    r.metric("coinjoin_cpu_ms_per_session", [1000 * cpu / a.sessions], "ms", target_2x=False,
             definition=COINJOIN_METRICS["coinjoin_cpu_ms_per_session"])
    r.info("coinjoin_collaterals_charged", sum(charged), "txs", "Collaterals the masternode charged at random after "
                                                                "a success (Core's ChargeRandomFees); not a failure.")
    r.info("coinjoin_sessions_charged", sum(map(bool, charged)), "sessions",
           f"Of {len(mixes)} completed sessions, those with a collateral charged. Core's rule gives 11 of 100.")
    ctx.log(f"  round median {statistics.median(s.seconds('joining', 'done') for s in rounds):.2f} s; "
            f"{a.sessions} full sessions in {wall:.1f} s, {1000 * cpu / a.sessions:.1f} ms CPU each")
