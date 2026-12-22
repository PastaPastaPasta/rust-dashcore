#!/usr/bin/env python3
"""WL3 fixture capture: one wallet of every kind the import supports, written by a REAL Dash Core
regtest `dashd`, with what Core itself says each wallet contains. Not part of Core. Run:

    python3 wl3-capture-wallets.py --bindir <v24.0.7>/bin --bindir23 <v23.1.0>/bin --outdir <out>

Per wallet `<name>`:
  <name>.dat       the wallet file, copied after `unloadwallet` and a clean node stop
  <name>.records   `dash-wallet dump` of that file: every key and value of the database in hex, in
                   the database's order, with Core's checksum. The ground truth for the containers.
  <name>.dump      `dumpwallet` output (legacy wallets with keys)
  <name>.json      RPC ground truth: getwalletinfo, getbalances, listunspent, listtransactions,
                   listlockunspent, listdescriptors, address info

Three node runs: HD wallets (Core's default); `-usehd=0`, the only way v24 still creates a legacy
wallet without an HD chain; and v23.1.0, which still accepted a phrase whose BIP39 checksum is wrong
in the bits it did not compare (v24.0.6 compares them all). Every phrase and key below is a published
test vector or made for this script; the wallets exist on this regtest chain only.
"""
import argparse
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import time
from decimal import Decimal

ABANDON = " ".join(["abandon"] * 11 + ["about"])
LEGAL = "legal winner thank year wave sausage worth useful legal winner thank yellow"
LETTER = "letter advice cage absurd amount doctor acoustic avoid letter advice cage above"
# Passes the BIP39 check of Core before v24.0.6 only.
WEAK = "alter undo step harbor skate color young picture sand chef goat ordinary"
PHRASE_PASS = "p\u00e4ssw\u00f6rd \u00f1 \u20ac"
WALLET_PASS = "wallet pass \u00e9"
# BIP32 test vector 1's master key, testnet encoding.
TPRV = ("tprv8ZgxMBicQKsPeDgjzdC36fs6bMjGApWDNLR9erAXMs5skhMv36j9MV5ecvfavji5khqjWaWSFhN3YcCUUdiKH6"
        "isR4Pwy3U5y5egddBr16m")
MOCK_START = 1417713337 + 3600
KEYPOOL = 4


def b58check(payload):
    alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
    data = payload + hashlib.sha256(hashlib.sha256(payload).digest()).digest()[:4]
    n, out = int.from_bytes(data, "big"), ""
    while n:
        n, r = divmod(n, 58)
        out = alphabet[r] + out
    return "1" * (len(data) - len(data.lstrip(b"\0"))) + out


def wif(tag, compressed=True):
    secret = hashlib.sha256(b"wl3 fixture " + tag.encode()).digest()
    return b58check(b"\xef" + secret + (b"\x01" if compressed else b""))


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Node:
    def __init__(self, bindir, datadir, extra):
        self.bindir, self.datadir = bindir, datadir
        self.port = free_port()
        os.makedirs(datadir, mode=0o700, exist_ok=True)
        self.args = ["-regtest", f"-datadir={datadir}", f"-rpcport={self.port}"]
        self.proc = subprocess.Popen(
            [f"{bindir}/dashd", *self.args, "-listen=0", "-server=1", "-fallbackfee=0.00001",
             f"-keypool={KEYPOOL}", "-walletbroadcast=1", "-createwalletbackups=0",
             "-deprecatedrpc=addresses", f"-mocktime={MOCK_START}", *extra],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.cli("-rpcwait", "getblockcount")

    def cli(self, *args, wallet=None, stdin=None):
        cmd = [f"{self.bindir}/dash-cli", *self.args]
        if wallet is not None:
            cmd.append(f"-rpcwallet={wallet}")
        run = subprocess.run([*cmd, *args], input=stdin, capture_output=True, text=True)
        if run.returncode:
            raise RuntimeError(f"{args[0]}: {run.stderr.strip()}")
        return run.stdout.strip()

    def call(self, method, *params, wallet=None):
        # Every parameter goes as JSON text; dash-cli converts what Core's table names.
        args = [p if isinstance(p, str) else json.dumps(p, default=str) for p in params]
        out = self.cli(method, *args, wallet=wallet)
        try:
            return json.loads(out, parse_float=Decimal)
        except json.JSONDecodeError:
            return out

    def stop(self):
        self.cli("stop")
        self.proc.wait(timeout=120)


class Rig:
    def __init__(self, node):
        self.node, self.time = node, MOCK_START
        self.meta = {}
        node.call("createwallet", "miner", False, False, "", False, True, False)
        self.mine_to = node.call("getnewaddress", wallet="miner")
        self.mine(110)

    def mine(self, blocks=1):
        for _ in range(blocks):
            self.time += 150
            self.node.call("setmocktime", self.time)
            self.node.call("generatetoaddress", 1, self.mine_to)

    def fund(self, address, amount, comment=""):
        return self.node.call("sendtoaddress", address, str(amount), comment, wallet="miner")

    def create(self, name, descriptors, blank=False, passphrase="", avoid_reuse=False,
               watch_only=False):
        self.node.call("createwallet", name, watch_only, blank, passphrase, avoid_reuse,
                       descriptors, False)
        self.meta[name] = {"descriptors": descriptors, "watch_only": watch_only}

    def unlock(self, name):
        passphrase = self.meta[name].get("wallet_passphrase")
        if passphrase:
            self.node.call("walletpassphrase", passphrase, 100000, wallet=name)

    def use(self, name):
        """The life every spendable wallet has: labels, receipts, a spend with change, a lock."""
        call = self.node.call
        self.unlock(name)
        first = call("getnewaddress", "", wallet=name)
        second = call("getnewaddress", "savings", wallet=name)
        odd = call("getnewaddress", "tab\there and % and \u00e9", wallet=name)
        self.fund(first, 5, "first receipt")
        self.fund(second, "2.5")
        self.fund(odd, 1)
        self.mine()
        call("sendtoaddress", self.mine_to, "1.25", "rent", "landlord", wallet=name)
        self.mine()
        coin = call("listunspent", wallet=name)[0]
        call("lockunspent", False, [{"txid": coin["txid"], "vout": coin["vout"]}], True,
             wallet=name)
        # Left in the mempool: an unconfirmed spend record.
        call("sendtoaddress", self.mine_to, "0.5", wallet=name)

    def capture(self, name):
        call, meta = self.node.call, self.meta[name]
        self.unlock(name)
        out = {
            "getwalletinfo": call("getwalletinfo", wallet=name),
            "getbalances": call("getbalances", wallet=name),
            "listunspent": call("listunspent", 0, wallet=name),
            "listlockunspent": call("listlockunspent", wallet=name),
            "listtransactions": call("listtransactions", "*", 1000, 0, True, wallet=name),
            "listlabels": call("listlabels", wallet=name),
        }
        if meta["descriptors"]:
            out["listdescriptors"] = call("listdescriptors", wallet=name)
            if not meta["watch_only"]:
                out["listdescriptors_secret"] = call("listdescriptors", True, wallet=name)
        addresses = set(meta.pop("addresses", []))
        for label in out["listlabels"]:
            addresses |= set(call("getaddressesbylabel", label, wallet=name))
        addresses |= {u["address"] for u in out["listunspent"] if "address" in u}
        out["getaddressinfo"] = [call("getaddressinfo", a, wallet=name) for a in sorted(addresses)]
        if meta.get("wallet_passphrase"):
            call("walletlock", wallet=name)
        meta["rpc"] = out


def hd_run(rig, outdir):
    call = rig.node.call

    def descriptor(name, phrase, phrase_pass, wallet_pass="", avoid_reuse=False):
        rig.create(name, True, blank=True, avoid_reuse=avoid_reuse)
        params = [phrase, phrase_pass] + ([wallet_pass] if wallet_pass else [])
        call("upgradetohd", *params, wallet=name)
        rig.meta[name] |= {"mnemonic": phrase, "mnemonic_passphrase": phrase_pass,
                           "wallet_passphrase": wallet_pass}
        rig.use(name)

    descriptor("desc-mnemonic", ABANDON, "TREZOR", avoid_reuse=True)
    descriptor("desc-encrypted", LETTER, PHRASE_PASS, WALLET_PASS)

    def import_descriptors(name, items):
        requests = []
        for desc, extra in items:
            check = call("getdescriptorinfo", desc)["checksum"]
            requests.append({"desc": f"{desc}#{check}", "timestamp": 0, **extra})
        result = call("importdescriptors", requests, wallet=name)
        assert all(r["success"] for r in result), result

    rig.create("desc-nomnemonic", True, blank=True)
    import_descriptors("desc-nomnemonic", [
        (f"pkh({TPRV}/44h/1h/0h/0/*)", {"active": True, "range": [0, 9]}),
        (f"pkh({TPRV}/44h/1h/0h/1/*)", {"active": True, "internal": True, "range": [0, 9]}),
        (f"pkh({wif('single')})", {"label": "single key"}),
    ])
    rig.use("desc-nomnemonic")

    tpub = call("getdescriptorinfo", f"pkh({TPRV}/0/*)")["descriptor"].split("#")[0]
    rig.create("desc-watch", True, blank=True, watch_only=True)
    watched = call("getnewaddress", wallet="miner")
    import_descriptors("desc-watch", [
        (tpub, {"active": True, "range": [0, 9]}),
        (f"addr({watched})", {"label": "watched"}),
    ])
    rig.fund(call("getnewaddress", "from xpub", wallet="desc-watch"), 3)
    rig.fund(watched, 2)

    # Legacy (BDB) wallets.
    def legacy(name, phrase, phrase_pass, wallet_pass=""):
        rig.create(name, False, blank=True)
        params = [phrase, phrase_pass] + ([wallet_pass] if wallet_pass else [])
        call("upgradetohd", *params, wallet=name)
        rig.meta[name] |= {"mnemonic": phrase, "mnemonic_passphrase": phrase_pass,
                           "wallet_passphrase": wallet_pass}
        rig.use(name)

    legacy("bdb-hd", LEGAL, "TREZOR")
    call("importprivkey", wif("loose"), "imported", False, wallet="bdb-hd")
    call("importprivkey", wif("loose uncompressed", False), "", False, wallet="bdb-hd")
    a = call("getnewaddress", "cosigner", wallet="bdb-hd")
    multisig = call("addmultisigaddress", 1, [a], "one of one", wallet="bdb-hd")
    rig.fund(multisig["address"], "0.75")
    other = call("getnewaddress", wallet="miner")
    call("importaddress", other, "watched", False, wallet="bdb-hd")
    rig.fund(other, "0.6")

    legacy("bdb-encrypted", LETTER, PHRASE_PASS, WALLET_PASS)

    rig.create("bdb-hdseed", False, blank=True)
    seed = wif("hd seed")
    call("sethdseed", True, seed, wallet="bdb-hdseed")
    rig.meta["bdb-hdseed"]["hdseed_wif"] = seed
    rig.use("bdb-hdseed")

    rig.create("bdb-watch", False, blank=True, watch_only=True)
    key = call("getaddressinfo", call("getnewaddress", wallet="miner"), wallet="miner")
    call("importpubkey", key["pubkey"], "by key", False, wallet="bdb-watch")
    call("importaddress", rig.mine_to, "by address", False, wallet="bdb-watch")
    rig.fund(key["address"], 4)
    rig.mine()

    # CoinJoin denominations beside ordinary coins, in both kinds of wallet. The salt record is
    # written with every wallet; real sessions are the CJ1 rig's.
    for name in ("desc-mnemonic", "bdb-hd"):
        for amount in ("1.00001000", "0.10000100", "0.01000010"):
            rig.fund(call("getnewaddress", wallet=name), amount)
    rig.mine()
    # A migrated wallet: descriptors made by Core from a legacy wallet's keys.
    legacy("desc-migrated", LEGAL, "")
    call("importprivkey", wif("migrated"), "loose", False, wallet="desc-migrated")
    call("migratewallet", wallet="desc-migrated")
    rig.meta["desc-migrated"]["descriptors"] = True
    rig.mine()


def nohd_run(rig, outdir):
    call = rig.node.call
    rig.create("bdb-nonhd", False)
    rig.use("bdb-nonhd")
    call("importprivkey", wif("loose"), "imported", False, wallet="bdb-nonhd")
    rig.create("bdb-nonhd-encrypted", False)
    rig.use("bdb-nonhd-encrypted")
    call("encryptwallet", WALLET_PASS, wallet="bdb-nonhd-encrypted")
    rig.meta["bdb-nonhd-encrypted"]["wallet_passphrase"] = WALLET_PASS
    rig.mine()


def v23_run(rig, outdir):
    for name, descriptors in (("desc-weak", True), ("bdb-weak", False)):
        rig.create(name, descriptors, blank=True)
        rig.node.call("upgradetohd", WEAK, "", wallet=name)
        rig.meta[name] |= {"mnemonic": WEAK, "mnemonic_passphrase": ""}
        rig.use(name)
    rig.mine()


def finish(rig, outdir, version):
    node, walletdir = rig.node, os.path.join(rig.node.datadir, "regtest", "wallets")
    for name, meta in rig.meta.items():
        rig.capture(name)
        if not meta["descriptors"] and not meta["watch_only"]:
            rig.unlock(name)
            path = os.path.join(outdir, f"{name}.dump")
            node.call("dumpwallet", path, wallet=name)
            meta["hdinfo"] = None
            try:
                meta["hdinfo"] = node.call("dumphdinfo", wallet=name)
            except RuntimeError:
                pass
    # Core keeps one BDB environment for a wallet directory; the file is self-contained only once
    # its log sequence numbers are reset, which the unload and the clean stop both do.
    for name in rig.meta:
        node.call("unloadwallet", name)
    node.stop()
    for name, meta in rig.meta.items():
        src = os.path.join(walletdir, name, "wallet.dat")
        if not os.path.exists(src):
            src = os.path.join(walletdir, name)
        shutil.copyfile(src, os.path.join(outdir, f"{name}.dat"))
        # dash-wallet opens the file read-write, so it gets its own copy.
        scratch = os.path.join(node.datadir, "tool", "regtest", "wallets", name)
        os.makedirs(scratch, exist_ok=True)
        shutil.copyfile(src, os.path.join(scratch, "wallet.dat"))
        subprocess.run(
            [f"{node.bindir}/dash-wallet", "-regtest", f"-datadir={node.datadir}/tool",
             f"-wallet={name}", f"-dumpfile={outdir}/{name}.records", "dump"],
            check=True, stdout=subprocess.DEVNULL)
        with open(os.path.join(outdir, f"{name}.json"), "w") as f:
            json.dump({"core": version, **meta}, f, indent=1, ensure_ascii=False,
                      default=lambda d: format(d, "f"))
            f.write("\n")
        print(name, os.path.getsize(os.path.join(outdir, f"{name}.dat")), "bytes")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bindir", required=True)
    parser.add_argument("--bindir23", required=True)
    parser.add_argument("--outdir", required=True)
    parser.add_argument("--workdir", default=None)
    args = parser.parse_args()
    bindir, bindir23 = os.path.expanduser(args.bindir), os.path.expanduser(args.bindir23)
    outdir = os.path.abspath(args.outdir)
    workdir = os.path.abspath(args.workdir or outdir + ".work")
    os.makedirs(outdir, mode=0o700, exist_ok=True)
    os.umask(0o077)
    for run, bins, extra, build in (("v23", bindir23, [], v23_run), ("hd", bindir, [], hd_run),
                                    ("nohd", bindir, ["-usehd=0"], nohd_run)):
        datadir = os.path.join(workdir, run)
        assert not os.path.exists(datadir), f"{datadir} exists"
        node = Node(bins, datadir, extra)
        try:
            version = node.call("getnetworkinfo")["subversion"]
            rig = Rig(node)
            build(rig, outdir)
            finish(rig, outdir, version)
        finally:
            if node.proc.poll() is None:
                node.proc.terminate()
                node.proc.wait(timeout=120)


if __name__ == "__main__":
    sys.exit(main())
