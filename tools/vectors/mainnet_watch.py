#!/usr/bin/env python3
"""mainnet_watch.py — build test-vectors/mainnet/watch.json (P0-07C).

Fetches the full Raptoreum mainnet chain over P2P (default: the local synced
node at 127.0.0.1:18775), scans every coinbase for MN-payment outputs, and
emits a watch corpus of 3 public mainnet addresses x 10-200 txs each with
provenance (tool+commit, peer, tip, captured_at).

Mechanism (Raptoreum Core develop@458a069, src/smartnode/smartnode-payments.cpp
CSmartnodePayments::GetBlockTxOuts + miner.cpp FillBlockPayments): every block
pays exactly one deterministic-MN-list payee; the payout lands in the block's
COINBASE as an extra CTxOut (scriptPayout / scriptOperatorPayout). Superblocks
are disabled on mainnet (nSuperblockStartBlock=INT_MAX), so coinbase scanning
sees all MN payments.

Usage:
  python3 mainnet_watch.py fetch  --peer 127.0.0.1:18775 --out <dir>/blocks.bin
  python3 mainnet_watch.py scan   --blocks <dir>/blocks.bin --out watch.json \
                [--limit 200] [--count 3] [--rpc 127.0.0.1:18776 --cookie FILE]
  python3 mainnet_watch.py selftest

Exit codes: 0 ok, 1 fetch/scan failure, 2 usage error.
"""
import argparse
import hashlib
import json
import os
import struct
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import p2p_capture as cp  # noqa: E402  (Peer, varint, dhash, rev, magic)

MSG_BLOCK = 2  # CInv type; blocks in getdata (Dash/RTM wire: MSG_TX=1, MSG_BLOCK=2)
HDR_SIZE = 80
CHUNK = 1 << 20


def _commit():
    import subprocess
    try:
        return subprocess.run(["git", "rev-parse", "HEAD"],
                              cwd=os.path.dirname(os.path.abspath(__file__)),
                              capture_output=True, text=True, timeout=10
                              ).stdout.strip()[:12]
    except Exception:
        return "unknown"


# ------------------------------------------------------------------ reader
class BlockReader:
    """Buffered sequential reader over the fetched block file."""

    def __init__(self, f):
        self.f = f
        self.buf = b""
        self.off = 0

    def ensure(self, n):
        while len(self.buf) - self.off < n:
            chunk = self.f.read(CHUNK)
            if not chunk:
                raise EOFError("block file ended")
            self.buf = self.buf[self.off:] + chunk
            self.off = 0

    def read(self, n):
        self.ensure(n)
        out = self.buf[self.off:self.off + n]
        self.off += n
        return out

    def varint(self):
        c = self.read(1)[0]
        if c < 0xFD:
            return c
        if c == 0xFD:
            return struct.unpack("<H", self.read(2))[0]
        if c == 0xFE:
            return struct.unpack("<I", self.read(4))[0]
        return struct.unpack("<Q", self.read(8))[0]

    def varbytes(self):
        n = self.varint()
        return self.read(n)


# ------------------------------------------------------------------ fetch
def fetch_chain(p, out_path, resume_from=0, progress_every=50000):
    """Download every block genesis..tip, append sequentially to out_path."""
    info = p.handshake()
    print("peer services=%x start_height=%d subver=%s" %
          (info["services"], info["start_height"], info["subver"]), file=sys.stderr)

    # 1) header chain from genesis -> tip
    print("getheaders from genesis...", file=sys.stderr, flush=True)
    last_stored = cp.rev(cp.GENESIS_HASH)  # stored bytes
    last_display = cp.GENESIS_HASH         # display hex (for getheaders locator)
    hashes = []  # display-order hash strings, in height order
    height = 0
    t0 = time.time()
    while True:
        pl = p.request("getheaders", cp.getheaders_payload(last_display),
                       "headers", timeout=120)
        hdrs = cp.parse_headers_msg(pl)
        if not hdrs:
            break
        for h in hdrs:
            parsed = cp.parse_header(h)
            if parsed["prev_hash"] != last_display:
                raise ValueError("header chain broken at height %d" % height)
            parsed["height"] = height + 1
            parsed["hash"] = cp.block_hash(h)
            hashes.append(parsed["hash"])
            last_stored = cp.rev(parsed["hash"])
            last_display = parsed["hash"]
            height += 1
        if len(hdrs) < cp.MAX_HEADERS_PER_GETHEADERS:
            break
        print("  headers %d (%.0fs)" % (height, time.time() - t0),
              file=sys.stderr, flush=True)
    # getheaders(1, genesis) returns the genesis CHILD first, so the list
    # covers chain heights 1..len(hashes) — the tip's true height is len.
    n_blocks = len(hashes)
    tip_height = n_blocks
    print("headers done: tip height %d, tip %s" % (tip_height, hashes[-1]),
          file=sys.stderr, flush=True)
    by_hash = {h: i for i, h in enumerate(hashes)}  # display hash -> height idx

    # 2) getdata in batches; buffer unordered arrivals; flush contiguous runs
    out = open(out_path, "ab")
    written = resume_from
    pending = {}
    batch = 1000
    start_idx = resume_from
    t0 = time.time()
    last_progress = 0
    while written < n_blocks:
        want = min(batch, n_blocks - written)
        invs = b""
        for i in range(start_idx, start_idx + want):
            invs += struct.pack("<I", MSG_BLOCK) + cp.rev(hashes[i])
        p.send_message("getdata", cp.varint(want) + invs)
        while written < start_idx + want:
            cmd, pl = p.read_message()
            if cmd == "ping":
                p.send_message("pong", pl)
                continue
            if cmd == "inv":
                items = []
                n, off = 0, 0
                while off < len(pl):
                    n, off = cp.read_varint(pl, off)
                    for _ in range(n):
                        t, h = struct.unpack_from("<I32s", pl, off)
                        off += 36
                        if t == MSG_BLOCK:
                            items.append(h)  # stored-byte hash, as the wire expects
                need = [h for h in items if h not in pending]
                if need:
                    inv = b"".join(struct.pack("<I", MSG_BLOCK) + h for h in need[:want])
                    p.send_message("getdata", cp.varint(len(inv) // 36) + inv)
                continue
            if cmd != "block":
                continue
            bh = cp.block_hash(pl[:HDR_SIZE])
            idx = by_hash.get(bh)
            if idx is None or idx < start_idx:
                continue  # unknown / duplicate / already sent
            pending[idx] = pl
            while written in pending:
                out.write(pending.pop(written))
                written += 1
            out.flush()
            if time.time() - last_progress > 10 or written == n_blocks:
                rate = (written - resume_from) / max(1e-9, time.time() - t0)
                eta = (n_blocks - written) / max(1e-9, rate)
                print("  blocks %d/%d (%.1f MB/s, eta %.0fs)" %
                      (written, n_blocks, rate * 1300 / 1e6, eta),
                      file=sys.stderr, flush=True)
                last_progress = time.time()
        start_idx = written
        if written < start_idx + batch:
            missing = [i for i in range(start_idx, min(start_idx + batch, n_blocks))
                       if i not in pending]
            invs = b"".join(struct.pack("<I", MSG_BLOCK) + cp.rev(hashes[i]) for i in missing)
            if invs:
                p.send_message("getdata", cp.varint(len(missing)) + invs)
                time.sleep(1.0)
    out.close()
    return tip_height, hashes[-1], written


def cmd_fetch(a):
    resume = 0
    if os.path.exists(a.index) and os.path.exists(a.out):
        try:
            idx = json.load(open(a.index))
            resume = idx.get("blocks", 0)
            print("resuming from block %d" % resume, file=sys.stderr)
        except Exception:
            pass
    ip, _, port = a.peer.partition(":")
    p = cp.Peer(ip, int(port or 18775), timeout=30.0, magic=cp.MAGIC)
    try:
        if getattr(a, "max_blocks", 0):
            info = p.handshake()
            print("peer services=%x start_height=%d" %
                  (info["services"], info["start_height"]), file=sys.stderr)
            pl = p.request("getheaders", cp.getheaders_payload(cp.GENESIS_HASH),
                           "headers", timeout=120)
            hdrs = cp.parse_headers_msg(pl)[:a.max_blocks]
            last = cp.GENESIS_HASH  # display hash; parse_header prev_hash is display
            hashes = []
            for hb in hdrs:
                parsed = cp.parse_header(hb)
                if parsed["prev_hash"] != last:
                    raise ValueError("header chain broken")
                bh = cp.block_hash(hb)
                hashes.append(bh)
                last = bh
            out = open(a.out, "wb")
            pending = {}
            invs = b"".join(struct.pack("<I", MSG_BLOCK) + cp.rev(h) for h in hashes)
            p.send_message("getdata", cp.varint(len(hashes)) + invs)
            got = 0
            while got < len(hashes):
                cmd, pl = p.read_message()
                if cmd == "ping":
                    p.send_message("pong", pl)
                    continue
                if cmd != "block":
                    continue
                bh = cp.block_hash(pl[:HDR_SIZE])
                idx = {h: i for i, h in enumerate(hashes)}.get(bh)
                if idx is None:
                    continue
                pending[idx] = pl
                while got in pending:
                    out.write(pending.pop(got))
                    got += 1
            out.close()
            print(json.dumps({"blocks": got, "tip_height": got,
                              "tip_hash": hashes[-1], "peer": a.peer,
                              "note": "--max-blocks limited fetch (heights 1..got)"},
                             indent=2))
            return
        tip_height, tip_hash, written = fetch_chain(p, a.out, resume_from=resume)
    finally:
        p.close()
    idx = {
        "blocks": written,
        "tip_height": tip_height,
        "tip_hash": tip_hash,
        "genesis_hash": cp.GENESIS_HASH,
        "peer": a.peer,
        "source": "tools/vectors/mainnet_watch.py @%s — P2P full-chain fetch" % _commit(),
        "captured_at": int(time.time()),
        "bytes": os.path.getsize(a.out),
    }
    json.dump(idx, open(a.index, "w"), indent=2)
    print(json.dumps(idx, indent=2))


# ------------------------------------------------------------------ scan
def tx_header(r):
    """RTM tx header (primitives/transaction.h CTransaction::Serialize):
    4-byte int32 = nVersion | (nType << 16). Returns (version, ntype)."""
    (vt,) = struct.unpack("<I", r.read(4))
    return vt & 0xFFFF, (vt >> 16) & 0xFFFF


def coinbase_outputs(r):
    """Parse the coinbase tx from reader r (positioned at tx start).
    Returns (vouts, version, ntype) with vouts = [(value_sats, script_bytes)].
    Layout: packed version|type<<16 (u32), vin (coinbase: exactly 1, null
    prevout + scriptSig + seq), vout, locktime u32, [extrapayload if
    version==3 and type!=TRANSACTION_NORMAL]."""
    version, ntype = tx_header(r)
    n = r.varint()
    if n != 1:
        raise ValueError("coinbase with %d vins" % n)
    r.read(36)  # prevout (null)
    r.varbytes()  # scriptsig (OP_RETURN + cbTx payload)
    r.read(4)   # sequence
    nv = r.varint()
    vouts = []
    for _ in range(nv):
        (value,) = struct.unpack("<q", r.read(8))
        spk = r.varbytes()
        vouts.append((value, spk))
    r.read(4)   # locktime
    if version == 3 and ntype != 0:
        r.varbytes()  # extrapayload
    return vouts, version, ntype


def skip_tx(r):
    """Skip one non-coinbase tx (packed version|type<<16, vins, vouts,
    locktime, [extrapayload])."""
    version, ntype = tx_header(r)
    n = r.varint()
    for _ in range(n):
        r.read(36)
        r.varbytes()
        r.read(4)
    n = r.varint()
    for _ in range(n):
        r.read(8)
        r.varbytes()
    r.read(4)
    if version == 3 and ntype != 0:
        r.varbytes()


def scan_blocks(blocks_path, want=None, progress_every=200000):
    """Stream the block file; yield (height, block_hash, vout_idx, value_sats, script).
    With want (set of script bytes) yields only matching outputs.
    Heights are TRUE chain heights: the fetch starts at the genesis child
    (getheaders from the genesis locator), so list index i = height i+1."""
    f = open(blocks_path, "rb")
    r = BlockReader(f)
    h = 1
    while True:
        try:
            hdr = r.read(HDR_SIZE)
        except EOFError:
            break
        if h == 1 and cp.parse_header(hdr)["prev_hash"] != cp.GENESIS_HASH:
            raise ValueError(
                "first block is not the genesis child (prev=%s); "
                "heights would be uncalibrated" % cp.parse_header(hdr)["prev_hash"])
        bh = cp.block_hash(hdr)
        ntx = r.varint()
        vouts, _version, _ntype = coinbase_outputs(r)
        for i, (value, script) in enumerate(vouts):
            if want is None or script in want:
                yield h, bh, i, value, script
        for _ in range(ntx - 1):
            skip_tx(r)
        h += 1
        if h % progress_every == 0:
            print("  scanned %d blocks" % h, file=sys.stderr, flush=True)
    f.close()
    if h:
        print("  scanned %d blocks total" % h, file=sys.stderr, flush=True)


def base58(s):
    alpha = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
    n = int.from_bytes(s, "big")
    out = ""
    while n:
        n, rem = divmod(n, 58)
        out = alpha[rem] + out
    z = 0
    while z < len(s) and s[z] == 0:
        z += 1
    return "1" * z + out


def p2pkh_addr(script):
    if len(script) == 25 and script[:3] == b"\x76\xa9\x14" and script[-2:] == b"\x88\xac":
        h160 = script[3:23]
        return base58(bytes([0x3C]) + h160 +
                      hashlib.sha256(hashlib.sha256(bytes([0x3C]) + h160).digest()).digest()[:4])
    return None


def spotcheck_rpc(host, cookie, addrs, all_txs=False):
    """Verify each address's recorded payments via getblock(hash, 2): coinbase
    vout height/script/value must match. all_txs -> every tx, else first/mid/last."""
    import urllib.request
    cred = None
    if cookie:
        c = open(cookie, "rb").read().decode().strip()
        u, p = c.split(":", 1)
        import base64
        cred = "Basic " + base64.b64encode(("%s:%s" % (u, p)).encode()).decode()
    out = []
    for e in addrs:
        # verify first, middle and last recorded payment against RPC
        txs = e["txs"]
        n = len(txs)
        picks = set(range(n)) if all_txs else {0, n // 2, n - 1}
        res = ("ok", "")
        for idx in sorted(picks):
            last = txs[idx]
            try:
                body = json.dumps({"json": "1.0", "id": 1, "method": "getblock",
                                   "params": [last["block_hash"], 2]}).encode()
                req = urllib.request.Request("http://%s" % host, data=body,
                                             headers={"Content-Type": "application/json",
                                                      **({"Authorization": cred} if cred else {})})
                r = json.load(urllib.request.urlopen(req, timeout=60))
                if r.get("error"):
                    res = ("fail", "getblock error at tx %d: %s" % (idx, r["error"]))
                    break
                blk = r["result"]
                vo = blk["tx"][0]["vout"][last["vout"]]
                ok = (blk["height"] == last["height"]
                      and abs(vo["value"] - last["value_rt"]) < 1e-6
                      and vo["scriptPubKey"]["hex"] == e["script_pubkey_hex"])
                if not ok:
                    res = ("fail", "mismatch at tx %d (h=%s)" % (idx, last["height"]))
                    break
            except Exception as ex:
                res = ("fail", repr(ex))
                break
        if res[0] == "ok":
            res = ("ok", "%d/%d payments spot-checked vs RPC" % (len(picks), n))
        out.append({"address": e["address"], "status": res[0], "detail": res[1]})
    return out


def cmd_scan(a):
    t0 = time.time()
    # pass 1: count coinbase outputs per script
    print("pass 1: counting coinbase outputs per script...", file=sys.stderr, flush=True)
    counts, first_at, last_at = {}, {}, {}
    h = -1
    for h, bh, i, value, script in scan_blocks(a.blocks):
        k = script.hex()
        counts[k] = counts.get(k, 0) + 1
        first_at.setdefault(k, h)
        last_at[k] = h
    tip = h
    print("  %d distinct scripts in %d blocks (%.0fs)" %
          (len(counts), tip + 1, time.time() - t0), file=sys.stderr, flush=True)

    # select candidates: prefer counts in [10, limit] (natural 10-200 window);
    # fill from above-limit addresses (most recent `limit` txs kept) if needed.
    in_range = sorted([k for k, c in counts.items() if 10 <= c <= a.limit],
                      key=lambda k: (-counts[k], k))
    above = sorted([k for k, c in counts.items() if c > a.limit],
                   key=lambda k: (counts[k], k))
    chosen = in_range[:a.count]
    chosen += above[:a.count - len(chosen)]
    if len(chosen) < a.count:
        print("WARNING: only %d candidate addresses found" % len(chosen),
              file=sys.stderr)

    # pass 2: collect records for chosen scripts
    want = {bytes.fromhex(k) for k in chosen}
    print("pass 2: collecting %d addresses..." % len(want), file=sys.stderr, flush=True)
    recs = {k: [] for k in chosen}
    for h, bh, i, value, script in scan_blocks(a.blocks, want=want):
        k = script.hex()
        if len(recs[k]) < a.limit:
            recs[k].append({"height": h, "block_hash": bh, "vout": i, "value": value})
    for k in recs:  # keep most recent `limit` (scan is oldest-first)
        recs[k] = recs[k][-a.limit:]

    # optional MN context from our mnlistdiff vector (if present)
    mnctx = {}
    ml = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "test-vectors",
                      "mnlistdiff", "full_base0_tip.json")
    if os.path.exists(ml):
        try:
            d = json.load(open(ml))
            for m in d.get("mn_list", []):
                mnctx["76a914" + m["key_id_voting"] + "88ac"] = {
                    "key_id_voting": m["key_id_voting"],
                    "pro_reg_tx_hash": m["pro_reg_tx_hash"],
                    "service": m.get("service"),
                }
        except Exception as e:
            print("  mnlistdiff context unavailable: %r" % e, file=sys.stderr)

    addrs = []
    for k in sorted(chosen, key=lambda k: (-counts[k], k)):
        entry = {
            "address": p2pkh_addr(bytes.fromhex(k)),
            "script_pubkey_hex": k,
            "mn_context": mnctx.get(k),
            "payments_in_window": counts[k],
            "first_payment_height": first_at[k],
            "last_payment_height": last_at[k],
            "txs": [{"height": r["height"], "block_hash": r["block_hash"],
                     "vout": r["vout"], "value_rt": r["value"] / 1e8,
                     "value_satoshi": r["value"]} for r in recs[k]],
        }
        addrs.append(entry)

    out = {
        "source": ("tools/vectors/mainnet_watch.py @%s — P2P full-chain fetch from %s "
                   "+ coinbase output scan; Raptoreum Core develop@458a069 wire format"
                   % (_commit(), a.peer or "local node")),
        "captured_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "chain": {
            "genesis_hash": cp.GENESIS_HASH,
            "tip_height": tip,
            "note": ("MN rewards are coinbase outputs (CSmartnodePayments::GetBlockTxOuts "
                     "pays one SML payee per block; superblocks disabled on mainnet, "
                     "nSuperblockStartBlock=INT_MAX). One block = one MN payment output."),
        },
        "addresses": addrs,
    }
    with open(a.out, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")

    if a.rpc:
        spot = spotcheck_rpc(a.rpc, a.cookie, addrs, all_txs=a.verify_all)
        out["spotcheck"] = spot
        with open(a.out, "w") as f:
            json.dump(out, f, indent=2)
            f.write("\n")
        for s in spot:
            print("  spotcheck %s: %s (%s)" % (s["address"], s["status"], s["detail"]),
                  file=sys.stderr)
            if s["status"] != "ok":
                sys.exit(1)
    print("wrote %s (%d addresses)" % (a.out, len(addrs)), file=sys.stderr)
    print(json.dumps({os.path.basename(a.out):
                      [(e["address"], len(e["txs"]), e["payments_in_window"]) for e in addrs]},
                     indent=2))


def cmd_selftest(_a):
    # synthetic 2-block chain in the RTM tx layout (packed version|type<<16,
    # primitives/transaction.h); coinbase pays the same P2PKH in both blocks
    spk = b"\x76\xa9\x14" + bytes(range(20)) + b"\x88\xac"
    CB_TYPE = 5  # TRANSACTION_COINBASE
    genesis_stored = cp.rev(cp.GENESIS_HASH)  # stored 32 bytes
    assert isinstance(genesis_stored, bytes)
    cb = struct.pack("<I", 2 | (CB_TYPE << 16))  # version 2, type COINBASE
    cb += b"\x01" + b"\x00" * 36 + b"\x03" + b"\xaa" * 3  # 1 vin (null prevout)
    cb += b"\x00\x00\x00\x00" + b"\x02"  # seq, 2 vouts
    cb += struct.pack("<q", 457000000000) + b"\x19" + spk
    cb += struct.pack("<q", 1000) + b"\x19" + spk
    cb += b"\x00\x00\x00\x00"  # locktime
    other = struct.pack("<I", 2)  # version 2, type NORMAL (0)
    other += b"\x01" + b"\x01" * 36 + b"\x02" + b"\xbb" * 2
    other += b"\x00\x00\x00\x00" + b"\x01" + struct.pack("<q", 55) + b"\x19" + spk
    other += b"\x00\x00\x00\x00"
    blk = (struct.pack("<i", 1) + genesis_stored + b"\x22" * 32 +
           b"\x00\x00\x00\x00" + b"\xff\xff\xff\xff" + b"\x11" * 4) + b"\x02" + cb + other
    blk += (struct.pack("<i", 1) + b"\x11" * 32 + b"\x33" * 32 +
            b"\x00\x00\x00\x00" + b"\xff\xff\xff\xff" + b"\x22" * 4) + b"\x01" + cb
    path = "/tmp/selftest_blocks.bin"
    with open(path, "wb") as f:
        f.write(blk)
    got = list(scan_blocks(path, progress_every=10**9))
    assert len(got) == 4, "expected 4 outputs, got %d" % len(got)
    assert got[0][3] == 457000000000 and got[0][4] == spk, got[0]
    assert [g[0] for g in got] == [1, 1, 2, 2], [g[0] for g in got]
    # filter path
    got2 = list(scan_blocks(path, want={spk}, progress_every=10**9))
    assert len(got2) == 4
    # address encoding vs a REAL mainnet coinbase payout (tip coinbase of the
    # local synced node at capture time): base58check, prefix 0x3C (chainparams.cpp
    # CMainParams: base58Prefixes[PUBKEY_ADDRESS] = 60), addresses start "R"
    real_spk = bytes.fromhex(
        "76a914cc36a8de36f6ff61dbfb798982e8b47354ad4e0e88ac")
    a0 = p2pkh_addr(real_spk)
    assert a0 == "RTtyQU6DoSuNWetT4WUem5qXP5jNYGpwat", a0
    print("selftest OK (coinbase parse, skip_tx, heights, filter, addr=%s)" % a0)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    f = sub.add_parser("fetch")
    f.add_argument("--peer", default="127.0.0.1:18775")
    f.add_argument("--out", required=True)
    f.add_argument("--index", default=None)
    f.add_argument("--max-blocks", type=int, default=0,
                   help="limit fetch to the first N blocks (testing)")
    s = sub.add_parser("scan")
    s.add_argument("--blocks", required=True)
    s.add_argument("--out", required=True)
    s.add_argument("--peer", default=None)
    s.add_argument("--limit", type=int, default=200)
    s.add_argument("--count", type=int, default=3)
    s.add_argument("--rpc", default=None, help="host:port for spotcheck")
    s.add_argument("--cookie", default=None)
    s.add_argument("--verify-all", action="store_true",
                   help="RPC-verify every recorded tx (not just first/mid/last)")
    sub.add_parser("selftest")
    a = ap.parse_args()
    if a.cmd == "fetch":
        a.index = a.index or (a.out + ".index.json")
        cmd_fetch(a)
    elif a.cmd == "scan":
        cmd_scan(a)
    else:
        cmd_selftest(a)


if __name__ == "__main__":
    main()
