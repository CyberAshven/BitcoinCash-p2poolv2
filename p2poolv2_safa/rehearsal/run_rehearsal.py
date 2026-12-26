#!/usr/bin/env python3
"""Full end-to-end live SAFA v2 rehearsal on private BCHN MR 2184 regtest."""
import hashlib
import json
import os
import shutil
import signal
import struct
import subprocess
import sys
import time

DIR = "/srv/safa-rehearsal"
BIN = "/srv/cargo-target-p2pool-tsafa/debug"
CLI = [
    "docker", "exec", "safa-rehearsal-bchn",
    "bitcoin-cli", "-datadir=/data", "-regtest", "-rpcport=49401",
    "-rpcuser=rehearsal", "-rpcpassword=rehearsalpass", "-rpcwallet=owner",
]

PROCS: list[subprocess.Popen] = []


def cli(*args: str) -> str:
    return subprocess.check_output(CLI + list(args), text=True).strip()


def cli_json(*args: str):
    return json.loads(cli(*args))


def hash256(data: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


def varint(n: int) -> bytes:
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xfd" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xfe" + struct.pack("<I", n)
    return b"\xff" + struct.pack("<Q", n)


def push_data(data: bytes) -> bytes:
    n = len(data)
    if n < 0x4C:
        return bytes([n]) + data
    if n <= 0xFF:
        return bytes([0x4C, n]) + data
    if n <= 0xFFFF:
        return bytes([0x4D]) + struct.pack("<H", n) + data
    return bytes([0x4E]) + struct.pack("<I", n) + data


def read_varint(buf: bytes, off: int) -> tuple[int, int]:
    b = buf[off]
    if b < 0xFD:
        return b, off + 1
    if b == 0xFD:
        return struct.unpack_from("<H", buf, off + 1)[0], off + 3
    if b == 0xFE:
        return struct.unpack_from("<I", buf, off + 1)[0], off + 5
    return struct.unpack_from("<Q", buf, off + 1)[0], off + 9


def splice_input2_scriptsig(raw_tx_hex: str, scriptsig: bytes) -> str:
    raw = bytes.fromhex(raw_tx_hex)
    off = 4  # version
    n_in, off = read_varint(raw, off)
    assert n_in >= 1
    off += 36  # prevout
    old_len, after_len = read_varint(raw, off)
    rest_start = after_len + old_len
    new_tx = raw[:off] + varint(len(scriptsig)) + scriptsig + raw[rest_start:]
    return new_tx.hex()


def spawn(cmd: list[str], stdout_path: str, stderr_to_stdout: bool = True) -> subprocess.Popen:
    out = open(stdout_path, "a")
    err = out if stderr_to_stdout else open(stdout_path + ".err", "a")
    p = subprocess.Popen(cmd, stdout=out, stderr=err, stdin=subprocess.DEVNULL)
    PROCS.append(p)
    return p


def stop(p: subprocess.Popen | None, name: str) -> None:
    if p is None or p.poll() is not None:
        return
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait(timeout=5)
    print(f"[stop] {name} exited {p.returncode}", flush=True)


def cleanup() -> None:
    for p in reversed(PROCS):
        if p.poll() is None:
            try:
                p.terminate()
            except Exception:
                pass
    deadline = time.time() + 8
    for p in reversed(PROCS):
        rem = max(0.1, deadline - time.time())
        if p.poll() is None:
            try:
                p.wait(timeout=rem)
            except subprocess.TimeoutExpired:
                p.kill()


def read_events(log_path: str) -> list[dict]:
    events = []
    if not os.path.exists(log_path):
        return events
    with open(log_path) as f:
        for line in f:
            s = line.strip()
            if s.startswith("{"):
                try:
                    events.append(json.loads(s))
                except json.JSONDecodeError:
                    pass
    return events


def wait_for_event(log_path: str, event_name: str, skip_count: int, timeout: float = 90.0) -> dict:
    deadline = time.time() + timeout
    while time.time() < deadline:
        evts = read_events(log_path)
        for e in evts:
            if e.get("event") == "rejected":
                raise RuntimeError(f"claim_rejected in {log_path}: {e}")
        matches = [e for e in evts if e.get("event") == event_name]
        if len(matches) > skip_count:
            return matches[skip_count]
        time.sleep(0.5)
    tail = open(log_path).read()[-2000:] if os.path.exists(log_path) else "(missing)"
    raise TimeoutError(f"timed out waiting for {event_name} (#{skip_count+1}) in {log_path}\n{tail}")


def count_events(log_path: str, event_name: str) -> int:
    return sum(1 for e in read_events(log_path) if e.get("event") == event_name)


def count_lines(path: str) -> int:
    if not os.path.exists(path):
        return 0
    with open(path) as f:
        return sum(1 for line in f if line.strip())


def wait_for_lines(path: str, target: int, timeout: float = 90.0) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if count_lines(path) >= target:
            return
        time.sleep(0.25)
    raise TimeoutError(f"timed out waiting for {target} lines in {path} (got {count_lines(path)})")


def wait_for_port(port: int, timeout: float = 30.0) -> None:
    import socket
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.25)
    raise TimeoutError(f"port {port} did not open")


def verify_claim_outputs(txid: str, st: dict, expected_thread: int, expected_vault_tokens: str, label: str) -> dict:
    expected = {
        1: (st["miner_script"], "4900500000"),
        2: (st["donation_script"], "50000000"),
        3: (st["fee_script"], "49500000"),
    }
    for v, (spk, amt) in expected.items():
        out = cli_json("gettxout", txid, str(v))
        assert out is not None, f"{label}: missing vout {v}"
        assert out["scriptPubKey"]["hex"] == spk, (label, v, out["scriptPubKey"]["hex"], spk)
        assert out["tokenData"]["amount"] == amt, (label, v, out["tokenData"]["amount"], amt)
        assert out["tokenData"]["category"] == st["funding_txid"], (label, v, "category mismatch")
    v0 = cli_json("gettxout", txid, "0")
    assert v0 is not None, f"{label}: missing vault vout 0"
    assert v0["scriptPubKey"]["hex"] == st["locking_bytecode"], f"{label}: wrong vault script"
    assert v0["tokenData"]["category"] == st["funding_txid"]
    assert v0["tokenData"]["amount"] == expected_vault_tokens, (label, v0["tokenData"]["amount"], expected_vault_tokens)
    assert v0["tokenData"]["nft"]["capability"] == "mutable"
    comm = v0["tokenData"]["nft"]["commitment"]
    comm_b = bytes.fromhex(comm)
    assert len(comm_b) == 12
    thr = struct.unpack_from("<I", comm_b, 0)[0]
    h = struct.unpack_from("<I", comm_b, 4)[0]
    bits = comm_b[8:12][::-1].hex()
    assert thr == expected_thread, (label, thr, expected_thread)
    sats = round(float(v0["value"]) * 100_000_000)
    print(f"[verify] {label}: txid={txid} thread={thr} height={h} target_bits={bits} vault_sats={sats} vault_tokens={expected_vault_tokens} recipient_outputs=4900500000/50000000/49500000", flush=True)
    return {"txid": txid, "thread": thr, "height": h, "bits": bits, "vault_sats": sats, "commitment": comm, "tokens": expected_vault_tokens}


def build_and_send_topup(vault_txid: str, vault_vout: int, add_sats: int, st: dict) -> str:
    v0 = cli_json("gettxout", vault_txid, str(vault_vout))
    assert v0 is not None, "vault output not unspent before top-up"
    old_sats = round(float(v0["value"]) * 100_000_000)
    new_sats = old_sats + add_sats
    token_amount = int(v0["tokenData"]["amount"])
    comm = bytes.fromhex(v0["tokenData"]["nft"]["commitment"])
    cat_wire = bytes.fromhex(v0["tokenData"]["category"])[::-1]
    lock_bc = bytes.fromhex(st["locking_bytecode"])
    redeem = bytes.fromhex(st["redeem_script"])

    # Pick a mature spendable P2PKH wallet UTXO without tokens
    utxos = cli_json("listunspent", "1")
    coin = None
    for u in utxos:
        if "tokenData" not in u and round(float(u["amount"]) * 100_000_000) >= add_sats + 50_000:
            coin = u
            break
    assert coin is not None, "no suitable wallet UTXO for top-up"
    coin_sats = round(float(coin["amount"]) * 100_000_000)
    fee_sats = 3_000  # generous fee (> 1 sat/B for ~1.65 kB top-up tx)
    change_sats = coin_sats - add_sats - fee_sats
    assert change_sats >= 546
    change_spk = bytes.fromhex(st["change_script"])

    # Build unsigned tx: input 0 = vault, input 1 = wallet coin
    tx = bytearray()
    tx += struct.pack("<I", 2)
    tx += varint(2)
    tx += bytes.fromhex(vault_txid)[::-1] + struct.pack("<I", vault_vout) + varint(0) + struct.pack("<I", 0xFFFFFFFF)
    tx += bytes.fromhex(coin["txid"])[::-1] + struct.pack("<I", coin["vout"]) + varint(0) + struct.pack("<I", 0xFFFFFFFF)
    # 2 outputs: output 0 = vault (exact token + commitment + old_sats + add_sats), output 1 = change
    tok_prefix = b"\xef" + cat_wire + bytes([0x71]) + varint(len(comm)) + comm + varint(token_amount)
    out2_spk = tok_prefix + lock_bc
    tx += varint(2)
    tx += struct.pack("<q", new_sats) + varint(len(out2_spk)) + out2_spk
    tx += struct.pack("<q", change_sats) + varint(len(change_spk)) + change_spk
    tx += struct.pack("<I", 0)

    prevtxs = [
        {
            "txid": vault_txid,
            "vout": vault_vout,
            "scriptPubKey": st["locking_bytecode"],
            "amount": old_sats / 100_000_000,
        },
        {
            "txid": coin["txid"],
            "vout": coin["vout"],
            "scriptPubKey": coin["scriptPubKey"],
            "amount": coin_sats / 100_000_000,
        },
    ]
    signed = cli_json("signrawtransactionwithwallet", tx.hex(), json.dumps(prevtxs))
    assert "hex" in signed, f"signrawtransactionwithwallet failed: {signed}"
    final_hex = splice_input2_scriptsig(signed["hex"], push_data(redeem))
    topup_txid = cli("sendrawtransaction", final_hex)
    print(f"[topup] sent topup_txid={topup_txid} old_sats={old_sats} new_sats={new_sats} fee_sats={fee_sats}", flush=True)
    return topup_txid


def main() -> None:
    st = json.load(open(f"{DIR}/state.json"))
    results = {}

    # Reset pool/wins/journal files cleanly (keeping genesis on chain!)
    for rel in [
        "pool-data/store.db", "logs/p2pool.stdout", "logs/p2pool.stdout",
        "logs/miner.log", "logs/win_bridge.log", "logs/rpc_proxy.log",
        "logs/claimer-t2.log", "logs/claimer-t3.log",
        "merge-tokens.wins.jsonl", "merge-tokens.leaves.jsonl",
        "claimer-wins.jsonl", "claimer-t2-journal.json", "claimer-t3-journal.json",
        "claimer-t2-journal.json.lock", "claimer-t3-journal.json.lock",
        "merge-tokens.json.lock",
    ]:
        p = os.path.join(DIR, rel)
        if os.path.isdir(p):
            shutil.rmtree(p)
        elif os.path.exists(p):
            os.remove(p)
    open(f"{DIR}/claimer-wins.jsonl", "w").close()

    # Check both genesis vaults are still unspent
    for v in (2, 3):
        u = cli_json("gettxout", st["genesis_txid"], str(v))
        assert u is not None, f"genesis vault {v} already spent!"

    # Reset merge-tokens.json to thread 2 genesis state
    sh0 = hash256(bytes.fromhex(st["vaults"][2]["commitment"])).hex()
    json.dump({
        "tokens": [{
            "category": st["category_wire"],
            "lock_hash": st["lock_hash"],
            "state_hash": sh0,
            "target_bits": "203fffff",
        }]
    }, open(f"{DIR}/merge-tokens.json", "w"), indent=2)

    # Confirm genesis claimer config
    claimer_t2_path = f"{DIR}/claimer-t2.json"
    claimer_t0 = json.load(open(f"{DIR}/claimer-t0.json"))
    claimer_t0["vault"] = {"txid": st["genesis_txid"], "vout": 2}
    claimer_t0["journal"] = "claimer-t2-journal.json"
    claimer_t0["delay_seconds"] = [1, 1]
    claimer_t0["poll_seconds"] = 2
    json.dump(claimer_t0, open(claimer_t2_path, "w"), indent=2)

    # Start loopback RPC proxy and win bridge
    spawn(["python3", f"{DIR}/rpc_proxy.py"], f"{DIR}/logs/rpc_proxy.log")
    wait_for_port(49404)
    spawn(["python3", f"{DIR}/win_bridge.py", f"{DIR}/merge-tokens.wins.jsonl", f"{DIR}/claimer-wins.jsonl", f"{DIR}/logs/win_bridge.log"], f"{DIR}/logs/win_bridge.stdout")

    # Pre-start sync for thread 2
    once_out = subprocess.check_output([f"{BIN}/safa", "claimer", "--once", claimer_t2_path], text=True)
    print(f"[pre-sync] {once_out.strip()}", flush=True)

    # Start thread-0 claimer and p2poolv2
    c0 = spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")
    p2pool = spawn([f"{BIN}/p2poolv2", "--config", f"{DIR}/p2pool-config.toml"], f"{DIR}/logs/p2pool.stdout")
    wait_for_port(49406)

    def start_miner() -> subprocess.Popen:
        return spawn([
            f"{BIN}/sv2_cpu_miner",
            "--pool", "127.0.0.1:49406",
            "--user-identity", f"{st['miner_addr']}.cpu,p2p={st['share_addr']}",
            "--threads", "1",
            "--max-submits-per-minute", "12",
            "--report-secs", "10",
        ], f"{DIR}/logs/miner.log")

    # ---------------- SCENARIO 1: First win on thread 2 ----------------
    print("\n=== SCENARIO 1: First win on thread 2 ===", flush=True)
    m = start_miner()
    ev1 = wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", 0, timeout=90)
    stop(m, "miner-s1")
    cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["claim1"] = verify_claim_outputs(ev1["txid"], st, 2, "524995000000000", "scenario1-claim1")
    results["claim1_fee_wait_state"] = json.load(open(f"{DIR}/merge-tokens.json"))["tokens"][0]

    # ---------------- SCENARIO 2: Second win on same thread 2 ----------------
    print("\n=== SCENARIO 2: Second win on same thread 2 ===", flush=True)
    sent_before = count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    m = start_miner()
    ev2 = wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", sent_before, timeout=90)
    stop(m, "miner-s2")
    cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["claim2"] = verify_claim_outputs(ev2["txid"], st, 2, "524990000000000", "scenario2-claim2")
    assert results["claim2"]["height"] > results["claim1"]["height"]
    reloads = [l for l in open(f"{DIR}/logs/p2pool.stdout") if "Merge-mining 1 token(s)" in l]
    print(f"[verify] p2poolv2 token reload log count so far: {len(reloads)}", flush=True)
    assert len(reloads) >= 2, f"expected >=2 token load log lines, got {reloads}"

    # ---------------- SCENARIO 3: Top-up on thread 2 while claimer running ----------------
    print("\n=== SCENARIO 3: Top-up on thread 2 ===", flush=True)
    followed_before = count_events(f"{DIR}/logs/claimer-t2.log", "vault_followed")
    topup_txid = build_and_send_topup(ev2["txid"], 0, 10_000, st)
    cli("generatetoaddress", "1", st["mine_addr"])
    ev_tu = wait_for_event(f"{DIR}/logs/claimer-t2.log", "vault_followed", followed_before, timeout=30)
    assert ev_tu["vault"] == {"txid": topup_txid, "vout": 0}, f"unexpected vault_followed: {ev_tu}"
    assert ev_tu["commitment"] == results["claim2"]["commitment"], "top-up changed commitment!"
    print(f"[verify] claimer followed top-up {topup_txid}:0 with unchanged commitment", flush=True)
    tu_out = cli_json("gettxout", topup_txid, "0")
    tu_sats = round(float(tu_out["value"]) * 100_000_000)
    assert tu_sats == results["claim2"]["vault_sats"] + 10_000

    sent_before = count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    m = start_miner()
    ev3 = wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", sent_before, timeout=90)
    stop(m, "miner-s3")
    cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["topup"] = {"txid": topup_txid, "vault_sats_after_topup": tu_sats, "added_sats": 10_000}
    results["claim3"] = verify_claim_outputs(ev3["txid"], st, 2, "524985000000000", "scenario3-claim3-after-topup")
    assert results["claim3"]["height"] > results["claim2"]["height"]
    raw_c3 = cli_json("getrawtransaction", ev3["txid"], "true")
    assert raw_c3["vin"][0]["txid"] == topup_txid and raw_c3["vin"][0]["vout"] == 0
    print(f"[verify] claim3 spent topped-up outpoint {topup_txid}:0", flush=True)

    # ---------------- SCENARIO 4: Restart claimer between win and claim ----------------
    print("\n=== SCENARIO 4: Claimer restart between win and claim ===", flush=True)
    stop(c0, "claimer-t2-pre-restart")
    claimer_t0["delay_seconds"] = [15, 15]
    claimer_t0["poll_seconds"] = 2
    json.dump(claimer_t0, open(claimer_t2_path, "w"), indent=2)
    c0 = spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")
    time.sleep(1)

    wins_before = count_lines(f"{DIR}/claimer-wins.jsonl")
    sent_before = count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    m = start_miner()
    wait_for_lines(f"{DIR}/claimer-wins.jsonl", wins_before + 1, timeout=90)
    stop(m, "miner-s4")

    # Wait 3s so claimer ingests the win into journal.wins and journal.delays (before 15s delay expires)
    time.sleep(3)
    j = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    if len(j["wins"]) == 0:
        wins_before = count_lines(f"{DIR}/claimer-wins.jsonl")
        m = start_miner()
        wait_for_lines(f"{DIR}/claimer-wins.jsonl", wins_before + 1, timeout=90)
        stop(m, "miner-s4-retry")
        time.sleep(3)
        j = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    assert len(j["wins"]) >= 1, f"expected win saved in journal, got {j}"
    assert len(j["delays"]) >= 1, f"expected delay saved in journal, got {j['delays']}"
    assert len(j["pending"]) == 0, f"expected pending empty before delay, got {j['pending']}"
    assert count_events(f"{DIR}/logs/claimer-t2.log", "broadcast") == sent_before, "claim sent too early!"
    saved_delay = next(iter(j["delays"].values()))
    print(f"[verify] ingested win saved in journal before delay: wins={len(j['wins'])} ready={saved_delay} now={int(time.time())} pending=0", flush=True)

    # Kill and restart claimer cleanly
    stop(c0, "claimer-t2-mid-delay")
    assert cli_json("gettxout", ev3["txid"], "0") is not None, "claim3:0 spent before restart!"
    c0 = spawn([f"{BIN}/safa", "claimer", claimer_t2_path], f"{DIR}/logs/claimer-t2.log")

    ev4 = wait_for_event(f"{DIR}/logs/claimer-t2.log", "broadcast", sent_before, timeout=60)
    cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    assert count_events(f"{DIR}/logs/claimer-t2.log", "broadcast") == sent_before + 1, "duplicate claim_sent after restart!"
    results["claim4"] = verify_claim_outputs(ev4["txid"], st, 2, "524980000000000", "scenario4-claim4-after-restart")
    assert results["claim4"]["height"] > results["claim3"]["height"]
    j_after = json.load(open(f"{DIR}/claimer-t2-journal.json"))
    assert ev4["txid"] in [e.get("txid") for e in read_events(f"{DIR}/logs/claimer-t2.log") if e.get("event") == "broadcast"]
    results["restart_check"] = {"journal_claimed_count": len(j_after["claimed"]), "journal_pending_count": len(j_after["pending"]), "saved_ready_ts": saved_delay}
    stop(c0, "claimer-t2-done")

    # ---------------- SCENARIO 5: Win on another thread (thread 3 / vout 1) ----------------
    print("\n=== SCENARIO 5: Win on thread 3 (vout 1) ===", flush=True)
    # One category = one thread per merge-tokens.json; switch entry to thread 3 and start thread-1 claimer
    sh1 = hash256(bytes.fromhex(st["vaults"][3]["commitment"])).hex()
    json.dump({
        "tokens": [{
            "category": st["category_wire"],
            "lock_hash": st["lock_hash"],
            "state_hash": sh1,
            "target_bits": "203fffff",
        }]
    }, open(f"{DIR}/merge-tokens.json", "w"), indent=2)

    claimer_t3_path = f"{DIR}/claimer-t3.json"
    claimer_t1 = {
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
    json.dump(claimer_t1, open(claimer_t3_path, "w"), indent=2)

    c1 = spawn([f"{BIN}/safa", "claimer", claimer_t3_path], f"{DIR}/logs/claimer-t3.log")
    wait_for_event(f"{DIR}/logs/claimer-t3.log", "state_written", 0, timeout=30)
    time.sleep(2)

    m = start_miner()
    ev5 = wait_for_event(f"{DIR}/logs/claimer-t3.log", "broadcast", 0, timeout=90)
    stop(m, "miner-s5")
    cli("generatetoaddress", "1", st["mine_addr"])
    time.sleep(3)
    results["claim5_thread3"] = verify_claim_outputs(ev5["txid"], st, 3, "524995000000000", "scenario5-thread3-claim")
    # Confirm thread 2 untouched at claim4:0
    t2_check = cli_json("gettxout", ev4["txid"], "0")
    assert t2_check is not None and t2_check["tokenData"]["amount"] == "524980000000000"
    print("[verify] thread 2 vault remains untouched at 524980000000000 tokens", flush=True)

    # Summary stats
    reloads_final = [l.strip() for l in open(f"{DIR}/logs/p2pool.stdout") if "Merge-mining 1 token(s)" in l]
    results["p2pool_token_loads"] = len(reloads_final)
    results["wins_logged_by_p2pool"] = count_lines(f"{DIR}/merge-tokens.wins.jsonl")
    results["wins_bridged"] = count_lines(f"{DIR}/claimer-wins.jsonl")
    results["t2_claim_sent_count"] = count_events(f"{DIR}/logs/claimer-t2.log", "broadcast")
    results["t3_claim_sent_count"] = count_events(f"{DIR}/logs/claimer-t3.log", "broadcast")
    results["t2_claim_rejected_count"] = count_events(f"{DIR}/logs/claimer-t2.log", "rejected")
    results["t3_claim_rejected_count"] = count_events(f"{DIR}/logs/claimer-t3.log", "rejected")
    results["t2_win_dropped_count"] = count_events(f"{DIR}/logs/claimer-t2.log", "win_dropped")
    results["t3_win_dropped_count"] = count_events(f"{DIR}/logs/claimer-t3.log", "win_dropped")
    results["tip_height_end"] = int(cli("getblockcount"))

    json.dump(results, open(f"{DIR}/results.json", "w"), indent=2)
    print("\n=== ALL 5 SCENARIOS PASSED ===", flush=True)
    print(json.dumps(results, indent=2), flush=True)


if __name__ == "__main__":
    try:
        main()
    finally:
        cleanup()
