"""report.py: metrics 14 to 17 from runs/. Rule of NFR-PERF-02(f)/(g): one median per run and kind, at least 5 runs, slower = median
worse by 1% or more and one-sided Mann-Whitney p < 0.05."""
import os, json, glob, math, statistics as st, itertools, re, sys
runs = {}
for p in glob.glob(os.environ.get('OUT', '/work/scratch/ev1/rl6/runs') + '/*/result.json'):
    m, k, r = re.fullmatch(r'(\w+)-(\w+)-(\d+)', p.split('/')[-2]).groups()
    runs[m, k, int(r)] = json.load(open(p))

def mwu(a, b):
    "exact one-sided p that b is larger than a (midranks)"
    allv = sorted(a + b); rank = {v: st.mean(i + 1 for i, x in enumerate(allv) if x == v) for v in set(allv)}
    ranks = [rank[v] for v in a + b]; obs = sum(ranks[len(a):])
    combos = list(itertools.combinations(range(len(ranks)), len(b)))
    return sum(sum(ranks[i] for i in c) >= obs - 1e-9 for c in combos) / len(combos)

def pct(v, q): v = sorted(v); return v[min(len(v) - 1, math.ceil(q * len(v)) - 1)]

def row(name, pairs, unit='ms'):
    """pairs: [(dashd samples, rust samples)] per run"""
    d, r = [st.median(a) for a, _ in pairs], [st.median(b) for _, b in pairs]
    alld, allr = [x for a, _ in pairs for x in a], [x for _, b in pairs for x in b]
    logs = [math.log(y / x) for x, y in zip(d, r)]; g = math.exp(st.mean(logs))
    t = {2: 12.71, 3: 4.303, 4: 3.182, 5: 2.776, 6: 2.571}.get(len(logs), 2.45)
    h = t * st.stdev(logs) / math.sqrt(len(logs)) if len(logs) > 1 else float('nan')
    md, mr, p = st.median(d), st.median(r), mwu(d, r)
    v = 'SLOWER' if mr >= 1.01 * md and p < .05 else 'not slower'
    f = (lambda x: f'{x:.2f}') if unit == 's' else (lambda x: f'{x:.0f}')
    print(f'| {name} | {len(d)} | {len(alld)} / {len(allr)} | {f(md)} | {f(mr)} | {f(pct(alld,.95))} / {f(pct(allr,.95))} | {g:.3f} [{math.exp(st.mean(logs)-h):.3f}, {math.exp(st.mean(logs)+h):.3f}] | {p:.3f} | {v} |')

rounds = lambda m, k: sorted(r for (a, b, r) in runs if (a, b) == (m, k))
def by_kind(d, get=lambda s: s):
    out = {'dashd': [], 'rust': []}
    for i, v in d['samples']: out[d['kinds'][str(i)]].append(v)
    return out['dashd'], out['rust']
def pooled(d): return [v for _, v in d['samples']]

print('| Metric | runs | samples dashd / rdashd | median dashd | median rdashd | p95 | rdashd / dashd [95%] | p | verdict |\n|---|---|---|---|---|---|---|---|---|')
for m in ('recsig', 'islock', 'chainlock'):
    if rounds(m, 'mixed'): row(f'{m}, same quorums (ms)', [by_kind(runs[m, 'mixed', r]) for r in rounds(m, 'mixed')])
    both = [r for r in rounds(m, 'dashd') if r in rounds(m, 'rust')]
    if both: row(f'{m}, whole network of one kind (ms)', [(pooled(runs[m, 'dashd', r]), pooled(runs[m, 'rust', r])) for r in both])
PH = ("initialize", "contribute", "complain", "justify", "commit", "finalize")
def phase(d, names, kind):
    return [sum(s['phases'][n][i] for n in names) for s in d['samples'] for i, k in d['kinds'].items() if i != '0' and k == kind]
mix = [runs['dkg', 'mixed', r] for r in rounds('dkg', 'mixed')]
for n in PH: row(f'dkg {n}, same quorums (ms)', [(phase(d, [n], 'dashd'), phase(d, [n], 'rust')) for d in mix])
row('dkg all six phases, same quorums (ms)', [(phase(d, PH, 'dashd'), phase(d, PH, 'rust')) for d in mix])
both = [r for r in rounds('dkg', 'dashd') if r in rounds('dkg', 'rust')]
rs = lambda d: [s['round_s'] for s in d['samples']]
row('dkg round, whole network of one kind (s)', [(rs(runs['dkg', 'dashd', r]), rs(runs['dkg', 'rust', r])) for r in both], 's')
print('mixed round (s):', [round(st.median(rs(d)), 2) for d in mix], ' loads:', min(d['load'] for d in runs.values()), max(d['load'] for d in runs.values()))
print('\nphases, whole network of one kind; and the contribute phase per run')
for n in PH: row(f'dkg {n}, whole network of one kind (ms)', [(phase(runs['dkg','dashd',r],[n],'dashd'), phase(runs['dkg','rust',r],[n],'rust')) for r in both])
print('contribute, mixed, per run (dashd, rdashd):', [(round(st.median(phase(d,['contribute'],'dashd'))), round(st.median(phase(d,['contribute'],'rust')))) for d in mix])
# within one round of a DKG: how much later the mean rdashd node ends the phase than the mean dashd node
diffs = []
for d in mix:
    for s in d['samples']:
        v = {k: [s['phases']['contribute'][i] for i, kk in d['kinds'].items() if i != '0' and kk == k] for k in ('dashd', 'rust')}
        diffs.append(st.mean(v['rust']) - st.mean(v['dashd']))
print(f'contribute, rdashd minus dashd within a round: median {st.median(diffs):.0f} ms, mean {st.mean(diffs):.0f} ± {2*st.stdev(diffs)/len(diffs)**.5:.0f}, n {len(diffs)}')
