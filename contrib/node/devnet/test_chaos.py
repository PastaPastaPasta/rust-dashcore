import contextlib
import io
import ipaddress
import json
import tempfile
import unittest
from pathlib import Path
import sys
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import chaos
import gen


def state():
    slots = {s: "dashd" for s in ["node0", *(f"reg{i}" for i in range(20)), *(f"evo{i}" for i in range(12))]}
    hashes = {"git_head": "a" * 40, "mixnet-watch": "b" * 64, "mixnet-judge": "c" * 64}
    return gen.state_for(gen.network("11.1.2.0/24"), slots, "test", Path("/devnet-unit/run"),
                         "a" * 32, harness=hashes, workload=True)


class ChaosTests(unittest.TestCase):
    def test_schedule(self):
        for seed in (0, 6, -123):
            rows = chaos.schedule(seed, 576)
            self.assertEqual(rows, chaos.schedule(seed, 576))
            for i in range(0, len(rows), 6):
                self.assertEqual({r.action for r in rows[i:i+6]}, set(chaos.ACTIONS))
            self.assertTrue(all(r.block <= 48 for r in rows[:6]))
            self.assertTrue(all(r.slot != r.partner and r.offset in (-60, 60) for r in rows))
            self.assertEqual(chaos.schedule(seed, 10), [r for r in rows if r.block <= 10])
        self.assertNotEqual(chaos.schedule(6, 48), chaos.schedule(7, 48))

    def test_headroom_timeout_is_no_headroom(self):
        state = {"slots": {"reg3": "11.253.247.13", "reg4": "11.253.247.14"}, "run_dir": "/nonexistent", "project": "p"}
        executor = chaos.Executor(state, chaos.Fault(7, "kill", "reg3", "reg4", 60))

        def expire(probe, description, timeout):
            raise ValueError(f"timeout waiting for {description}: ")

        with patch.object(chaos.life, "eventually", expire):
            with self.assertRaises(chaos.NoHeadroom):
                executor.prepare()

    def test_dry_run(self):
        expected = {"kill": ("docker kill", "docker start", "neighbour entries in every run container (restarted)"),
                    "partition": ("nsenter", "iptables", "-D"),
                    "isolate": ("network disconnect", "network connect", "--ip", "(reconnected)"),
                    "skew": ("LD_PRELOAD", "FAKETIME", "--force-recreate", "(skewed)", "(recreated)"),
                    "diskfull": ("fallocate", "gettxoutsetinfo", "unlink", "docker start", "(restarted)")}
        with patch("subprocess.run", side_effect=AssertionError("dry run spawned a process")):
            for fault in chaos.schedule(1, 48):
                with self.subTest(fault=fault.action), contextlib.redirect_stdout(io.StringIO()) as out:
                    executor = chaos.Executor(state(), fault, dry=True)
                    setup = executor.prepare()
                    checks = executor.execute()
                    if fault.action == "rolling":
                        self.assertEqual(checks, {"NotRun": chaos.ROLLING})
                    elif fault.action == "partition":
                        self.assertNotIn("neighbour", out.getvalue())
                        self.assertEqual(setup["addnode"], fault.partner)
                        self.assertEqual(out.getvalue().count(" addnode "), 1)
                    if fault.action != "partition":
                        self.assertIsNone(setup)
                        self.assertNotIn("addnode", out.getvalue())
                    if fault.action != "rolling":
                        for cmd in expected[fault.action]:
                            self.assertIn(cmd, out.getvalue())

    def links_case(self, rows):
        fault = next(f for f in chaos.schedule(1, 48) if f.action == "kill")
        executor = chaos.Executor(state(), fault)
        calls = []
        polls = iter(rows)
        def rpc(slot, *args):
            calls.append((slot, *args))
            if args[0] != "getpeerinfo":
                raise AssertionError(f"unexpected rpc {args}")
            return json.dumps([{"addr": f"{ip}:19799", "id": 1, "version": 70240} for ip in next(polls)])
        return executor, calls, rpc

    def test_missing_link_fails_without_addnode(self):
        executor, calls, rpc = self.links_case(iter(lambda: ["11.1.2.99"], None))
        with patch.object(executor, "rpc", side_effect=rpc), patch.object(chaos, "RECOVERY", 0.7):
            with self.assertRaisesRegex(ValueError, r"timeout waiting for peers_recovered.*missing links \[\('reg\d+', 'node0'\)\]"):
                executor.linked("peers_recovered")
        self.assertGreater(len(calls), 1)
        self.assertEqual({c[1] for c in calls}, {"getpeerinfo"})
        self.assertNotIn("peers_recovered", executor.checks)

    def test_link_recovers_naturally(self):
        node0 = state()["slots"]["node0"]
        executor, calls, rpc = self.links_case([[], ["11.1.2.99"], [node0]])
        with patch.object(executor, "rpc", side_effect=rpc), patch.object(chaos.time, "sleep"):
            executor.linked("peers_recovered")
        self.assertEqual(len(calls), 3)
        self.assertTrue(executor.checks["peers_recovered"])

    def test_partition_setup_is_one_onetry_addnode(self):
        fault = next(f for f in chaos.schedule(1, 48) if f.action == "partition")
        executor = chaos.Executor(state(), fault)
        calls = []
        with patch.object(executor, "rpc", side_effect=lambda *a: calls.append(a) or ""), \
                patch.object(chaos.life, "has_headroom", return_value=True):
            setup = executor.prepare()
        partner = state()["slots"][fault.partner]
        self.assertEqual(calls, [(fault.slot, "addnode", f"{partner}:{chaos.gen.P2P}", "onetry")])
        self.assertEqual(setup, {"slot": fault.slot, "addnode": fault.partner, "ip": partner, "mode": "onetry"})

    def restore_case(self, action, directory):
        fault = next(f for f in chaos.schedule(1, 48) if f.action == action)
        executor = chaos.Executor(state(), fault)
        executor.directory = Path(directory)
        commands = []
        return executor, commands

    def test_restore_ignores_headroom(self):
        refuse = AssertionError("restore waited for headroom")
        for failure in (None, RuntimeError("held")):
            with tempfile.TemporaryDirectory() as directory:
                executor, commands = self.restore_case("kill", directory)
                up = iter([False, True])
                with patch.object(chaos.gen, "output", side_effect=lambda *a: commands.append(a) or ""), \
                        patch.object(executor, "info", return_value={"State": {"Running": False}}), \
                        patch.object(executor, "rpc_available", side_effect=lambda: next(up, True)), \
                        patch.object(executor, "active", side_effect=failure), \
                        patch.object(chaos.life, "install_neighbours"), \
                        patch.object(chaos.life, "has_headroom", side_effect=refuse), \
                        patch.object(chaos.life, "headroom", side_effect=refuse):
                    if failure:
                        with self.assertRaisesRegex(RuntimeError, "held"):
                            executor.kill()
                    else:
                        executor.kill()
                self.assertEqual([c[:2] for c in commands], [("docker", "kill"), ("docker", "start")])

    def test_skew_restore_ignores_headroom(self):
        refuse = AssertionError("restore waited for headroom")
        with tempfile.TemporaryDirectory() as directory:
            executor, commands = self.restore_case("skew", directory)
            def output(*args):
                commands.append(args)
                if len(commands) == 1:
                    raise RuntimeError("skewed start failed")
                return ""
            with patch.object(chaos.gen, "output", side_effect=output), \
                    patch.object(chaos.life, "has_headroom", side_effect=refuse), \
                    patch.object(chaos.life, "headroom", side_effect=refuse):
                with self.assertRaisesRegex(RuntimeError, "skewed start failed"):
                    executor.skew()
            self.assertEqual(len(commands), 2)
            self.assertIn("-f", commands[0][4:])
            self.assertEqual(commands[1][:2], ("docker", "compose"))
            self.assertIn("--force-recreate", commands[1])
            self.assertNotIn(str(Path(directory) / "skew.json"), map(str, commands[1]))
            self.assertFalse((Path(directory) / "skew.json").exists())

    def test_link_recovers_after_a_dropped_retry(self):
        node0 = state()["slots"]["node0"]
        clock = [0.0]
        def sleep(seconds):
            clock[0] += seconds
        executor, calls, rpc = self.links_case(iter(lambda: [node0] if clock[0] >= 100 else ["11.1.2.99"], None))
        with patch.object(executor, "rpc", side_effect=rpc), patch.object(chaos.life.time, "monotonic", lambda: clock[0]), \
                patch.object(chaos.life.time, "sleep", sleep):
            executor.linked("peers_recovered")
        self.assertTrue(executor.checks["peers_recovered"])
        self.assertGreaterEqual(clock[0], 100)

    def test_partition_filters_only_opposite_slots(self):
        slots = state()["slots"]
        group = {"reg1", "reg13"}
        for slot in slots:
            blocked = {chain: set() for chain in ("INPUT", "OUTPUT")}
            for chain, _, _, direction, span, *target in chaos.partition_rules(slots, group, slot, "a"*32):
                self.assertEqual(direction, "--src-range" if chain == "INPUT" else "--dst-range")
                self.assertEqual(target[-2:], ["-j", "DROP"])
                lo, hi = [int(ipaddress.IPv4Address(i)) for i in span.split("-")]
                blocked[chain].update(str(ipaddress.IPv4Address(i)) for i in range(lo, hi+1))
            expected = {ip for s, ip in slots.items() if (s in group) != (slot in group)}
            self.assertEqual(blocked, {"INPUT": expected, "OUTPUT": expected})
            self.assertNotIn("11.1.2.2", expected)


if __name__ == "__main__":
    unittest.main()
