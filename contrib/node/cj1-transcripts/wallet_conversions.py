#!/usr/bin/env python3
"""Wallets of rdashd and of dashd convert denominations with each other (US-CJS-04, US-CJ-07).

The network and the checks are wallet_mixing.py's. Two wallets start with more coins of the smallest
denomination than their goal has room for, and two with coins of the next and none of the smallest,
one of rdashd and one of dashd each: the first promote and the others demote, ten to one, with each
other. A wallet that converted has neither a surplus nor a shortage left, so each does it once.
"""
from decimal import Decimal

import capture
import wallet_mixing as base
from wallet_mixing import ROUNDS, WALLET, number, say, steps

SMALL, LARGE = Decimal('0.00100001'), Decimal('0.0100001')
# The most that Core takes for a collateral: such a coin is never denominated.
COLLATERAL = Decimal('0.0004')
# `-coinjoindenomsgoal` is 10: from 20 coins on a denomination has a surplus.
SURPLUS = 20
# name, program, the coins it starts with
CLIENTS = (('dashd-promotes', 'dashd', SMALL, SURPLUS), ('rdashd-promotes', 'rdashd', SMALL, SURPLUS),
           ('dashd-demotes', 'dashd', LARGE, 4), ('rdashd-demotes', 'rdashd', LARGE, 4))
# Small coins in and out, large coins in and out.
PROMOTED, DEMOTED = (10, 0, 0, 1), (0, 10, 1, 0)


class Shapes:
    """What each wallet put into the mixing transactions and took out, by denomination."""

    def __init__(self, net, clients):
        self.net, self.clients, self.seen, self.outputs, self.mine = net, clients, {}, {}, {}

    def output(self, txid, n):
        if txid not in self.outputs:
            tx = self.net.controller.rpc('getrawtransaction', txid, True)
            self.outputs[txid] = [(number(o['value']), o['scriptPubKey'].get('address')) for o in tx['vout']]
        return self.outputs[txid][n]

    def owner(self, address):
        if address not in self.mine:
            self.mine[address] = next((c.name for c in self.clients if c.rpc('getaddressinfo', address)['ismine']), None)
        return self.mine[address]

    def update(self):
        """{txid: {wallet: (small in, small out, large in, large out)}}"""
        for txid in capture.accepted_dstx(self.net):
            if txid in self.seen:
                continue
            tx = self.net.controller.rpc('getrawtransaction', txid, True)
            coins = [(0, self.output(i['txid'], i['vout'])) for i in tx['vin']]
            coins += [(1, self.output(txid, n)) for n in range(len(tx['vout']))]
            found = {}
            for side, (value, address) in coins:
                counts = found.setdefault(self.owner(address), [0, 0, 0, 0])
                counts[side + (2 if value == LARGE else 0)] += 1
                assert value in (SMALL, LARGE), f'{txid}: {value}'
            self.seen[txid] = {name: tuple(counts) for name, counts in found.items()}
        return self.seen


def run(net, args):
    clients, expected = [], {}
    for name, program, value, count in CLIENTS:
        node = net.wallet_node(name, program)
        node.rpc('createwallet', WALLET, False, False, '', False, True, False)
        clients.append(node)
        expected[name] = PROMOTED if value == SMALL else DEMOTED
        if program == 'rdashd':
            net.ours.append(node)
    others = {program: net.wallet_node(f'other-{program}', program) for program in ('dashd', 'rdashd')}
    base.add_partner(net)
    net.first_height = net.controller.rpc('getblockcount') + 1
    for node, (_, _, value, count) in zip(clients, CLIENTS):
        # A transaction for each coin: a session takes only one coin of each.
        for _ in range(count):
            net.controller.rpc('sendtoaddress', node.rpc('getnewaddress'), str(value))
        net.controller.rpc('sendmany', '', {node.rpc('getnewaddress'): str(COLLATERAL) for _ in range(8)})
        net.mine(1)
    net.mine(2)
    base.finish_sync(net, [*clients, net.partner])
    say(f'masternodes on {net.masternode_program}; {[(n.name, n.rpc("getnetworkinfo")["subversion"]) for n in net.nodes]}')
    for c in (*clients, net.partner):
        c.rpc('coinjoin', 'start')

    shapes = Shapes(net, [*clients, net.partner])

    def conversions():
        """How often each wallet converted."""
        seen = shapes.update().values()
        return {name: sum(s.get(name) == shape for s in seen) for name, shape in expected.items()}

    for step in steps(net, clients, args.seconds, 'a conversion by each wallet'):
        done = conversions()
        if step % 30 == 0:
            say(f'step {step}: {len(shapes.seen)} mixing transactions; {done}')
        if all(done.values()):
            break
    base.stop_mixing(net, clients)
    say(f'{conversions()} in {len(shapes.seen)} mixing transactions')
    for txid, wallets in shapes.seen.items():
        converts = {name for name, shape in wallets.items() if shape == expected.get(name)}
        for name in wallets.keys() - converts:
            small_in, small_out, large_in, large_out = wallets[name]
            assert small_in == small_out and large_in == large_out and not (small_in and large_in), wallets
        if converts:
            say(f'{txid[:16]}: {wallets}')
    for name, count in conversions().items():
        assert count == 1, f'{name} converted {count} times'

    for node in clients:
        other = others['dashd' if node in net.ours else 'rdashd']
        base.check_wallet(net, node, other, args.rdash_wallet)
        other.rpc('unloadwallet', node.name)
        rounds = sorted(u['coinjoin_rounds'] for u in base.denominated(node))
        say(f'{node.name}: the same in the other program; coins of {rounds} rounds, target {ROUNDS}')
    say(f'pass: masternodes on {net.masternode_program}, {len(shapes.seen)} mixing transactions')


if __name__ == '__main__':
    base.main(run)
