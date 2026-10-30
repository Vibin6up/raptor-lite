#!/usr/bin/env python3
"""merkle_mainnet.py — P2-BO-3 real-data merkle vectors from the local node.

Read-only capture against the local mainnet node p0-04 (RPC 127.0.0.1:18776,
cookie auth), never written to. Scans back from the chain tip (at most
SCAN_BACK blocks), picks multi-transaction blocks with small distinct tx
counts plus the largest block seen, and records per block:

  * height, hash, merkleroot, txids (RPC display strings)
  * header_hex — raw 80 bytes, wire order (getblockheader <hash> false)
  * proofs (3 blocks with >= 3 txs): gettxoutproof output for one txid and
    for two non-adjacent txids (80-byte block header + CPartialMerkleTree),
    plus matched = verifytxoutproof of the proof hex.

Self-check (exits non-zero on any mismatch), pinning the Core rules before
the Rust side consumes the file:

  * a Core-rule Merkle over the txids (leaves = display hex reversed to
    wire bytes; sha256d of each adjacent pair; the last node of an odd
    level duplicated; the root reversed once for display) == merkleroot;
  * sha256d of the 80-byte header, reversed for display == hash;
  * every proof's first 80 bytes == header_hex;
  * verifytxoutproof matched == the requested txids, in order.

Stdlib only; run with `python3 -I tools/vectors/merkle_mainnet.py` from the
repo root. Writes test-vectors/merkle/mainnet_blocks.json + README.md.
The card then runs `cargo xtask vectors lock`.
"""

import base64
import hashlib
import json
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT_DIR = os.path.join(ROOT, "test-vectors", "merkle")
OUT_JSON = os.path.join(OUT_DIR, "mainnet_blocks.json")
OUT_README = os.path.join(OUT_DIR, "README.md")

RPC_URL = "http://127.0.0.1:18776/"
COOKIE = os.path.expanduser("~/.cache/raptor-lite/p0-04-node/.cookie")
SCAN_BACK = 5000          # scan back at most this many blocks from the tip
TARGET_COUNTS = (2, 3, 4, 5, 6, 7, 8)
PROOF_COUNTS = 3          # how many blocks with >= 3 txs get gettxoutproofs
BATCH = 250               # RPC requests per HTTP round trip


class RpcError(Exception):
    pass


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def auth_header():
    cookie = open(COOKIE).read().strip()
    user, _, passwd = cookie.partition(":")
    return "Basic " + base64.b64encode(f"{user}:{passwd}".encode()).decode()


def rpc_batch(requests):
    """Send a list of (method, params) as one JSON-RPC batch."""
    body = json.dumps(
        [{"jsonrpc": "1.0", "id": i, "method": m, "params": p}
         for i, (m, p) in enumerate(requests)]
    ).encode()
    req = urllib.request.Request(
        RPC_URL, data=body,
        headers={"Content-Type": "application/json",
                 "Authorization": auth_header()},
    )
    for attempt in (1, 2):
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                out = json.loads(r.read())
            if isinstance(out, dict):  # single-error wrapper
                out = [out]
            by_id = {}
            for item in out:
                if item.get("error"):
                    raise RpcError(f"{item.get('method', '?')}: {item['error']}")
                by_id[item["id"]] = item["result"]
            return [by_id[i] for i in range(len(requests))]
        except (urllib.error.URLError, TimeoutError, OSError, RpcError) as e:
            if attempt == 2:
                raise
            print(f"  retrying batch ({e})")
    raise AssertionError("unreachable")


def fetch_scan(tip):
    """Fetch (height, hash, txids, merkleroot) for the last SCAN_BACK blocks,
    newest first."""
    heights = list(range(tip, tip - SCAN_BACK, -1))
    hashes = []
    for start in range(0, len(heights), BATCH):
        chunk = heights[start:start + BATCH]
        hashes.extend(rpc_batch([("getblockhash", [h]) for h in chunk]))
    blocks = []
    for start in range(0, len(heights), BATCH):
        chunk = list(zip(heights[start:start + BATCH], hashes[start:start + BATCH]))
        res = rpc_batch([("getblock", [h, 1]) for h in [c[1] for c in chunk]])
        for (height, _), b in zip(chunk, res):
            blocks.append((height, b["hash"], list(b["tx"]), b["merkleroot"]))
    return blocks


def merkle_root_display(txids):
    """Core-rule Merkle root over display-string txids, returned as a
    display string (AGENTS.md rule 7)."""
    level = [bytes.fromhex(t)[::-1] for t in txids]
    while len(level) > 1:
        if len(level) % 2 == 1:
            level.append(level[-1])
        level = [sha256d(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
    return level[0][::-1].hex()


def header_hash_display(header_hex):
    raw = bytes.fromhex(header_hex)
    assert len(raw) == 80, f"header must be 80 bytes, got {len(raw)}"
    return sha256d(raw)[::-1].hex()


def pick(blocks):
    """Deterministic selection: one block per target tx count (first found
    scanning back from the tip), plus the largest-tx-count block seen."""
    by_count = {}
    for height, _hash, txids, _mr in blocks:  # newest first
        n = len(txids)
        for c in TARGET_COUNTS:
            if n == c and c not in by_count:
                by_count[c] = (height, _hash, txids, _mr)
    biggest = max(blocks, key=lambda b: (len(b[2]), b[0]))  # count, then height
    picked = list(by_count.values())
    if biggest not in picked:
        picked.append(biggest)
    picked.sort(key=lambda b: b[0])  # ascending height
    return by_count, biggest, picked


def pick_proof_blocks(picked):
    """Three blocks with >= 3 txs: smallest, largest and middle tx count."""
    cands = [b for b in picked if len(b[2]) >= 3]
    if len(cands) <= PROOF_COUNTS:
        return cands
    ranked = sorted(cands, key=lambda b: (len(b[2]), b[0]))
    mid = ranked[len(ranked) // 2]
    out, seen = [], set()
    for b in (ranked[0], ranked[-1], mid):
        if b[0] not in seen:
            seen.add(b[0])
            out.append(b)
    return out


def proofs_for(height, _hash, txids, _mr, header_hex):
    """gettxoutproof + verifytxoutproof for one txid and two non-adjacent
    txids (first and last; non-adjacent because len(txids) >= 3)."""
    mid_idx = len(txids) // 2
    requests = ([txids[mid_idx]], [txids[0], txids[-1]])
    out = []
    for req in requests:
        proof_hex = rpc_batch([("gettxoutproof", [req])])[0]
        matched = rpc_batch([("verifytxoutproof", [proof_hex])])[0]
        out.append({"requested": req, "proof_hex": proof_hex, "matched": matched})
    return out


def main():
    if not os.path.exists(COOKIE):
        print(f"missing cookie file {COOKIE}", file=sys.stderr)
        return 1

    net = rpc_batch([("getnetworkinfo", [])])[0]
    bc = rpc_batch([("getblockchaininfo", [])])[0]
    tip = bc["blocks"]
    print(f"node {net.get('subversion')} (version {net.get('version')}), "
          f"tip height {tip}")

    print(f"scanning {SCAN_BACK} blocks back from the tip ...")
    blocks = fetch_scan(tip)
    scan_from, scan_to = blocks[-1][0], blocks[0][0]

    _by_count, biggest, picked = pick(blocks)
    proof_heights = [b[0] for b in pick_proof_blocks(picked)]
    print("selected blocks (height: tx count): "
          + ", ".join(f"{h}:{len(t)}" for h, _h, t, _m in picked)
          + f"  (largest seen in range: height {biggest[0]} with {len(biggest[2])} txs)")

    entries = []
    errors = []
    for height, bhash, txids, mr in picked:
        header_hex = rpc_batch([("getblockheader", [bhash, False])])[0]
        entry = {
            "height": height,
            "hash": bhash,
            "merkleroot": mr,
            "txids": txids,
            "header_hex": header_hex,
        }
        # Self-check 1+2: Merkle rule and header hash, against the node.
        if merkle_root_display(txids) != mr:
            errors.append(
                f"height {height}: python merkle root "
                f"{merkle_root_display(txids)} != merkleroot {mr}")
        if header_hash_display(header_hex) != bhash:
            errors.append(
                f"height {height}: header hash {header_hash_display(header_hex)}"
                f" != {bhash}")
        if height in proof_heights:
            entry["proofs"] = proofs_for(height, bhash, txids, mr, header_hex)
            for p in entry["proofs"]:
                # Self-check 3: the proof embeds the block header verbatim.
                if p["proof_hex"][: len(header_hex)] != header_hex:
                    errors.append(
                        f"height {height}: proof does not start with header_hex")
                # Self-check 4: verification returns exactly what was asked.
                if p["matched"] != p["requested"]:
                    errors.append(
                        f"height {height}: verifytxoutproof matched "
                        f"{p['matched']} != requested {p['requested']}")
        entries.append(entry)

    if errors:
        for e in errors:
            print(f"SELF-CHECK FAILED: {e}", file=sys.stderr)
        return 1

    captured_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    doc = {
        "source": (
            "local mainnet node p0-04, "
            f"{net.get('subversion')} (version {net.get('version')}), "
            f"read-only RPC {RPC_URL} with .cookie auth"
        ),
        "captured_at": captured_at,
        "command": "python3 -I tools/vectors/merkle_mainnet.py",
        "scan_range": {"from": scan_from, "to": scan_to, "tip": tip},
        "selection": (
            "one block per tx count "
            + ", ".join(str(c) for c in TARGET_COUNTS)
            + " (first found scanning back from the tip) plus the largest "
            "tx-count block seen in the range; proofs for the smallest, "
            "largest and middle tx-count blocks among those with >= 3 txs "
            "(each with a one-txid proof at index len//2 and a two-txid "
            "proof at indices 0 and len-1)"
        ),
        "byte_order": (
            "every hash is an RPC display string (internal bytes reversed); "
            "header_hex and proof_hex are raw wire bytes; a proof is the "
            "80-byte block header followed by a CPartialMerkleTree over the "
            "block's txids"
        ),
        "self_checks": [
            "python Core-rule merkle over txids == merkleroot",
            "sha256d(header_hex) reversed == hash",
            "proof_hex starts with header_hex",
            "verifytxoutproof matched == requested txids in order",
        ],
        "blocks": entries,
    }
    os.makedirs(OUT_DIR, exist_ok=True)
    with open(OUT_JSON, "w") as f:
        json.dump(doc, f, indent=2)
        f.write("\n")

    counts = sorted({len(b[2]) for b in picked})
    readme = f"""# merkle/

Real-mainnet Merkle vectors captured by `tools/vectors/merkle_mainnet.py`
(P2-BO-3) from the local mainnet node **p0-04** — {net.get("subversion")}
(version {net.get("version")}), read-only RPC `{RPC_URL}` with `.cookie`
auth. The node was never stopped, restarted or reconfigured.

- `mainnet_blocks.json` — {len(entries)} multi-transaction blocks from the
  scan range heights {scan_from}..{scan_to} (tip {tip}, {SCAN_BACK} blocks
  back): tx counts {", ".join(str(c) for c in counts)} plus the largest
  block seen ({len(biggest[2])} txs at height {biggest[0]}). Per block:
  `height`, `hash`, `merkleroot`, `txids` (RPC display strings),
  `header_hex` (`getblockheader <hash> false`, raw 80 wire bytes). Three
  blocks with >= 3 txs (heights {", ".join(str(h) for h in proof_heights)})
  add `proofs`: `gettxoutproof` for one txid (index `len//2`) and for two
  non-adjacent txids (indices 0 and `len-1`), each `proof_hex` = 80-byte
  block header + `CPartialMerkleTree` over the block's txids, with
  `matched` = `verifytxoutproof` of the proof.

Every hash in the file is an RPC **display string** (Core prints uint256
reversed; AGENTS.md rule 7). Exact commands used: `getblockcount`,
`getblockhash <height>`, `getblock <hash> 1`, `getblockheader <hash> false`,
`gettxoutproof <txids>`, `verifytxoutproof <hex>`. Regenerate with
`python3 -I tools/vectors/merkle_mainnet.py`, then
`cargo xtask vectors lock`. The generator self-checks (exit non-zero on any
mismatch): a Python Core-rule Merkle over the txids (leaves
`bytes.fromhex(t)[::-1]`, sha256d of each pair, last node of an odd level
duplicated, root reversed once for display) equals `merkleroot`;
`sha256d(header_hex)` reversed equals `hash`; every proof starts with
`header_hex`; and `matched` equals the requested txids in order.

Consumed by `crates/rl-primitives` (card P2-BO-3): the header decodes to a
`BlockHeader` whose `hash()` and `merkle_root` reproduce the recorded
strings, `merkle::merkle_root` over the txids reproduces the header root,
and each proof's PMT extracts the matched txids, the header root and the
block's tx count.
"""
    with open(OUT_README, "w") as f:
        f.write(readme)

    print(f"self-checks passed for {len(entries)} blocks / "
          f"{sum(len(e.get('proofs', [])) for e in entries)} proofs")
    print(f"wrote {OUT_JSON}")
    print(f"wrote {OUT_README}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
