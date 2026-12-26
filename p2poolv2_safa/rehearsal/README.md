# Rehearsal of a SAFA launch on a private regtest, 26 December 2026

These scripts drove the rehearsal whose results stand in `../README.md` and `../REVIEW.md`: the real `safa`, `p2poolv2`, `p2poolv2_cli` and `sv2_cpu_miner`, built at `4152cb7d`, against Bitcoin Cash Node with merge request 2184 on 127.0.0.1.

They were deleted with the test folder after the run, before anybody had committed them, and restored from the transcript the same day. Only the paths were changed, to `/srv`. They were not run again after that.

| File | What it does |
| --- | --- |
| [SETUP.md](SETUP.md) | The commands before the scenarios: node, wallet, genesis, settings |
| `rpc_proxy.py` | Passes calls on to the node and answers `getblockchaininfo` with `chip` in place of `regtest`, because the claimer refuses regtest on purpose |
| `win_bridge.py` | Rewrites the `nBits` of a regtest proof from `0x207fffff` to `0x1d00ffff` and searches the nonce again, because the covenant refuses regtest work |
| `run_rehearsal.py` | Scenarios 1 and 2: a win and its claim, then a second win on the same thread |
| `finish_s3_s4_s5.py` | Scenarios 3 and 4: a top-up, and a restart of the claimer between a win and its claim |
| `finish_s5.py` | Scenario 5: a win on another thread |

The two adapters exist for this test only. A run on chipnet needs neither of them, and it is still open: the check for the chain name `chip`, real chipnet headers and the relay between chipnet nodes have not been tried.

The scripts hold the transaction ids of that run (`CLAIM1`, `CLAIM2`). For a new run take the ids that your own node prints.
