#!/usr/bin/env python3
"""PRD metrics 14 to 17 for every masternode of one network: node-bench's masternode-timings.py with the measured node
changing from sample to sample. LAT_BASE names that script. Each sample says which node it was taken on."""
import importlib.util, json, os, pathlib, random, time
from concurrent.futures import ThreadPoolExecutor

spec = importlib.util.spec_from_file_location("base", os.environ["LAT_BASE"])
base = importlib.util.module_from_spec(spec); spec.loader.exec_module(base)
MNS = range(1, base.MASTERNODES + 1)
ZMQ = "tcp://127.0.0.1:{}"
BLOCKS = 8


class Mixed(base.MasternodeTimings):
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
        """The samples in blocks. LAT_SWITCH names a file that the measuring build looks for: while it exists, the
        change under test is off. Blocks go on/off/off/on, turned round in every second network."""
        out, size, switch = [], self.options.reps // BLOCKS, os.environ.get("LAT_SWITCH")
        self.blocks = []
        for n in range(BLOCKS):
            off = (n % 4 in (1, 2)) ^ (int(os.environ["LAT_SEED"]) % 2 == 0)
            if switch:
                open(switch, "w").close() if off else pathlib.Path(switch).unlink(missing_ok=True)
            time.sleep(1)
            before = self.usage()
            for i in self.order(size):
                self.pause()
                out.append((i, sample(i)))
            after = self.usage()
            self.blocks.append({"off": off, "reps": size, "usage": [sum(after[i][k] - before[i][k] for i in MNS) for k in range(3)]})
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

    def usage(self):
        """What each masternode has used so far: CPU ms, and thread switches of its own accord and forced."""
        out, tick = {}, 1000 / os.sysconf("SC_CLK_TCK")
        for i in MNS:
            proc = f"/proc/{self.nodes[i].process.pid}"
            with open(proc + "/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            switches = [0, 0]
            for task in os.scandir(proc + "/task"):
                try:
                    with open(task.path + "/status") as f:
                        lines = dict(line.split(":", 1) for line in f if "ctxt_switches" in line)
                except (FileNotFoundError, ProcessLookupError):
                    continue
                switches[0] += int(lines["voluntary_ctxt_switches"])
                switches[1] += int(lines["nonvoluntary_ctxt_switches"])
            out[i] = [tick * (int(fields[11]) + int(fields[12])), *switches]
        return out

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
        if measure in ("islock", "chainlock"):
            self.clients = {i: self.nodes[i].add_p2p_connection(base.TimingClient()) for i in MNS}
        if measure == "islock":
            self.transactions = self.prepare_transactions(self.options.reps)
        begin, before = time.time(), self.usage()
        samples, quorums = getattr(self, f"all_{measure}")()
        seconds, after = time.time() - begin, self.usage()
        members = {self.mninfo[i - 1].proTxHash for i in MNS}
        for q in quorums:
            assert set(q["members"]) == members and all(q["members"].values()), q
        self.exchange("result.json", {"measure": measure, "kinds": kinds, "samples": samples, "seconds": seconds, "blocks": self.blocks,
                                      "usage": {i: [b - a for a, b in zip(before[i], after[i])] for i in MNS}, "load": os.getloadavg()[0], "mocktime": self.mocktime})


if __name__ == "__main__":
    Mixed().main()
