#!/usr/bin/env python3
"""Continue live rehearsal cleanly from verified claim2 (c424c50b...2035:0) through Scenarios 3, 4, and 5."""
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


def build_and_send_topup_with_tokendata(vault_txid: str, vault_vout: int, add_sats: int, st: dict) -> str:
    v0 = rr.cli_json("gettxout", vault_txid, str(vault_vout))
    assert v0 is not None, "vault output not unspent before top-up"
    old_sats = round(float(v0["value"]) * 100_000_000)
    new_sats = old_sats + add_sats
    token_amount = int(v0["tokenData"]["amount"])
    comm = bytes.fromhex(v0["tokenData"]["nft"]["commitment"])
    cat_wire = bytes.fromhex(v0["tokenData"]["category"])[::-1]
    lock_bc = bytes.fromhex(st["locking_bytecode"])
    redeem = bytes.fromhex(st["redeem_script"])

    utxos = rr.cli_json("listunspent", "1")
    coin = None
    for u in utxos:
        if "tokenData" not in u and round(float(u["amount"]) * 100_000_000) >= add_sats + 50_000:
            coin = u
            break
    assert coin is not None
    coin_sats = round(float(coin["amount"]) * 100_000_000)
    fee_sats = 3_000
    change_sats = coin_sats - add_sats - fee_sats
    change_spk = bytes.fromhex(st["change_script"])

    tx = bytearray()
    tx += struct.pack("<I", 2)
    tx += rr.varint(2)
    tx += bytes.fromhex(vault_txid)[::-1] + struct.pack("<I", vault_vout) + rr.varint(0) + struct.pack("<I", 0xFFFFFFFF)
    tx += bytes.fromhex(coin["txid"])[::-1] + struct.pack("<I", coin["vout"]) + rr.varint(0) + struct.pack("<I", 0xFFFFFFFF)
    tok_prefix = b"\xef" + cat_wire + bytes([0x71]) + rr.varint(len(comm)) + comm + rr.varint(token_amount)
    out0_spk = tok_prefix + lock_bc
    tx += rr.varint(2)
    tx += struct.pack("<q", new_sats) + rr.varint(len(out0_spk)) + out0_spk
    tx += struct.pack("<q", change_sats) + rr.varint(len(change_spk)) + change_spk
    tx += struct.pack("<I", 0)

    prevtxs = [
        {
            "txid": vault_txid,
            "vout": vault_vout,
            "scriptPubKey": st["locking_bytecode"],
            "amount": old_sats / 100_000_000,
            "tokenData": v0["tokenData"],
        },
        {
            "txid": coin["txid"],
            "vout": coin["vout"],
            "scriptPubKey": coin["scriptPubKey"],
            "amount": coin_sats / 100_000_000,
        },
    ]
    signed = rr.cli_json("signrawtransactionwithwallet", tx.hex(), json.dumps(prevtxs))
    assert "hex" in signed, f"signrawtransactionwithwallet failed: {signed}"
    final_hex = rr.splice_input2_scriptsig(signed["hex"], rr.push_data(redeem))
    topup_txid = rr.cli("sendrawtransaction", final_hex)
    print(f"[topup] sent topup_txid={topup_txid} old_sats={old_sats} new_sats={new_sats} fee_sats={fee_sats}", flush=True)
    return topup_txid


def main() -> None:
    st = json.load(open(f"{DIR}/state.json"))
    results = {
        "claim1": {"txid": CLAIM1, "vout0_spent_by": CLAIM2},
        "claim2": rr.verify_claim_outputs(CLAIM2, st, 2, "524990000000000", "scenario2-claim2"),
    }

    raw_c1 = rr.cli_json("getrawtransaction", CLAIM1, "true")
    v0_c1 = raw_c1["vout"][0]
    comm_c1 = v0_c1["tokenData"]["nft"]["commitment"]
    h1 = struct.unpack_from("<I", bytes.fromhex(comm_c1), 4)[0]
    assert v0_c1["tokenData"]["amount"] == "524995000000000"
    results["claim1"] = {"txid": CLAIM1, "thread": 2, "height": h1, "vault_tokens": "524995000000000", "commitment": comm_c1}
    print(f"[verify] scenario1-claim1 (confirmed & spent by claim2): txid={CLAIM1} height={h1} vault_tokens=524995000000000", flush=True)
    rr.spawn(["python3", f"{DIR}/rpc_proxy.py"], f"{DIR}/logs/rpc_proxy.log")
    rr.wait_for_port(49404)
    rr.spawn(["python3", f"{DIR}/win_bridge.py", f"{DIR}/merge-tokens.wins.jsonl", f"{DIR}/claimer-wins.jsonl", f"{DIR}/logs/win_bridge.log"], f"{DIR}/logs/win_bridge.stdout")

    claimer_t2_path = f"{DIR}/claimer-t2.json"
    claimer_t2 = json.load(open(claimer_t2_path))
    claimer_t2["delay_seconds"] = [1, 1]
    claimer_t2["poll_seconds"] = 2
    json.dump(claimer_t2, open(claimer_t2_path, "w"), indent=2)

    c2 = rr.spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")
    rr.spawn([f"{BIN}/p2poolv2", "--config", f"{DIR}/p2pool-config.toml"], f"{DIR}/logs/p2pool.stdout")
    rr.wait_for_port(49406)

    def start_miner():
        return rr.spawn([
            f"{BIN}/sv2_cpu_miner",
            "--pool", "127.0.0.1:49406",
            "--user-identity", f"{st['miner_addr']}.cpu,p2p={st['share_addr']}",
            "--threads", "1",
            "--max-submits-per-minute", "12",
            "--report-secs", "10",
        ], f"{DIR}/logs/miner.log")

    # ---------------- SCENARIO 3: Top-up on thread 2 ----------------
    print("\n=== SCENARIO 3: Top-up on thread 2 ===", flush=True)
    followed_before = rr.count_events(f"{DIR}/logs/claimer-t2.log", "vault_followed")
    topup_txid = build_and_send_topup_with_tokendata(CLAIM2, 0, 10_000, st)
    rr.cli("generatetoaddress", "1", st["mine_addr"])
    ev_tu = rr.wait_for_event(f"{DIR}/logs/claimer-t2.log", "vault_followed", followed_before, timeout=30)
    assert ev_tu["vault"] == {"txid": topup_txid, "vout": 0}, f"unexpected vault_followed: {ev_tu}"
    assert ev_tu["commitment"] == results["claim2"]["commitment"], "top-up changed commitment!"
    tu_out = rr.cli_json("gettxout", topup_txid, "0")
    tu_sats = round(float(tu_out["value"]) * 100_000_000)
    assert tu_sats == results["claim2"]["vault_sats"] + 10_000
    print(f"[verify] claimer followed top-up {topup_txid}:0 with unchanged commitment, vault_sats={tu_sats}", flush=True)

    sent_before = rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    m = start_miner()
    ev3 = rr.wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", sent_before, timeout=90)
    rr.stop(m, "miner-s3")
    rr.cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["topup"] = {"txid": topup_txid, "vault_sats_after_topup": tu_sats, "added_sats": 10_000}
    results["claim3"] = rr.verify_claim_outputs(ev3["txid"], st, 2, "524985000000000", "scenario3-claim3-after-topup")
    assert results["claim3"]["height"] > results["claim2"]["height"]
    raw_c3 = rr.cli_json("getrawtransaction", ev3["txid"], "true")
    assert raw_c3["vin"][0]["txid"] == topup_txid and raw_c3["vin"][0]["vout"] == 0
    print(f"[verify] claim3 spent topped-up outpoint {topup_txid}:0", flush=True)

    # ---------------- SCENARIO 4: Restart claimer between win and claim ----------------
    print("\n=== SCENARIO 4: Claimer restart between win and claim ===", flush=True)
    rr.stop(c2, "claimer-t2-pre-restart")
    claimer_t2["delay_seconds"] = [15, 15]
    claimer_t2["poll_seconds"] = 2
    json.dump(claimer_t2, open(claimer_t2_path, "w"), indent=2)
    c2 = rr.spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")
    time.sleep(1)

    sent_before = rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    j = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    # Capture fresh win and verify it lands in journal.wins with pending empty and future ready timestamp
    for attempt in range(4):
        wins_before = rr.count_lines(f"{DIR}/claimer-wins.jsonl")
        m = start_miner()
        rr.wait_for_lines(f"{DIR}/claimer-wins.jsonl", wins_before + 1, timeout=90)
        rr.stop(m, f"miner-s4-{attempt}")
        time.sleep(3)
        j = json.load(open(f"{DIR}/claimer-t2-journal.json"))
        if len(j["wins"]) >= 1 and len(j["pending"]) == 0 and rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast") == sent_before:
            break
    assert len(j["wins"]) >= 1, f"expected win saved in journal, got {j}"
    assert len(j["delays"]) >= 1, f"expected delay saved in journal, got {j['delays']}"
    assert len(j["pending"]) == 0, f"expected pending empty before delay, got {j['pending']}"
    assert rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast") == sent_before, "claim broadcast too early!"
    saved_ready = next(iter(j["delays"].values()))
    saved_win_id = next(iter(j["delays"].keys()))
    print(f"[verify] ingested win saved in journal before delay: win={saved_win_id[:16]}... wins={len(j['wins'])} ready={saved_ready} now={int(time.time())} pending=0", flush=True)

    rr.stop(c2, "claimer-t2-mid-delay")
    assert rr.cli_json("gettxout", ev3["txid"], "0") is not None, "claim3:0 spent before restart!"
    c2 = rr.spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")

    ev4 = rr.wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", sent_before, timeout=60)
    rr.cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    assert rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast") == sent_before + 1, "duplicate broadcast after restart!"
    results["claim4"] = rr.verify_claim_outputs(ev4["txid"], st, 2, "524980000000000", "scenario4-claim4-after-restart")
    assert results["claim4"]["height"] > results["claim3"]["height"]
    j_after = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    results["restart_check"] = {
        "saved_win_id": saved_win_id,
        "saved_ready_ts": saved_ready,
        "journal_claimed_count": len(j_after["claimed"]),
        "journal_dropped_count": len(j_after["dropped"]),
        "journal_pending_count": len(j_after["pending"]),
    }
    rr.stop(c2, "claimer-t2-done")

    # ---------------- SCENARIO 5: Win on another thread (thread 3 / vout 3) ----------------
    print("\n=== SCENARIO 5: Win on thread 3 (vout 3) ===", flush=True)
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
    claimer_t3 = {
        "deployment": "deployment.json",
        "vault": {"txid": st["genesis_txid"], "vout": 3},
        "token_file": "merge-tokens.json",
        "wins_log": "claimer-wins.jsonl",
        "payout_scripts": [st["miner_script"]],
        "split_scripts": [st["donation_script"], st["fee_script"]],
        "rpc": {
            "url": "http://127.0.0.1:49404",
            "username": "rehearsal",
            "password_file": "rpc-password.txt",
        },
        "fee_rate": 1,
        "delay_seconds": [1, 1],
        "poll_seconds": 2,
        "journal": "claimer-t3-journal.json",
    }
    json.dump(claimer_t3, open(claimer_t3_path, "w"), indent=2)

    c3 = rr.spawn([f"{BIN}/safa", "claimer", claimer_t3_path], f"{DIR}/logs/claimer-t3.log")
    rr.wait_for_event(f"{DIR}/logs/claimer-t3.log", "state_written", 0, timeout=30)
    time.sleep(2)

    m = start_miner()
    ev5 = rr.wait_for_event(f"{DIR}/logs/claimer-t3.log", "broadcast", 0, timeout=90)
    rr.stop(m, "miner-s5")
    rr.cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["claim5_thread3"] = rr.verify_claim_outputs(ev5["txid"], st, 3, "524995000000000", "scenario5-thread3-claim")
    t2_check = rr.cli_json("gettxout", ev4["txid"], "0")
    assert t2_check is not None and t2_check["tokenData"]["amount"] == "524980000000000"
    print("[verify] thread 2 vault remains untouched at 524980000000000 tokens", flush=True)

    reloads_final = [l.strip() for l in open(f"{DIR}/logs/p2pool.stdout") if "Merge-mining 1 token(s)" in l]
    results["p2pool_token_loads_total"] = len(reloads_final)
    results["wins_logged_by_p2pool"] = rr.count_lines(f"{DIR}/merge-tokens.wins.jsonl")
    results["wins_bridged"] = rr.count_lines(f"{DIR}/claimer-wins.jsonl")
    results["t2_broadcast_count"] = rr.count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    results["t3_broadcast_count"] = rr.count_events(f"{DIR}/logs/claimer-t3.log", "broadcast")
    results["t2_rejected_count"] = rr.count_events(f"{DIR}/logs/claimer-t2.log", "rejected")
    results["t3_rejected_count"] = rr.count_events(f"{DIR}/logs/claimer-t3.log", "rejected")
    results["t2_win_dropped_count"] = rr.count_events(f"{DIR}/logs/claimer-t2.log", "win_dropped")
    results["t3_win_dropped_count"] = rr.count_events(f"{DIR}/logs/claimer-t3.log", "win_dropped")
    results["tip_height_end"] = int(rr.cli("getblockcount"))
    results["genesis_txid"] = st["genesis_txid"]
    results["funding_txid"] = st["funding_txid"]
    results["category_wire"] = st["category_wire"]
    results["lock_hash"] = st["lock_hash"]
    results["genesis_start_height"] = st["tip_height"]

    json.dump(results, open(f"{DIR}/results.json", "w"), indent=2)
    print("\n=== ALL 5 SCENARIOS PASSED ===", flush=True)
    print(json.dumps(results, indent=2), flush=True)


if __name__ == "__main__":
    try:
        main()
    finally:
        rr.cleanup()
