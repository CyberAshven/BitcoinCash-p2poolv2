# Setup steps, as they were run

The commands that started the node, made the wallet and the genesis, and wrote the settings, in this order. The user name and the password belong to a throwaway node on 127.0.0.1.

## Step 1

```sh
rm -rf /srv/safa-rehearsal && \
mkdir -p /srv/safa-rehearsal/{bchn-data,pool-data,logs} && \
printf 'rehearsalpass\n' > /srv/safa-rehearsal/rpc-password.txt && \
chmod 600 /srv/safa-rehearsal/rpc-password.txt && \
docker rm -f safa-rehearsal-bchn >/dev/null 2>&1 || true && \
docker run -d --name safa-rehearsal-bchn \
  -p 127.0.0.1:49401:49401 \
  -p 127.0.0.1:49402:49402 \
  -p 127.0.0.1:49403:49403 \
  -v /srv/safa-rehearsal/bchn-data:/data \
  bchn-mr2184-test:local \
  bitcoind -datadir=/data -regtest -server=1 -txindex=1 -allowunconnectedmining \
    -listen=1 -port=49402 -rpcport=49401 -rpcbind=0.0.0.0 -rpcallowip=0.0.0.0/0 \
    -rpcuser=rehearsal -rpcpassword=rehearsalpass \
    -zmqpubhashblock=tcp://0.0.0.0:49403 -fallbackfee=0.00001 -printtoconsole=0 && \
for i in $(seq 1 30); do
  if docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass getblockchaininfo >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
done && \
docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass getblockchaininfo && \
echo "=== CREATE WALLET & MINE 110 BLOCKS ===" && \
docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass createwallet "owner" && \
MINE_ADDR=$(docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass getnewaddress "" legacy) && \
docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass generatetoaddress 110 "$MINE_ADDR" >/dev/null && \
docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass getblockcount && \
docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass getbalance
```

## Step 2

```sh
set -euo pipefail
CLI="docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass -rpcwallet=owner"
MINE_ADDR=$($CLI getnewaddress "" legacy)
$CLI generatetoaddress 110 "$MINE_ADDR" >/dev/null
OWN_ADDR=$($CLI getnewaddress "own" legacy)
CHANGE_ADDR=$($CLI getnewaddress "change" legacy)
MINER_ADDR=$($CLI getnewaddress "miner" legacy)
DONATION_ADDR=$($CLI getnewaddress "donation" legacy)
FEE_ADDR=$($CLI getnewaddress "fee" legacy)
TOPUP_ADDR=$($CLI getnewaddress "topup" legacy)

echo "=== STEP 1 VERBATIM ==="
RAW_CREATE=$($CLI createrawtransaction '[]' "{\"$OWN_ADDR\":0.081}")
echo "RAW_CREATE=$RAW_CREATE"
FUNDED_JSON=$($CLI fundrawtransaction "$RAW_CREATE" '{"changePosition":1}')
echo "FUNDED_JSON=$FUNDED_JSON"
FUNDED_HEX=$(printf '%s' "$FUNDED_JSON" | python3 -c 'import sys,json; print(json.load(sys.stdin)["hex"])')
SIGNED_JSON=$($CLI signrawtransactionwithwallet "$FUNDED_HEX")
echo "SIGNED_JSON=$SIGNED_JSON"
SIGNED_HEX=$(printf '%s' "$SIGNED_JSON" | python3 -c 'import sys,json; d=json.load(sys.stdin); assert d["complete"]; print(d["hex"])')
FUNDING_TXID=$($CLI sendrawtransaction "$SIGNED_HEX")
echo "FUNDING_TXID=$FUNDING_TXID"
$CLI generatetoaddress 1 "$MINE_ADDR" >/dev/null

TXOUT0=$($CLI gettxout "$FUNDING_TXID" 0)
echo "TXOUT0=$TXOUT0"
TIP_HEIGHT=$($CLI getblockcount)
TIP_HASH=$($CLI getblockhash "$TIP_HEIGHT")
TIP_BITS=$($CLI getblockheader "$TIP_HASH" | python3 -c 'import sys,json; print(json.load(sys.stdin)["bits"])')
FUNDING_SCRIPT=$(printf '%s' "$TXOUT0" | python3 -c 'import sys,json; print(json.load(sys.stdin)["scriptPubKey"]["hex"])')
FUNDING_VALUE_BCH=$(printf '%s' "$TXOUT0" | python3 -c 'import sys,json; print(json.load(sys.stdin)["value"])')
CHANGE_SCRIPT=$($CLI getaddressinfo "$CHANGE_ADDR" | python3 -c 'import sys,json; print(json.load(sys.stdin)["scriptPubKey"])')
MINER_SCRIPT=$($CLI getaddressinfo "$MINER_ADDR" | python3 -c 'import sys,json; print(json.load(sys.stdin)["scriptPubKey"])')
DONATION_SCRIPT=$($CLI getaddressinfo "$DONATION_ADDR" | python3 -c 'import sys,json; print(json.load(sys.stdin)["scriptPubKey"])')
FEE_SCRIPT=$($CLI getaddressinfo "$FEE_ADDR" | python3 -c 'import sys,json; print(json.load(sys.stdin)["scriptPubKey"])')

python3 - <<PY
import json
data = {
    "mine_addr": "$MINE_ADDR",
    "own_addr": "$OWN_ADDR",
    "change_addr": "$CHANGE_ADDR",
    "change_script": "$CHANGE_SCRIPT",
    "miner_addr": "$MINER_ADDR",
    "miner_script": "$MINER_SCRIPT",
    "donation_addr": "$DONATION_ADDR",
    "donation_script": "$DONATION_SCRIPT",
    "fee_addr": "$FEE_ADDR",
    "fee_script": "$FEE_SCRIPT",
    "topup_addr": "$TOPUP_ADDR",
    "funding_txid": "$FUNDING_TXID",
    "funding_script": "$FUNDING_SCRIPT",
    "funding_value_bch": "$FUNDING_VALUE_BCH",
    "tip_height": int("$TIP_HEIGHT"),
    "tip_hash": "$TIP_HASH",
    "tip_bits": "$TIP_BITS",
}
with open("/srv/safa-rehearsal/state.json", "w") as f:
    json.dump(data, f, indent=2)
print(json.dumps(data, indent=2))
PY

echo "=== CHECK IF changePosition:1 PUT 0.081 AT VOUT 0 ==="
$CLI getrawtransaction "$FUNDING_TXID" true | python3 -c 'import sys,json; tx=json.load(sys.stdin); print([(o["n"], o["value"], o["scriptPubKey"]["addresses"]) for o in tx["vout"]])'
```

## Step 3

```sh
set -euo pipefail
DIR="/srv/safa-rehearsal"
BIN="/srv/cargo-target-p2pool-tsafa/debug"
CLI="docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass -rpcwallet=owner"

echo "=== SHARE ADDRESS ==="
MINER_ADDR=$(python3 -c 'import json; print(json.load(open("'$DIR'/state.json"))["miner_addr"])')
SHARE_ADDR=$("$BIN/p2poolv2_cli" bch-share-address --network regtest "$MINER_ADDR")
echo "SHARE_ADDR=$SHARE_ADDR"

echo "=== STEP 2: WRITE genesis.json ==="
python3 - <<PY
import json
st = json.load(open("$DIR/state.json"))
st["share_addr"] = "$SHARE_ADDR"
json.dump(st, open("$DIR/state.json", "w"), indent=2)
genesis = {
    "network": "chipnet",
    "threads": 4,
    "supply_per_thread": "525000000000000",
    "first_reward": "5000000000",
    "seed_sats": "2000000",
    "start_height": st["tip_height"],
    "target_bits": "203fffff",
    "funding": {
        "txid": st["funding_txid"],
        "vout": 0,
        "value_sats": "8100000",
        "script": st["funding_script"],
    },
    "change_script": st["change_script"],
    "fee_rate": 1,
}
json.dump(genesis, open("$DIR/genesis.json", "w"), indent=2)
PY

echo "=== STEP 3: safa genesis ==="
"$BIN/safa" genesis "$DIR/genesis.json" > "$DIR/genesis-out.json"
python3 - <<PY
import json
g = json.load(open("$DIR/genesis-out.json"))
print("redeem_script_bytes:", g["redeem_script_bytes"])
print("fee_k:", g["fee_k"])
print("vault_address:", g["vault_address"])
print("genesis_fee_sats:", g["genesis_fee_sats"])
print("genesis_size_estimate:", g["genesis_size_estimate"])
print("sign_with:", g["sign_with"])
print("vaults:", json.dumps(g["vaults"]))
json.dump(g["deployment"], open("$DIR/deployment.json", "w"), indent=2)
PY

echo "=== STEP 4: SIGN WITH EXACT PRINTED COMMAND & BROADCAST ==="
SIGN_CMD=$(python3 -c 'import json; print(json.load(open("'$DIR'/genesis-out.json"))["sign_with"])')
SIGNED_GEN=$(eval "$CLI $SIGN_CMD")
echo "SIGNED_GEN_COMPLETE=$(printf '%s' "$SIGNED_GEN" | python3 -c 'import sys,json; print(json.load(sys.stdin)["complete"])')"
GEN_HEX=$(printf '%s' "$SIGNED_GEN" | python3 -c 'import sys,json; d=json.load(sys.stdin); assert d["complete"]; print(d["hex"])')
GENESIS_TXID=$($CLI sendrawtransaction "$GEN_HEX")
echo "GENESIS_TXID=$GENESIS_TXID"
MINE_ADDR=$(python3 -c 'import json; print(json.load(open("'$DIR'/state.json"))["mine_addr"])')
$CLI generatetoaddress 1 "$MINE_ADDR" >/dev/null

echo "=== VERIFY ALL 4 VAULT UTXOS ==="
for v in 0 1 2 3; do
  $CLI gettxout "$GENESIS_TXID" "$v" | python3 -c 'import sys,json; d=json.load(sys.stdin); print("vout", '$v', "value:", d["value"], "tokenData:", json.dumps(d["tokenData"]))'
done

echo "=== STEP 5: safa params & safa leaf ==="
"$BIN/safa" params "$DIR/deployment.json" > "$DIR/params-out.json"
python3 - <<PY
import hashlib, json
st = json.load(open("$DIR/state.json"))
st["genesis_txid"] = "$GENESIS_TXID"
g = json.load(open("$DIR/genesis-out.json"))
p = json.load(open("$DIR/params-out.json"))
st["lock_hash"] = p["lock_hash"]
st["redeem_script"] = p["redeem_script"]
st["locking_bytecode"] = p["locking_bytecode"]
cat_wire = bytes.fromhex(g["deployment"]["category"])[::-1].hex()
st["category_wire"] = cat_wire
st["vaults"] = g["vaults"]
json.dump(st, open("$DIR/state.json", "w"), indent=2)
print("category_display:", g["deployment"]["category"])
print("category_wire:", cat_wire)
print("lock_hash:", p["lock_hash"])

# Run safa leaf to confirm its token object has extra fields rejected by p2poolv2
leaf_in = {
    "vault_commitment": g["vaults"][0]["commitment"],
    "height": st["tip_height"] + 2,
    "payout_script": st["miner_script"],
    "split": {
        "donation_bps": 100,
        "donation_script": st["donation_script"],
        "fee_bps": 100,
        "fee_script": st["fee_script"],
    },
}
json.dump(leaf_in, open("$DIR/leaf-in.json", "w"), indent=2)

# Build valid merge-tokens.json for thread 0
sh0 = hashlib.sha256(hashlib.sha256(bytes.fromhex(g["vaults"][0]["commitment"])).digest()).digest().hex()
tokens_ok = {
    "tokens": [
        {
            "category": cat_wire,
            "lock_hash": p["lock_hash"],
            "state_hash": sh0,
            "target_bits": "203fffff",
        }
    ]
}
json.dump(tokens_ok, open("$DIR/merge-tokens.json", "w"), indent=2)
PY

"$BIN/safa" leaf "$DIR/deployment.json" "$DIR/leaf-in.json" > "$DIR/leaf-out.json"
python3 - <<PY
import json
leaf = json.load(open("$DIR/leaf-out.json"))
print("leaf.token keys:", sorted(leaf["token"].keys()))
json.dump({"tokens": [leaf["token"]]}, open("$DIR/merge-tokens-bad.json", "w"), indent=2)
PY

echo "=== WRITE p2pool-config.toml AND p2pool-config-bad-tokens.toml ==="
python3 - <<PY
import json
st = json.load(open("$DIR/state.json"))
def make_toml(tok_path):
    return f'''[network]
listen_address = ["/ip4/127.0.0.1/tcp/49405"]
dial_peers = []
dns_seed = false
fixed_seeds = false
listen_onion = false
listen_i2p = false
nostr_relays = []
target_outgoing_peers = 0

[store]
path = "$DIR/pool-data/store.db"
pplns_ttl_days = 7

[stratum]
chain = "bitcoin-cash"
bitcoin_cash_network = "regtest"
hostname = "127.0.0.1"
wait_for_chain_sync = false
start_difficulty = 1
minimum_difficulty = 1
bootstrap_address = "{st['miner_addr']}"
donation_address = "{st['donation_addr']}"
donation = 100
fee_address = "{st['fee_addr']}"
fee = 100
merge_mining_tokens = "{tok_path}"
zmqpubhashblock = "tcp://127.0.0.1:49403"
sv2_port = 49406
version_mask = "1fffe000"

[bitcoinrpc]
url = "http://127.0.0.1:49401"
username = "rehearsal"
password = "rehearsalpass"

[logging]
file = "$DIR/logs/p2pool.log"
console = true
level = "info"
stats_dir = "$DIR/logs/stats"

[api]
hostname = "127.0.0.1"
port = 49407
'''
open("$DIR/p2pool-config.toml", "w").write(make_toml("$DIR/merge-tokens.json"))
open("$DIR/p2pool-config-bad.toml", "w").write(make_toml("$DIR/merge-tokens-bad.json"))

# Raw regtest refusal test using p2pool_config
raw_claimer = {
    "deployment": "deployment.json",
    "vault": {"txid": st["genesis_txid"], "vout": 0},
    "token_file": "merge-tokens.json",
    "wins_log": "claimer-wins.jsonl",
    "payout_scripts": [st["miner_script"]],
    "split_scripts": [st["donation_script"], st["fee_script"]],
    "p2pool_config": "p2pool-config.toml",
    "fee_rate": 1,
    "delay_seconds": [1, 1],
    "poll_seconds": 2,
    "journal": "claimer-raw-journal.json",
}
json.dump(raw_claimer, open("$DIR/claimer-raw-test.json", "w"), indent=2)
PY

echo "=== TEST NAIVE safa leaf token PASTE INTO p2poolv2 ==="
if "$BIN/p2poolv2" --config "$DIR/p2pool-config-bad.toml" > "$DIR/bad-tok.out" 2>&1; then
  echo "UNEXPECTED: p2poolv2 accepted bad token file!"
else
  cat "$DIR/bad-tok.out"
fi

echo "=== TEST INTENTIONAL REGTEST REFUSAL + p2pool_config PARSING IN safa claimer ==="
if "$BIN/safa" claimer --once "$DIR/claimer-raw-test.json" > "$DIR/raw-refusal.out" 2>&1; then
  echo "UNEXPECTED: safa claimer accepted regtest!"
else
  cat "$DIR/raw-refusal.out"
fi
```

## Step 4

```sh
set -euo pipefail
DIR="/srv/safa-rehearsal"
BIN="/srv/cargo-target-p2pool-tsafa/debug"

python3 - <<PY
import json
st = json.load(open("$DIR/state.json"))
def make_toml(tok_path):
    return f'''[network]
listen_address = ["/ip4/127.0.0.1/tcp/49405"]
dial_peers = []
dns_seed = false
fixed_seeds = false
listen_onion = false
listen_i2p = false
nostr_relays = []
target_outgoing_peers = 0
max_pending_incoming = 10
max_pending_outgoing = 10
max_established_incoming = 128
max_established_outgoing = 50
max_established_per_peer = 2
max_workbase_per_second = 10
max_userworkbase_per_second = 10
max_miningshare_per_second = 100
max_inventory_per_second = 100
max_transaction_per_second = 100
max_requests_per_second = 100
dial_timeout_secs = 10

[store]
path = "$DIR/pool-data/store.db"
pplns_ttl_days = 7

[stratum]
chain = "bitcoin-cash"
bitcoin_cash_network = "regtest"
hostname = "127.0.0.1"
wait_for_chain_sync = false
start_difficulty = 1
minimum_difficulty = 1
bootstrap_address = "{st['miner_addr']}"
donation_address = "{st['donation_addr']}"
donation = 100
fee_address = "{st['fee_addr']}"
fee = 100
merge_mining_tokens = "{tok_path}"
zmqpubhashblock = "tcp://127.0.0.1:49403"
sv2_port = 49406
version_mask = "1fffe000"

[bitcoinrpc]
url = "http://127.0.0.1:49401"
username = "rehearsal"
password = "rehearsalpass"

[logging]
file = "$DIR/logs/p2pool.log"
console = true
level = "info"
stats_dir = "$DIR/logs/stats"

[api]
hostname = "127.0.0.1"
port = 49407
'''
open("$DIR/p2pool-config.toml", "w").write(make_toml("$DIR/merge-tokens.json"))
open("$DIR/p2pool-config-bad.toml", "w").write(make_toml("$DIR/merge-tokens-bad.json"))

claimer_t0 = {
    "deployment": "deployment.json",
    "vault": {"txid": st["genesis_txid"], "vout": 0},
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
    "journal": "claimer-t0-journal.json",
}
json.dump(claimer_t0, open("$DIR/claimer-t0.json", "w"), indent=2)
PY

echo "=== TEST NAIVE safa leaf.token PASTE INTO p2poolv2 ==="
if "$BIN/p2poolv2" --config "$DIR/p2pool-config-bad.toml" > "$DIR/bad-tok.out" 2>&1; then
  echo "UNEXPECTED: p2poolv2 accepted bad token file!"
else
  cat "$DIR/bad-tok.out"
fi

echo "=== RE-TEST INTENTIONAL REGTEST REFUSAL WITH FULL p2pool-config.toml ==="
if "$BIN/safa" claimer --once "$DIR/claimer-raw-test.json" > "$DIR/raw-refusal.out" 2>&1; then
  echo "UNEXPECTED: safa claimer accepted regtest!"
else
  cat "$DIR/raw-refusal.out"
fi

echo "=== CHECK merge-tokens.json BEFORE/AFTER claimer --once WITH PROXY ==="
rm -f "$DIR/pool-data/store.db"* "$DIR/logs/p2pool.log"* 2>/dev/null || true
nohup python3 "$DIR/rpc_proxy.py" > "$DIR/logs/rpc_proxy.log" 2>&1 < /dev/null &
echo $! > "$DIR/rpc_proxy.pid"
sleep 0.5
cat "$DIR/merge-tokens.json"
"$BIN/safa" claimer --once "$DIR/claimer-t0.json" | tee "$DIR/logs/claimer-once.log"
echo "=== AFTER claimer --once ==="
cat "$DIR/merge-tokens.json"
cat "$DIR/claimer-t0-journal.json"
```

## Step 5

```sh
set -euo pipefail
DIR="/srv/safa-rehearsal"
BIN="/srv/cargo-target-p2pool-tsafa/debug"
CLI="docker exec safa-rehearsal-bchn bitcoin-cli -datadir=/data -regtest -rpcport=49401 -rpcuser=rehearsal -rpcpassword=rehearsalpass -rpcwallet=owner"

rm -rf "$DIR/pool-data/store.db" "$DIR/logs/p2pool.log"* "$DIR/merge-tokens.wins.jsonl" "$DIR/claimer-wins.jsonl" "$DIR/logs/claimer-t0.log" "$DIR/logs/win_bridge.log" "$DIR/logs/miner.log"
touch "$DIR/claimer-wins.jsonl"

nohup python3 "$DIR/win_bridge.py" "$DIR/merge-tokens.wins.jsonl" "$DIR/claimer-wins.jsonl" "$DIR/logs/win_bridge.log" > /dev/null 2>&1 < /dev/null &
echo $! > "$DIR/win_bridge.pid"

nohup "$BIN/safa" claimer "$DIR/claimer-t0.json" > "$DIR/logs/claimer-t0.log" 2>&1 < /dev/null &
echo $! > "$DIR/claimer-t0.pid"

nohup "$BIN/p2poolv2" --config "$DIR/p2pool-config.toml" > "$DIR/logs/p2pool.stdout" 2>&1 < /dev/null &
echo $! > "$DIR/p2poolv2.pid"

echo "Waiting for p2poolv2 SV2 port 49406..."
for i in $(seq 1 40); do
  if ss -tln | grep -q ':49406 '; then break; fi
  sleep 0.5
done
ss -tln | grep ':49406 '

MINER_ADDR=$(python3 -c 'import json; print(json.load(open("'$DIR'/state.json"))["miner_addr"])')
SHARE_ADDR=$(python3 -c 'import json; print(json.load(open("'$DIR'/state.json"))["share_addr"])')
nohup "$BIN/sv2_cpu_miner" --pool 127.0.0.1:49406 --user-identity "${MINER_ADDR}.cpu,p2p=${SHARE_ADDR}" --threads 1 --max-submits-per-minute 12 --report-secs 10 > "$DIR/logs/miner.log" 2>&1 < /dev/null &
echo $! > "$DIR/miner.pid"

echo "=== SCENARIO 1: Waiting for first win & claim ==="
CLAIM1=""
for i in $(seq 1 120); do
  if grep -q '"event":"claim_sent"' "$DIR/logs/claimer-t0.log" 2>/dev/null; then
    CLAIM1=$(grep '"event":"claim_sent"' "$DIR/logs/claimer-t0.log" | head -n 1 | python3 -c 'import sys,json; print(json.load(sys.stdin)["txid"])')
    break
  fi
  if grep -q '"event":"claim_rejected"' "$DIR/logs/claimer-t0.log" 2>/dev/null; then
    echo "CLAIM REJECTED!"
    cat "$DIR/logs/claimer-t0.log"
    exit 1
  fi
  sleep 1
done
kill "$(cat "$DIR/miner.pid")" 2>/dev/null || true
wait "$(cat "$DIR/miner.pid")" 2>/dev/null || true

echo "CLAIM1=$CLAIM1"
echo "--- win_bridge.log ---"
cat "$DIR/logs/win_bridge.log"
echo "--- claimer-t0.log ---"
cat "$DIR/logs/claimer-t0.log"
if [ -z "$CLAIM1" ]; then
  echo "--- miner.log ---"
  cat "$DIR/logs/miner.log"
  echo "--- p2pool.stdout (tail) ---"
  tail -n 60 "$DIR/logs/p2pool.stdout"
  exit 1
fi

MINE_ADDR=$(python3 -c 'import json; print(json.load(open("'$DIR'/state.json"))["mine_addr"])')
$CLI generatetoaddress 1 "$MINE_ADDR" >/dev/null
sleep 3

echo "=== VERIFY CLAIM1 ON CHAIN ==="
for v in 0 1 2 3; do
  $CLI gettxout "$CLAIM1" "$v" | python3 -c 'import sys,json; d=json.load(sys.stdin); print("vout", '$v', "value:", d["value"], "spk:", d["scriptPubKey"]["hex"][:24]+"...", "tokenData:", json.dumps(d["tokenData"]))'
done
echo "=== MERGE TOKENS AFTER CLAIM1 ==="
cat "$DIR/merge-tokens.json"
echo "=== CHECK p2poolv2 RELOAD IN LOG ==="
grep -E 'Merge-mining|Token file|merge-mining' "$DIR/logs/p2pool.log" || true
echo "=== MINER/DONATION/FEE SCRIPT CHECK ==="
python3 - <<PY
import json, subprocess
st = json.load(open("$DIR/state.json"))
cli = "$CLI".split()
expected = {
    1: (st["miner_script"], "4900500000"),
    2: (st["donation_script"], "50000000"),
    3: (st["fee_script"], "49500000"),
}
for v, (spk, amt) in expected.items():
    out = json.loads(subprocess.check_output(cli + ["gettxout", "$CLAIM1", str(v)]))
    assert out["scriptPubKey"]["hex"] == spk, (v, out["scriptPubKey"]["hex"], spk)
    assert out["tokenData"]["amount"] == amt, (v, out["tokenData"]["amount"], amt)
    print(f"vout {v} EXACT MATCH: {amt} tokens")
v0 = json.loads(subprocess.check_output(cli + ["gettxout", "$CLAIM1", "0"]))
assert v0["tokenData"]["amount"] == "524995000000000"
assert v0["tokenData"]["nft"]["capability"] == "mutable"
comm = v0["tokenData"]["nft"]["commitment"]
h1 = int.from_bytes(bytes.fromhex(comm[8:16]), "little")
t0 = int.from_bytes(bytes.fromhex(comm[0:8]), "little")
assert t0 == 0
print(f"vout 0 EXACT MATCH: 524995000000000 tokens, thread={t0}, height={h1}, commitment={comm}")
st["claim1"] = "$CLAIM1"
st["h1"] = h1
json.dump(st, open("$DIR/state.json", "w"), indent=2)
PY
```
