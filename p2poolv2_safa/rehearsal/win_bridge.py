#!/usr/bin/env python3
"""Test-only win-log bridge: adapts header nBits 0x207fffff -> 0x1d00ffff and re-grinds nonce."""
import hashlib
import json
import os
import struct
import sys
import time

SRC = sys.argv[1]
DST = sys.argv[2]
LOG = sys.argv[3] if len(sys.argv) > 3 else None

REG_BITS = bytes.fromhex("ffff7f20")   # 0x207fffff LE
CHIP_BITS = bytes.fromhex("ffff001d")  # 0x1d00ffff LE
MAGIC = b"CTMP\x02"


def expand_target(bits_hex: str) -> int:
    bits = int(bits_hex, 16)
    exp = (bits >> 24) & 0xFF
    mant = bits & 0x7FFFFF
    if exp <= 3:
        return mant >> (8 * (3 - exp))
    return mant << (8 * (exp - 3))


def sha256d(data: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


def adapt_line(raw_line: str) -> tuple[str, str]:
    obj = json.loads(raw_line)
    proof = bytearray(bytes.fromhex(obj["proof"]))
    assert proof[:5] == MAGIC, f"unexpected proof magic: {proof[:5]!r}"
    # AuxProof v2: magic(5) | header(80) | ...
    header = bytearray(proof[5:85])
    orig_bits = bytes(header[72:76])
    orig_nonce = struct.unpack_from("<I", header, 76)[0]
    target = expand_target(obj["target_bits"])
    assert orig_bits == REG_BITS, f"unexpected header nBits: {orig_bits.hex()}"
    header[72:76] = CHIP_BITS
    nonce = orig_nonce
    found = None
    for step in range(1 << 24):
        cand = (nonce + step) & 0xFFFFFFFF
        struct.pack_into("<I", header, 76, cand)
        h = int.from_bytes(sha256d(header), "little")
        if h <= target:
            found = cand
            break
    if found is None:
        raise RuntimeError(f"failed to re-grind nonce for target_bits={obj['target_bits']}")
    proof[5:85] = header
    obj["proof"] = proof.hex()
    summary = (
        f"bridged win channel={obj.get('channel')} job={obj.get('job')} "
        f"target_bits={obj['target_bits']} orig_nonce={orig_nonce} new_nonce={found}"
    )
    return json.dumps(obj), summary


def log(msg: str) -> None:
    line = f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {msg}\n"
    if LOG:
        with open(LOG, "a") as f:
            f.write(line)
    print(line, end="", flush=True)


def main() -> None:
    offset = 0
    seen = 0
    os.makedirs(os.path.dirname(DST), exist_ok=True)
    open(DST, "a").close()
    log(f"win_bridge watching {SRC} -> {DST}")
    while True:
        try:
            if not os.path.exists(SRC):
                time.sleep(0.25)
                continue
            size = os.path.getsize(SRC)
            if size < offset:
                offset = 0
            if size > offset:
                with open(SRC, "r") as f:
                    f.seek(offset)
                    while True:
                        pos = f.tell()
                        line = f.readline()
                        if not line:
                            break
                        if not line.endswith("\n"):
                            offset = pos
                            break
                        offset = f.tell()
                        stripped = line.strip()
                        if not stripped:
                            continue
                        adapted, summary = adapt_line(stripped)
                        with open(DST, "a") as out:
                            out.write(adapted + "\n")
                            out.flush()
                        seen += 1
                        log(f"#{seen} {summary}")
        except Exception as exc:
            log(f"ERROR: {exc}")
        time.sleep(0.25)


if __name__ == "__main__":
    main()
