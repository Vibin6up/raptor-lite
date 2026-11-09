#!/usr/bin/env python3
"""P4F-17 fixture A capture: real ElectrumX replies for an odd-count mainnet block.

Read-only against x1.raptoreum.com:50001 (ElectrumX) and the local mainnet
node 127.0.0.1:18776 (cookie auth, p0-04) — nothing is sent to the chain.

Captures, for the pinned height:
  * blockchain.block.header            (the 80-byte header, wire-order hex)
  * blockchain.transaction.get_merkle  (one proof per tx — odd counts at
                                       every depth of a 5-leaf tree)
  * blockchain.transaction.get         (every raw tx)
and cross-checks all of it against the local node (getblockhash / getblock):
  * sha256d(header wire bytes) reversed == getblockhash
  * the x1 header bytes == the node's raw header bytes
  * a Python reference Merkle root over the node's txids == the header root
  * every captured get_merkle reply folds (reference fold) to the root
  * every x1 raw tx == the node's raw tx

Writes test-vectors/electrum/mainnet_odd_block.json. 64-hex values in the
JSON are DISPLAY order (AGENTS rule 7: tests use Hash256::from_display_hex);
the "header" and "raw_txs" fields are raw wire bytes (what a decoder eats).
"""
import base64
import hashlib
import json
import os
import socket
import sys
import time
import urllib.request

HEIGHT = 1468756  # pinned (P4F-17): 5 txs — odd count, padded level at each depth
ELECTRUM_HOST, ELECTRUM_PORT = "x1.raptoreum.com", 50001
RPC_URL = "http://127.0.0.1:18776/"
COOKIE = os.path.expanduser("~/.cache/raptor-lite/p0-04-node/.cookie")
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mainnet_odd_block.json")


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


def fold_branch(leaf: bytes, pos: int, branch) -> bytes:
    """Reference fold of an ElectrumX get_merkle reply (bit-driven positional
    pairing; the server's padded-tree branches fold with plain bit logic)."""
    h = leaf
    i = pos
    for entry in branch:
        if i & 1:
            h = sha256d(entry + h)  # the sibling sits left of h
        else:
            h = sha256d(h + entry)  # the sibling sits right of h
        i >>= 1
    return h


def rpc(method, params):
    body = json.dumps({"jsonrpc": "1.0", "id": "p4f17", "method": method, "params": params}).encode()
    auth = None
    if method != "electrum":
        c = open(COOKIE).read().strip()
        u, _, p = c.partition(":")
        auth = "Basic " + base64.b64encode(f"{u}:{p}".encode()).decode()
    req = urllib.request.Request(
        RPC_URL, data=body,
        headers={"Content-Type": "application/json", "Authorization": auth or ""},
    )
    with urllib.request.urlopen(req, timeout=120) as r:
        out = json.loads(r.read())
    if out.get("error"):
        raise RuntimeError(f"{method}: {out['error']}")
    return out["result"]


def electrum_call(method, params):
    payload = (json.dumps({"jsonrpc": "1.0", "id": "p4f17",
                           "method": method, "params": params}) + "\n").encode()
    with socket.create_connection((ELECTRUM_HOST, ELECTRUM_PORT), timeout=30) as s:
        s.sendall(payload)
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = s.recv(4096)
            if not chunk:
                raise RuntimeError("electrum: connection closed mid-reply")
            buf += chunk
    out = json.loads(buf.decode())
    if out.get("error"):
        raise RuntimeError(f"{method}: {out['error']}")
    return out["result"]


def main():
    # ---- local node (reference) ------------------------------------------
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

    # ---- ElectrumX (the captured replies) ---------------------------------
    banner_x = electrum_call("server.banner", [])
    hdr_hex = electrum_call("blockchain.block.header", [HEIGHT, 0])
    if len(hdr_hex) != 160:
        sys.exit(f"self-check FAIL: header hex is {len(hdr_hex)} chars")
    x1_header = bytes.fromhex(hdr_hex)
    if x1_header != node_raw:
        sys.exit("self-check FAIL: x1 header bytes != node raw header bytes")

    # The header's merkleRoot field: internal bytes are 36..68 as stored;
    # display order reverses them (AGENTS rule 7).
    root_internal = node_raw[36:68]
    merkle_root_display = root_internal[::-1].hex()

    proofs, raw_txs, decodes = [], [], []
    for pos, txid in enumerate(node_txids):
        m = electrum_call("blockchain.transaction.get_merkle", [txid, HEIGHT])
        if m["block_height"] != HEIGHT or m["pos"] != pos:
            sys.exit(f"self-check FAIL: get_merkle({txid}) wrong height/pos: {m}")
        folded = fold_branch(
            bytes.fromhex(txid)[::-1], pos,
            [bytes.fromhex(h)[::-1] for h in m["merkle"]])  # display hex -> wire bytes
        if folded != root_internal:
            sys.exit(f"self-check FAIL: get_merkle({txid}) does not fold to the root")
        proofs.append({"txid": txid, "pos": pos, "merkle": m["merkle"]})

        x1_raw = electrum_call("blockchain.transaction.get", [txid])
        node_raw_tx = rpc("getrawtransaction", [txid, False])
        if x1_raw != node_raw_tx:
            sys.exit(f"self-check FAIL: x1 raw tx {txid} != node raw tx")
        raw_txs.append(x1_raw)
        # The full nVersion u32: low 16 = version, high 16 = tx type
        # (decoderawtransaction reports only the low 16 — read the bytes).
        nver = int.from_bytes(bytes.fromhex(x1_raw)[:4], "little")
        dec = rpc("decoderawtransaction", [x1_raw])
        decodes.append({
            "version": nver & 0xFFFF,
            "type": nver >> 16,
            "outputs": [
                {"n": o["n"], "value_sats": round(o["value"] * 10**8),
                 "script": o["scriptPubKey"]["hex"]}
                for o in dec.get("vout", [])
            ],
        })

    # Python reference root over the node's txids (internal bytes).
    ref_root = merkle_root([bytes.fromhex(t)[::-1] for t in node_txids])
    if ref_root != root_internal:
        sys.exit("self-check FAIL: reference merkle root over txids != header root")
    if len(node_txids) % 2 == 0:
        sys.exit(f"fixture A needs an ODD tx count, got {len(node_txids)}")
    if not (3 <= len(node_txids) <= 5):
        sys.exit(f"fixture A wants 3-5 txs, got {len(node_txids)}")

    # The weave test's payment: the first non-coinbase tx with a p2pkh
    # output; record that output exactly.
    payment = None
    for pos, d in enumerate(decodes):
        if pos == 0:
            continue
        pkhs = [o for o in d["outputs"]
                if len(o["script"]) == 50 and o["script"][:4] == "76a9" and o["script"][-4:] == "88ac"]
        if pkhs:
            payment = {"txid": node_txids[pos], "pos": pos, "output_n": pkhs[0]["n"],
                       "value_sats": pkhs[0]["value_sats"], "p2pkh_hash160": bytes.fromhex(pkhs[0]["script"][6:46])[::-1].hex()}
            break
    if payment is None:
        sys.exit("self-check FAIL: no single-p2pkh-output payment tx found")

    out = {
        "card": "P4F-17",
        "name": "mainnet odd-count block (5 txs) — captured ElectrumX replies (get_merkle, header, raw txs)",
        "height": HEIGHT,
        "block_hash": bh,
        "header": hdr_hex,
        "merkle_root": merkle_root_display,
        "txids": node_txids,
        "proofs": proofs,
        "raw_txs": raw_txs,
        "payment": payment,
        "tx_details": [{"txid": t, "pos": p, **d} for p, (t, d) in enumerate(zip(node_txids, decodes))],
        "provenance": {
            "electrum_server": f"{ELECTRUM_HOST}:{ELECTRUM_PORT}",
            "electrum_banner": str(banner_x),
            "local_node": "127.0.0.1:18776 (p0-04)",
            "node_banner": banner,
            "node_tip_at_capture": tip,
            "recorded_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        },
        "note": ("64-hex values are display order (AGENTS rule 7); tests use "
                 "Hash256::from_display_hex / to_display_hex. 'header' and 'raw_txs' "
                 "are raw wire bytes (what Block::decode / RawTx::decode eat). "
                 "Proof 'merkle' entries are display-order 32-byte hashes; "
                 "p2pkh_hash160 is display order (wire bytes reversed)."),
    }
    with open(OUT, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")
    print(f"captured block h{HEIGHT} ({len(node_txids)} txs) -> {OUT}")
    print(f"  block_hash   {bh}")
    print(f"  merkle_root  {merkle_root_display}")
    print(f"  payment      {payment['txid']} pos {payment['pos']} out {payment['output_n']} "
          f"= {payment['value_sats']} sats -> {payment['p2pkh_hash160']}")


if __name__ == "__main__":
    main()
