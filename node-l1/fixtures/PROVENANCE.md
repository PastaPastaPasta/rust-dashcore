# Multi-peer block fixture provenance

- Generator: `contrib/node/p3-multi-blocks/make_fixture.py`, the kind `multi-blocks` of
  `contrib/node/pin-recordings/remake.py`.
- Release: `Dash Core version v24.1.0-rc.3`, dashd SHA256 `2878717a0bf08514af8358ba68eec6418bf8256aa46d686a339f3ffabf94082e`.
- Output: `p3_multi_blocks.bin`, SHA256 `6f6e94ca8c606d21f11b59f3eaa64b369f6758521832d3d102b586c405e88531`, 750078 bytes.
- Chain A: 1100 blocks, mock time 1697408000 before generation; the blocks of
  `dashd-p2p/tests/fixtures/dashd-v24/blocks-1100.txt`.
- B prefix: heights 1..100, mock time `SIM_START - 1000 + height - 1` before each block.
- B workload: heights 101..124, mock time `SIM_START - 900 + height - 101` before each block.
- Workload transaction counts (including coinbase): [2, 1, 1, 2, 3, 1, 5, 9, 1, 2, 17, 1, 33, 1, 1, 2, 4, 1, 3, 1, 2, 1, 1, 6].
- B side: heights 101..103 on prefix tip, mock time `SIM_START - 880 + height - 101`.
- Prefix and coinbase-only blocks use `generatetodescriptor raw(51)`; workload uses `generateblock raw(51)`.
- Block 101 fans coinbase 1 into 96 OP_TRUE outputs; later spends consume distinct outputs.
- No noncoinbase workload transaction is 64 bytes long; the 24 coinbases are 64 bytes.
