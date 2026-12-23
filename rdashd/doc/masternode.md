# Running a masternode

rdashd runs a masternode on testnet, devnets and regtest. On mainnet it refuses `masternodeblsprivkey`.

rdashd is the operator's node: it needs the operator key and nothing else. The collateral, and the
owner, voting and payout keys, stay in a Dash Core wallet, which also sends the registration.

The `rdash-cli` commands below ask the service that [install.md](install.md) sets up:

```bash
alias rdash-cli='sudo -u rdashd rdash-cli -conf=/etc/rdashd/dash.conf -datadir=/var/lib/rdashd'
```

## Set up

1. Let rdashd sync, with `testnet=1` in its `dash.conf`, the default `txindex=1` and no `prune`. Its P2P
   port must be reachable at a public IPv4 address (19999 on testnet).
2. Make the operator key:

   ```bash
   rdash-cli bls generate
   ```

   Keep `secret` for step 4. `public` is the operator public key.
3. In the Dash Core wallet that holds the collateral and the fee, register it:

   ```bash
   dash-cli -testnet protx register_fund "<collateral address>" '["<public IP>:19999"]' \
     "<owner address>" "<operator public key>" "<voting address>" 0 "<payout address>" "<funded address>"
   ```

   Use new addresses for the first, the owner, the voting and the payout address. This sends 1000
   tDASH to the collateral address. It prints the ProTx hash.
4. Add to rdashd's `dash.conf`, readable by the service's user only, and restart rdashd:

   ```ini
   testnet=1
   masternodeblsprivkey=<secret>

   [test]
   externalip=<public IP>
   ```

5. After the registration has confirmed:

   ```bash
   rdash-cli masternode status
   ```

   `"state": "READY"` is what you want. `WAITING_FOR_PROTX` means that no confirmed registration has
   this operator key.

`rdash-cli protx info <ProTx hash>` shows the same node from the network's side:
`PoSePenalty` should stay 0 and `PoSeBanHeight` -1.

## Swapping with dashd

A masternode is its operator key and its address, so a dashd masternode can move to rdashd and back
with no new registration: stop the one, wait until it has exited, start the other with the same
`masternodeblsprivkey` and `externalip`. **Never run both at once.** Two nodes with one key can contradict
each other in quorum sessions, and that can get the masternode banned.

## Maintenance

`protx update_service`, `update_registrar` and `revoke` need a wallet, which a masternode can't have, so
send them from the Dash Core wallet. If the masternode was banned, `protx update_service` from there
revives it.
