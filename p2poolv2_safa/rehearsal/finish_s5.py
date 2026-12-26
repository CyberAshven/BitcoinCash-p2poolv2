#!/usr/bin/env python3
"""Run Scenario 5 (thread 3 / vout 3) and save full verified rehearsal results."""
import json
import os
import struct
import sys
import time

sys.path.insert(0, "/srv/safa-rehearsal")
import run_rehearsal as rr

DIR = rr.DIR
BIN = rr.BIN

CLAIM1 = "9d566f3ed130a9dc3f66827bb01d492b01428b997564e764556ba6050db9f868"
CLAIM2 = "c424c50be88e77582dca4f857a38837560320f1afde4a298ee5e58908bdb2035"
TOPUP = "22ec43736de8b17712886a43edcb0939e1b10b469b744920df32d2104f686511"
CLAIM3 = "2f9d01ff9a9311ec47b632eb7528236db29d0f4ad992741c9a388c9f933af549"
CLAIM4 = "8dcba96c77299bd8e60cf2c6f4e1d90c0f269a80faac585690f8168699b1a067"


def main() -> None:
    st = json.load(open(f"{DIR}/state.json"))
    assert rr.cli_json("gettxout", st["genesis_txid"], "3") is not None, "vault 3 already spent!"

    rr.spawn(["python3", f"{DIR}/rpc_proxy.py"], f"{DIR}/logs/rpc_proxy.log")
    rr.wait_for_port(49404)
    rr.spawn(["python3", f"{DIR}/win_bridge.py", f"{DIR}/merge-tokens.wins.jsonl", f"{DIR}/claimer-wins.jsonl", f"{DIR}/logs/win_bridge.log"], f"{DIR}/logs/win_bridge.stdout")

    sh3 = rr.hash256(bytes.fromhex(st["vaults"][3]["commitment"])).hex()
    json.dump({
        "tokens": [{
            "category": st["category_wire"],
            "lock_hash": st["lock_hash"],
            "state_hash": sh3,
            "target_bits": "207fffff",
        }]
    }, open(f"{DIR}/merge-tokens.json", "w"), indent=2)

    claimer_t3_path = f"{DIR}/claimer-t3.json"
    p2pool = rr.spawn([f"{BIN}/p2poolv2", "--config", f"{DIR}/p2pool-config.toml"], f"{DIR}/logs/p2pool.stdout")
    rr.wait_for_port(49406)

    c3 = rr.spawn([f"{BIN}/safa", "claimer", claimer_t3_path], f"{DIR}/logs/claimer-t3.log")
    rr.wait_for_event(f"{DIR}/logs/claimer-t3.log", "vault_followed", 0, timeout=30)
    time.sleep(2)

    m = rr.spawn([
        f"{BIN}/sv2_cpu_miner",
        "--pool", "127.0.0.1:49406",
        "--user-identity", f"{st['miner_addr']}.cpu,p2p={st['share_addr']}",
        "--threads", "1",
        "--max-submits-per-minute", "12",
        "--report-secs", "10",
    ], f"{DIR}/logs/miner.log")

    ev5 = rr.wait_for_event(f"{DIR}/logs/claimer-t3.log", "broadcast", 0, timeout=90)
    rr.stop(m, "miner-s5")
    rr.cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    rr.stop(c3, "claimer-t3-done")

    c5 = rr.verify_claim_outputs(ev5["txid"], st, 3, "524995000000000", "scenario5-thread3-claim")
    c4 = rr.verify_claim_outputs(CLAIM4, st, 2, "524980000000000", "verify-thread2-untouched")

    # Collect exact counts & chain record
    def tx_height(txid: str) -> int:
        raw = rr.cli_json("getrawtransaction", txid, "true")
        comm = raw["vout"][0]["tokenData"]["nft"]["commitment"]
        return struct.unpack_from("<I", bytes.fromhex(comm), 4)[0]

    j2 = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    j3 = json.load(open(f"{DIR}/claimer-t3-journal.json"))
    raw_c3 = rr.cli_json("getrawtransaction", CLAIM3, "true")
    assert raw_c3["vin"][0]["txid"] == TOPUP and raw_c3["vin"][0]["vout"] == 0

    reloads_final = [l.strip() for l in open(f"{DIR}/logs/p2pool.stdout") if "Merge-mining 1 token(s)" in l]
    summary = {
        "funding_txid": st["funding_txid"],
        "genesis_txid": st["genesis_txid"],
        "genesis_start_height": st["tip_height"],
        "tip_height_end": int(rr.cli("getblockcount")),
        "category_wire": st["category_wire"],
        "lock_hash": st["lock_hash"],
        "thread2": {
            "claim1": {"txid": CLAIM1, "height": tx_height(CLAIM1)},
            "claim2": {"txid": CLAIM2, "height": tx_height(CLAIM2)},
            "topup": {"txid": TOPUP, "added_sats": 10000},
            "claim3": {"txid": CLAIM3, "height": tx_height(CLAIM3)},
            "claim4_after_restart": {"txid": CLAIM4, "height": tx_height(CLAIM4), "vault_sats": c4["vault_sats"], "tokens": c4["tokens"]},
            "broadcast_count": rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast"),
            "rejected_count": rr.count_events(f"{DIR}/logs/claimer-t2.log", "rejected"),
            "win_dropped_count": rr.count_events(f"{DIR}/logs/claimer-t2.log", "win_dropped"),
            "win_skipped_count": rr.count_events(f"{DIR}/logs/claimer-t2.log", "win_skipped"),
            "journal_claimed": len(j2["claimed"]),
            "journal_dropped": len(j2["dropped"]),
            "journal_pending": len(j2["pending"]),
        },
        "thread3": {
            "claim5": c5,
            "broadcast_count": rr.count_events(f"{DIR}/logs/claimer-t3.log", "broadcast"),
            "rejected_count": rr.count_events(f"{DIR}/logs/claimer-t3.log", "rejected"),
            "win_dropped_count": rr.count_events(f"{DIR}/logs/claimer-t3.log", "win_dropped"),
            "win_skipped_count": rr.count_events(f"{DIR}/logs/claimer-t3.log", "win_skipped"),
            "journal_claimed": len(j3["claimed"]),
            "journal_dropped": len(j3["dropped"]),
            "journal_pending": len(j3["pending"]),
        },
        "p2pool_token_load_lines_total": len(reloads_final),
        "wins_logged_by_p2pool": rr.count_lines(f"{DIR}/merge-tokens.wins.jsonl"),
        "wins_bridged": rr.count_lines(f"{DIR}/claimer-wins.jsonl"),
    }
    json.dump(summary, open(f"{DIR}/results.json", "w"), indent=2)
    print("\n=== ALL 5 SCENARIOS PASSED ===", flush=True)
    print(json.dumps(summary, indent=2), flush=True)


if __name__ == "__main__":
    try:
        main()
    finally:
        rr.cleanup()
