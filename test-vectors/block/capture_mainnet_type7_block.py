#!/usr/bin/env python3
"""P4F-17 fixture B capture: a real mainnet block holding a type-7 (future) tx.

Read-only against the local mainnet node 127.0.0.1:18776 (cookie auth,
p0-04) — nothing is sent to the chain.

Captures, for the pinned height:
  * getblockhash / getblock <hash> false  (the full raw block, wire bytes)
  * getblock <hash> true                  (the txids)
  * getrawtransaction + decoderawtransaction per tx (version/type, outputs)
and self-checks before writing:
  * sha256d(header wire bytes) reversed == getblockhash
  * a Python reference Merkle root over the txids == the header's merkleRoot
  * exactly one tx of type > 5 (a hidden-from-filtered-blocks tx) exists

Writes test-vectors/block/mainnet_type7_block.json. 64-hex values in the JSON
are DISPLAY order (AGENTS rule 7: tests use Hash256::from_display_hex);
"header" and "raw_block" are raw wire bytes (what Block::decode eats).
"""
import base64
import hashlib
import json
import os
import sys
import time
import urllib.request

HEIGHT = 1466251  # pinned (P4F-17): the A1-4 live run's type-7 (future) tx block
RPC_URL = "http://127.0.0.1:18776/"
COOKIE = os.path.expanduser("~/.cache/raptor-lite/p0-04-node/.cookie")
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mainnet_type7_block.json")


def sha256d(b: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def merkle_root(leaves):
    """Core-rule root (tools/vectors/merkle_mainnet.py, P2-BO-3): positional
    adjacent pairs, sha256d(left || right); an odd level duplicates its last
    leaf."""
    if not leaves:
        raise ValueError("no leaves")
    lvl = list(leaves)
    while len(lvl) > 1:
        if len(lvl) % 2 == 1:
            lvl.append(lvl[-1])
        lvl = [sha256d(lvl[i] + lvl[i + 1]) for i in range(0, len(lvl), 2)]
    return lvl[0]


def rpc(method, params):
    body = json.dumps({"jsonrpc": "1.0", "id": "p4f17", "method": method, "params": params}).encode()
    c = open(COOKIE).read().strip()
    u, _, p = c.partition(":")
    auth = "Basic " + base64.b64encode(f"{u}:{p}".encode()).decode()
    req = urllib.request.Request(
        RPC_URL, data=body,
        headers={"Content-Type": "application/json", "Authorization": auth},
    )
    with urllib.request.urlopen(req, timeout=120) as r:
        out = json.loads(r.read())
    if out.get("error"):
        raise RuntimeError(f"{method}: {out['error']}")
    return out["result"]


def main():
    bh = rpc("getblockhash", [HEIGHT])
    raw = bytes.fromhex(rpc("getblock", [bh, False]))
    vb = rpc("getblock", [bh, True])
    node_txids = vb["tx"]
    node_raw = raw[:80]
    block_hash_internal = sha256d(node_raw)
    if block_hash_internal[::-1].hex() != bh:
        sys.exit(f"self-check FAIL: sha256d(header) {block_hash_internal[::-1].hex()} != getblockhash {bh}")
    tip = rpc("getblockcount", [])
    banner = rpc("getnetworkinfo", [])["subversion"]

    # The header's merkleRoot field: internal bytes are 36..68 as stored;
    # display order reverses them (AGENTS rule 7).
    root_internal = node_raw[36:68]
    merkle_root_display = root_internal[::-1].hex()

    ref_root = merkle_root([bytes.fromhex(t)[::-1] for t in node_txids])
    if ref_root != root_internal:
        sys.exit("self-check FAIL: reference merkle root over txids != header merkleRoot")

    txs = []
    for pos, txid in enumerate(node_txids):
        hexraw = rpc("getrawtransaction", [txid, False])
        rawbytes = bytes.fromhex(hexraw)
        # The full nVersion u32: low 16 = version, high 16 = tx type
        # (decoderawtransaction reports only the low 16 — read the bytes).
        nver = int.from_bytes(rawbytes[:4], "little")
        dec = rpc("decoderawtransaction", [hexraw])
        outputs = []
        for o in dec.get("vout", []):
            hx = o["scriptPubKey"]["hex"]
            entry = {"n": o["n"], "value_sats": round(o["value"] * 10**8), "script": hx}
            if len(hx) == 50 and hx[:4] == "76a9" and hx[-4:] == "88ac":
                entry["p2pkh_hash160"] = bytes.fromhex(hx[6:46])[::-1].hex()  # display order (rule 7)
            outputs.append(entry)
        txs.append({
            "txid": txid, "pos": pos, "version": nver & 0xFFFF, "type": nver >> 16,
            "hidden": (nver >> 16) > 5, "outputs": outputs,
        })

    hidden = [t for t in txs if t["hidden"]]
    if len(hidden) != 1:
        sys.exit(f"self-check FAIL: expected exactly one hidden (type>5) tx, got {len(hidden)}")

    out = {
        "card": "P4F-17",
        "name": "mainnet block holding a real type-7 (future) tx — full raw block from read-only getblock",
        "height": HEIGHT,
        "block_hash": bh,
        "header": raw[:80].hex(),
        "merkle_root": merkle_root_display,
        "raw_block": raw.hex(),
        "txs": txs,
        "provenance": {
            "local_node": "127.0.0.1:18776 (p0-04)",
            "node_banner": banner,
            "node_tip_at_capture": tip,
            "recorded_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        },
        "note": ("64-hex values are display order (AGENTS rule 7); tests use "
                 "Hash256::from_display_hex / to_display_hex. 'header' and "
                 "'raw_block' are raw wire bytes (what Block::decode eats). "
                 "p2pkh_hash160 is display order (wire bytes reversed). "
                 "A tx's hidden flag: version field (u32) >> 16 > 5."),
    }
    with open(OUT, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")
    print(f"captured block h{HEIGHT} ({len(node_txids)} txs) -> {OUT}")
    print(f"  block_hash   {bh}")
    print(f"  merkle_root  {merkle_root_display}")
    h = hidden[0]
    print(f"  hidden tx    {h['txid']} pos {h['pos']} version {h['version']} type {h['type']}")
    for o in h["outputs"]:
        extra = f" -> {o['p2pkh_hash160']}" if "p2pkh_hash160" in o else ""
        print(f"    out {o['n']} = {o['value_sats']} sats{extra}")


if __name__ == "__main__":
    main()
