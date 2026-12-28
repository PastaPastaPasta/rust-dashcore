#!/usr/bin/env python3
"""PRD metrics 14 to 17 for every masternode of one network: node-bench's masternode-timings.py with the measured node
changing from sample to sample. LAT_BASE names that script. Each sample says which node it was taken on."""
import importlib.util, json, os, random, time
from concurrent.futures import ThreadPoolExecutor

spec = importlib.util.spec_from_file_location("base", os.environ["LAT_BASE"])
base = importlib.util.module_from_spec(spec); spec.loader.exec_module(base)
MNS = range(1, base.MASTERNODES + 1)
ZMQ = "tcp://127.0.0.1:{}"


class Mixed(base.MasternodeTimings):
    def add_options(self, parser):
        super().add_options(parser)
        next(a for a in parser._actions if a.dest == "measure").choices += ("load",)

    def set_test_params(self):
        super().set_test_params()
        for i in MNS:
            self.extra_args[i].append("-zmqpubrawrecoveredsig=" + ZMQ.format(28500 + i))

    def order(self, count):
        """Every node equally often, in a new random order each time round."""
        out = []
        while len(out) < count:
            out += self.random.sample(MNS, len(MNS))
        return out[:count]

    def watch(self, index, target, phase, begin):
        """(when the node had the block, when it finished the phase)"""
        rpc = self.rpcs[index]
        self.until(lambda: rpc.getblockcount() >= target, f"block {target} on node {index}", poll=0.001)
        start = time.monotonic()
        quorum = begin or rpc.getbestblockhash()
        self.wait_phase(index, phase, quorum, base.SAME_SCHEDULE)
        return start, time.monotonic()

    def round_all(self):
        left = base.DKG_INTERVAL - self.miner.getblockcount() % base.DKG_INTERVAL
        if left > 1:
            self.mine(left - 1)
        quorum, phases, begin = None, {}, None
        for number, name in enumerate(base.PHASES, 1):
            count = 1 if number == 1 else 2
            target = self.miner.getblockcount() + count
            mined = self.pool.submit(self.mining_rpc.call, "generatetoaddress", count, self.address)
            got = list(self.watchers.map(lambda i: self.watch(i, target, number, quorum), MNS))
            tip = mined.result()[-1]
            if number == 1:
                quorum, begin = tip, min(s for s, _ in got)
            phases[name] = {i: 1000 * (e - s) for i, (s, e) in zip(MNS, got)}
        self.until(lambda: self.has_commitments(self.miner.quorum("dkgstatus"), quorum, base.SAME_SCHEDULE),
                   "final commitments on the miner", poll=base.STATUS_POLL)
        end = self.mine(1)
        return {"quorum": self.valid_members(base.LLMQ_TEST, quorum), "round_s": end - begin, "phases": phases}

    def all_dkg(self):
        rounds = []
        for n in range(self.options.reps):
            rounds.append(self.round_all())
            self.log.info(f"DKG {n + 1}: {rounds[-1]['round_s']:.2f} s")
        return rounds, [r["quorum"] for r in rounds]

    def each(self, sample):
        out = []
        for i in self.order(self.options.reps):
            self.pause()
            out.append((i, sample(i)))
        return out

    def all_recsig(self):
        quorums = self.signing_quorums(base.LLMQ_TEST)
        hashes = [q["hash"] for q in quorums]

        def sample(i):
            request, msg = (self.random.randbytes(32).hex() for _ in range(2))
            body = json.dumps({"jsonrpc": "1.0", "id": 1, "method": "quorum",
                               "params": ["sign", base.LLMQ_TEST, request, msg]})
            self.notices = self.sockets[i]
            start = time.monotonic()
            for rpc in [self.rpcs[i]] + [self.rpcs[j] for j in MNS if j != i]:
                rpc.conn.request("POST", rpc.path, body, rpc.headers)
            end = self.recovered_at(hashes, request, msg)
            self.signed()
            return 1000 * (end - start)

        return self.each(sample), quorums

    def all_islock(self):
        quorums = self.signing_quorums(base.LLMQ_TEST_INSTANTSEND)
        transactions = iter(self.transactions)

        def sample(i):
            txid, raw = next(transactions)
            message, client = base.msg_generic(b"tx", raw), self.clients[i]
            start = time.monotonic()
            client.send_message(message)
            return 1000 * (self.until(lambda: client.locks.get(txid), f"isdlock for {txid} from node {i}",
                                      poll=0.005) - start)

        return self.each(sample), quorums

    def all_chainlock(self):
        quorums = self.signing_quorums(base.LLMQ_TEST)

        def sample(i):
            block = self.miner.generateblock(self.address, [], False)
            tip, client = block["hash"], self.clients[i]
            message = base.msg_generic(b"block", bytes.fromhex(block["hex"]))
            start = time.monotonic()
            client.send_message(message)
            end = self.until(lambda: client.chainlocks.get(tip), f"clsig for {tip} from node {i}", poll=0.005)
            self.wait_chainlock(tip, "ChainLock on every node")
            return 1000 * (end - start)

        return self.each(sample), quorums

    def cpu(self):
        """CPU seconds each masternode has used so far, all threads."""
        out = []
        for i in MNS:
            with open(f"/proc/{self.nodes[i].process.pid}/stat") as f:
                used = f.read().rsplit(")", 1)[1].split()
            out.append((int(used[11]) + int(used[12])) / os.sysconf("SC_CLK_TCK"))
        return out

    def threads(self):
        """CPU ms of the masternodes' threads by name, without the number at its end."""
        out = {}
        for i in MNS:
            for task in os.scandir(f"/proc/{self.nodes[i].process.pid}/task"):
                try:
                    with open(task.path + "/comm") as c, open(task.path + "/schedstat") as t:
                        name = c.read().strip().removeprefix("d-").rstrip("0123456789").rstrip("-.")
                        out[name] = out.get(name, 0) + int(t.read().split()[0]) / 1e6
                except (FileNotFoundError, ProcessLookupError):
                    pass
        return out

    def span(self, name, transactions, gap):
        """Sends the transactions `gap` seconds apart to one node after another; ends when every node has every lock."""
        txids, begin, cpu = [t for t, _ in transactions], time.monotonic(), self.cpu()
        threads = self.threads()
        sent = {}
        for n, (txid, raw) in enumerate(transactions):
            time.sleep(max(0, begin + n * gap - time.monotonic()))
            sent[txid] = time.monotonic()
            self.clients[MNS[n % len(MNS)]].send_message(base.msg_generic(b"tx", raw))
        if transactions:
            try:
                self.until(lambda: all(len(c.locks.keys() & set(txids)) == len(txids) for c in self.clients.values()),
                           f"locks of {name} on every node", timeout=240, poll=0.02)
            except RuntimeError:
                for n, txid in enumerate(txids):
                    without = [i for i in MNS if txid not in self.clients[i].locks]
                    if not without:
                        continue
                    known = {}
                    for i in range(len(self.nodes)):
                        try:
                            known[i] = self.nodes[i].getrawtransaction(txid, 1).get("instantlock")
                        except Exception as e:
                            known[i] = str(e)[:60]
                    self.log.info(f"LOST {name} number {n} {txid} sent to node {MNS[n % len(MNS)]} at {sent[txid] - begin:.2f}; "
                                  f"clients without it: {without}; instantlock by node: {known}")
                self.trace([t for t in txids if any(t not in c.locks for c in self.clients.values())][:2])
                raise
        else:
            time.sleep(gap)
        cpu = [b - a for a, b in zip(cpu, self.cpu())]
        threads = {k: v - threads.get(k, 0) for k, v in self.threads().items() if v - threads.get(k, 0) > 1}
        waits = [1000 * (self.clients[MNS[n % len(MNS)]].locks[t] - sent[t]) for n, t in enumerate(txids)]
        self.log.info(f"{name}: {sum(cpu):.2f} s of CPU")
        return {"span": name, "seconds": time.monotonic() - begin, "locks": len(txids), "cpu": cpu, "threads": threads,
                "waits": waits}

    def trace(self, txids):
        """What every node logged about these transactions and about the hashes named beside them."""
        import glob, re
        logs = {i: open(glob.glob(os.path.join(self.nodes[i].datadir_path, "*", "debug.log"))[0], errors="replace").readlines()
                for i in range(len(self.nodes))}
        for txid in txids:
            names = {txid}
            for lines in logs.values():
                for line in lines:
                    if txid in line and re.search("islock|isdlock|recovered|sign", line, re.I):
                        names |= set(re.findall("[0-9a-f]{64}", line))
            found = sorted((line[:27], i, line[27:].strip()) for i, lines in logs.items() for line in lines
                           if any(n in line for n in names))
            print(f"TRACE {txid} has {len(found)} lines, {len(names)} names", flush=True)
            for when, i, text in found[:260]:
                print(f"TRACE {when[11:]} n{i} {text[:260]}", flush=True)

    def all_load(self):
        """CPU time of all masternodes for each InstantSend lock: transactions one by one, close together and all at once."""
        quorums, left = self.signing_quorums(base.LLMQ_TEST_INSTANTSEND), iter(self.transactions)
        spans = []
        for name, count, gap in (("10 a second", 350, 0.1), ("50 a second", 400, 0.02)):
            spans.append(self.span(name, [next(left) for _ in range(count)], gap))
            time.sleep(1)
        return spans, quorums

    def run_test(self):
        import zmq
        self.random = random.Random(int(os.environ["LAT_SEED"]))
        self.pool, self.watchers = ThreadPoolExecutor(1), ThreadPoolExecutor(len(MNS))
        self.rpcs = [self.rpc(i) for i in range(len(self.nodes))]
        self.miner, self.node, self.mining_rpc = self.rpcs[0], self.rpcs[1], self.rpc(0)
        self.address = self.nodes[0].getnewaddress()
        kinds = {i: "rust" if os.path.realpath(f"/proc/{self.nodes[i].process.pid}/exe")
                 == os.path.realpath(os.environ["RDASHD"]) else "dashd" for i in range(len(self.nodes))}
        self.sockets = {}
        for i in MNS:
            s = self.sockets[i] = zmq.Context.instance().socket(zmq.SUB)
            s.setsockopt(zmq.LINGER, 0); s.subscribe("rawrecoveredsig"); s.connect(ZMQ.format(28500 + i))
        self.set_spork("SPORK_21_QUORUM_ALL_CONNECTED", 0)
        self.set_spork("SPORK_17_QUORUM_DKG_ENABLED", 0)
        measure = self.options.measure
        for _ in range(1 if measure == "dkg" else 2):
            self.dkg_round()
        if measure != "dkg":
            self.set_spork("SPORK_17_QUORUM_DKG_ENABLED", base.SPORK_OFF)
            self.mine(base.DKG_INTERVAL)
            self.chainlock_tip()
        if measure in ("islock", "chainlock", "load"):
            self.clients = {i: self.nodes[i].add_p2p_connection(base.TimingClient()) for i in MNS}
        if measure in ("islock", "load"):
            self.transactions = self.prepare_transactions(self.options.reps)
        begin = time.time()
        samples, quorums = getattr(self, f"all_{measure}")()
        members = {self.mninfo[i - 1].proTxHash for i in MNS}
        for q in quorums:
            assert set(q["members"]) == members and all(q["members"].values()), q
        self.exchange("result.json", {"measure": measure, "kinds": kinds, "samples": samples, "seconds":
                                      time.time() - begin, "load": os.getloadavg()[0], "mocktime": self.mocktime})


if __name__ == "__main__":
    Mixed().main()
