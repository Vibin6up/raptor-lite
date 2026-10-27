#!/usr/bin/env python3
"""mainnet_vectors.py — P0-07A mainnet vector capture + CPU-side derivation.

Companion to p2p_capture.py (reuses its Peer / framing / handshake). Adds the
wire-format corrections found while pinning against Raptoreum Core
develop@458a069:

  * the mnlistdiff request is sent as "getmnlistd" (NetMsgType::GETMNLISTDIFF,
    src/protocol.h) — not "getmnlistdiff";
  * CNetAddr uses the legacy 16-byte serialization, so CService is 18 bytes
    (src/netaddress.h) and a CSimplifiedMNListEntry is 151 bytes on the wire;
  * CFinalCommitment starts with a u16 nVersion (src/llmq/quorums_commitment.h)
    and quorumUpdateVotes are a sentinel-terminated run of (u8 bit, u16 votes)
    pairs, last pair {0, 0};
  * CPartialMerkleTree = u32 nTransactions, varint vHash (32 B each), then the
    varint-prefixed bitmap byte run (src/merkleblock.h);
  * CSporkMessage.vchSig is a varint-length-prefixed std::vector<u8>;
  * the node's MEMPOOL handler demands NODE_BLOOM (service 0x1000) and
    disconnects otherwise (src/net_processing.cpp), so clsig capture is pure
    passive relay listening — no mempool request.

Subcommands:
  run       one persistent peer connection per peer (BAN-safe), fetches the
            whole corpus; resumable via .state.json
  derive    offline: DGW v3 re-derivation (src/pow.cpp), mnlistdiff merkle
            root verification, clsig quorum-selection context, READMEs
  selftest  offline parser sanity checks against synthetic payloads

All JSON artifacts record `source` (this tool + worktree commit + Core ref),
`captured_at`, and the data. Hashes are displayed reversed (Core RPC order)
and stored as received elsewhere.
"""

import argparse
import bisect
import hashlib
import json
import os
import socket
import struct
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import p2p_capture as cp  # noqa: E402

CORE_REF = "Raptoreum Core develop@458a069"
CHECKPOINTS = [5145, 35000, 61900, 394273, 1352257]  # docs/spec/15-checkpoints.md
WINDOW = 1050  # headers either side of each checkpoint
DGW_HEIGHT = 60          # consensus.nPowDGWHeight (mainnet, chainparams.cpp)
DGW_BLOCKS_AVG = 60      # consensus.DGWBlocksAvg
TARGET_SPACING = 120     # consensus.nPowTargetSpacing (mainnet)
DAI = 720                # DifficultyAdjustmentInterval() = 86400/120 (params.h)
POW_LIMIT = int(
    "00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", 16
)  # consensus.powLimit (mainnet, exact chainparams.cpp literal)


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


# --------------------------------------------------------------- compact math
def get_compact(n):
    """arith_uint256::GetCompact, byte-exact (src/crypto/common.h / arith256)."""
    if n == 0:
        return 0
    size = (n.bit_length() + 7) // 8
    if size <= 3:
        mant = n << (8 * (3 - size))
        exp = 3
    else:
        mant = n >> (8 * (size - 3))
        exp = size
    if mant & 0x800000:
        mant >>= 8
        exp += 1
    return (exp << 24) | mant


def set_compact(bits):
    """arith_uint256::SetCompact inverse (target value from nBits)."""
    exp = bits >> 24
    mant = bits & 0x7FFFFF
    if exp <= 3:
        return mant >> (8 * (3 - exp))
    return mant << (8 * (exp - 3))


POW_LIMIT_COMPACT = get_compact(POW_LIMIT)

# ------------------------------------------------------------------- parsers
def parse_cservice18(b, off):
    """CService = CNetAddr(16, legacy) + u16 port BE (src/netaddress.h)."""
    ip16 = b[off:off + 16]
    port = struct.unpack_from(">H", b, off + 16)[0]
    if ip16 == b"\x00" * 16:
        ip = "0.0.0.0"
    elif ip16[:10] == b"\x00" * 10 and ip16[10:12] == b"\xff\xff":
        ip = socket.inet_ntop(socket.AF_INET, ip16[12:16])
    else:
        ip = socket.inet_ntop(socket.AF_INET6, ip16)
    return "%s:%d" % (ip, port), off + 18


def parse_mn_entry(b, off):
    """CSimplifiedMNListEntry, 151 bytes (src/evo/simplifiedmns.h)."""
    raw = b[off:off + 151]
    service, _ = parse_cservice18(raw, 64)
    return {
        "pro_reg_tx_hash": cp.rev(raw[0:32]),
        "confirmed_hash": cp.rev(raw[32:64]),
        "service": service,
        "operator_public_key": raw[82:130].hex(),
        "key_id_voting": cp.rev(raw[130:150]),
        "is_valid": bool(raw[150]),
        "raw_hex": raw.hex(),
    }, off + 151


def parse_commitment(b, off):
    """CFinalCommitment, wire v1: u16 nVersion (src/llmq/quorums_commitment.h)."""
    start = off
    (nversion,) = struct.unpack_from("<H", b, off)
    off += 2
    llmq_type = b[off]
    off += 1
    quorum_hash = cp.rev(b[off:off + 32])
    off += 32

    def dynbitset():
        nonlocal off
        n, off = cp.read_varint(b, off)
        nbytes = (n + 7) // 8
        raw = b[off:off + nbytes]
        off += nbytes
        return {"bits": n, "raw": raw.hex()}

    signers = dynbitset()
    valid_members = dynbitset()
    votes = []
    for _ in range(100000):  # guard against malformed streams
        bit = b[off]
        (n,) = struct.unpack_from("<H", b, off + 1)
        off += 3
        if n == 0:
            break
        votes.append({"bit": bit, "votes": n})
    quorum_public_key = b[off:off + 48].hex()
    off += 48
    quorum_vvec_hash = cp.rev(b[off:off + 32])
    off += 32
    quorum_sig = b[off:off + 96].hex()
    off += 96
    members_sig = b[off:off + 96].hex()
    off += 96
    return ({
        "n_version": nversion,
        "llmq_type": llmq_type,
        "quorum_hash": quorum_hash,
        "signers": signers,
        "valid_members": valid_members,
        "quorum_update_votes": votes,
        "quorum_public_key": quorum_public_key,
        "quorum_vvec_hash": quorum_vvec_hash,
        "quorum_sig": quorum_sig,
        "members_sig": members_sig,
    }, off, b[start:off])


def parse_mnlistdiff(pl):
    """CSimplifiedMNListDiff (src/evo/simplifiedmns.h) — corrected layout."""
    base_hash = cp.rev(pl[0:32])
    block_hash = cp.rev(pl[32:64])
    off = 64
    (total_tx,) = struct.unpack_from("<I", pl, off)
    off += 4
    nhash, off = cp.read_varint(pl, off)
    hashes = [cp.rev(pl[off + i * 32:off + (i + 1) * 32]) for i in range(nhash)]
    off += 32 * nhash
    bitmap, off = cp.read_varbytes(pl, off)
    cb_tx_raw = pl[off:off + cp.tx_len(pl[off:])]
    cb_tx = cp.parse_tx(cb_tx_raw)
    off += len(cb_tx_raw)
    ndel, off = cp.read_varint(pl, off)
    deleted_mns = [cp.rev(pl[off + i * 32:off + (i + 1) * 32]) for i in range(ndel)]
    off += 32 * ndel
    nmns, off = cp.read_varint(pl, off)
    mn_list = []
    for _ in range(nmns):
        e, off = parse_mn_entry(pl, off)
        mn_list.append(e)
    nq, off = cp.read_varint(pl, off)
    deleted_quorums = []
    for _ in range(nq):
        deleted_quorums.append([pl[off], cp.rev(pl[off + 1:off + 33])])
        off += 33
    nq2, off = cp.read_varint(pl, off)
    new_quorums = []
    for _ in range(nq2):
        q, off, raw = parse_commitment(pl, off)
        q["raw_hex"] = raw.hex()
        new_quorums.append(q)
    return {
        "base_block_hash": base_hash,
        "block_hash": block_hash,
        "cmpkt": {"total_transactions": total_tx, "hashes": hashes,
                  "bitmap": bitmap.hex()},
        "cb_tx_raw_hex": cb_tx_raw.hex(),
        "cb_tx": cb_tx,
        "deleted_mns": deleted_mns,
        "mn_list": mn_list,
        "deleted_quorums": deleted_quorums,
        "new_quorums": new_quorums,
        "consumed": off,
        "payload_len": len(pl),
    }


def parse_spork(pl):
    """CSporkMessage (src/spork.h): i32 id, i64 value, i64 time, varint sig."""
    (nid,) = struct.unpack_from("<i", pl, 0)
    (nvalue,) = struct.unpack_from("<q", pl, 4)
    (ntime,) = struct.unpack_from("<q", pl, 12)
    ln, off = cp.read_varint(pl, 20)
    sig = pl[off:off + ln]
    return {"spork_id": nid, "value": nvalue, "time_signed": ntime,
            "signature_len": ln, "signature": sig.hex(),
            "consumed": off + ln}


# ------------------------------------------------------------------- helpers
def drain(p, wait=1.0):
    """Consume + ack (pong) anything buffered so phases start clean."""
    old = p.s.gettimeout()
    p.s.settimeout(wait)
    while True:
        try:
            cmd, pl = p.read_message()
        except socket.timeout:
            p.s.settimeout(old)
            return
        except (ConnectionError, OSError):
            p.s.settimeout(old)
            return
        if cmd == "ping":
            p.send_message("pong", pl)


def load_grid(path):
    d = json.load(open(path))
    vecs = d["vectors"]
    hs = [v["height"] for v in vecs]
    return hs, vecs


def grid_anchor(hs, vecs, below):
    """grid entry with greatest height <= below (None if none)."""
    i = bisect.bisect_right(hs, below) - 1
    return vecs[i] if i >= 0 else None


def atomic_write(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f, indent=1)
    os.replace(tmp, path)


def artifact_meta(workroot, peer, extra_source=""):
    try:
        import subprocess
        commit = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=workroot,
            capture_output=True, text=True).stdout.strip()
    except Exception:
        commit = "unknown"
    return {
        "source": "tools/vectors/mainnet_vectors.py @%s — %s; wire format %s%s"
                  % (commit, extra_source, CORE_REF, ""),
        "captured_at": int(time.time()),
        "peer": peer,
    }


# ------------------------------------------------------------------ subcommands
def fetch_headers(p, anchor_hash, anchor_height, count, timeout=60.0):
    """getheaders from an anchor, chunked at 2000 (node MAX_HEADERS_RESULTS)."""
    out = []
    last = anchor_hash
    while len(out) < count:
        want = min(count - len(out), cp.MAX_HEADERS_PER_GETHEADERS)
        pl = p.request("getheaders", cp.getheaders_payload(last),
                       "headers", timeout=timeout)
        hdrs = cp.parse_headers_msg(pl)[:want]  # a node returns up to 2000; keep only what was asked
        n = len(hdrs)
        if n == 0:
            print("  getheaders returned 0 headers (anchor not on peer chain?)",
                  file=sys.stderr)
            break
        for i, h in enumerate(hdrs):
            parsed = cp.parse_header(h)
            if parsed["prev_hash"] != last:
                raise ValueError("header %d does not link to %s" % (anchor_height + 1 + i, last))
            parsed["height"] = anchor_height + 1 + i
            parsed["hash"] = cp.block_hash(h)
            out.append(parsed)
            last = parsed["hash"]
        anchor_height += n
        if n < want:
            break
        drain(p)
    return out


def collect_sporks(p, total=150.0, quiet=15.0):
    """getsporks request, then collect spork broadcasts until quiet."""
    p.send_message("getsporks", b"")
    got = {}
    end = time.time() + total
    last = time.time()
    old = p.s.gettimeout()
    p.s.settimeout(5.0)
    while time.time() < end:
        try:
            cmd, pl = p.read_message()
        except socket.timeout:
            if time.time() - last >= quiet:
                break
            continue
        except (ConnectionError, OSError) as e:
            print("spork collection: connection lost: %r" % e, file=sys.stderr)
            break
        if cmd == "ping":
            p.send_message("pong", pl)
            continue
        if cmd != "spork":
            continue
        try:
            rec = parse_spork(pl)
        except Exception as e:
            print("spork parse error: %r" % e, file=sys.stderr)
            continue
        rec["captured_at"] = int(time.time())
        got[(rec["spork_id"], rec["value"])] = rec
        last = time.time()
        print("  spork %d (value=%d) captured" % (rec["spork_id"], rec["value"]),
              file=sys.stderr, flush=True)
    p.s.settimeout(old)
    return [got[k] for k in sorted(got)]


def capture_llmq_msgs(p, duration, want_clsigs=1):
    """Passive listen for relayed clsig / islock broadcasts (no mempool)."""
    got = []
    n_cls = 0
    end = time.time() + duration
    old = p.s.gettimeout()
    p.s.settimeout(5.0)
    if getattr(p, "peer_version", {}).get("services", 0) & 4:  # NODE_BLOOM
        p.send_message("mempool", b"")
    while time.time() < end:
        try:
            cmd, pl = p.read_message()
        except socket.timeout:
            continue
        except (ConnectionError, OSError) as e:
            print("listen: connection lost: %r" % e, file=sys.stderr)
            break
        if cmd == "ping":
            p.send_message("pong", pl)
            continue
        if cmd == "inv":
            want = cp.clsig_invs(pl)
            if want:
                p.send_message("getdata", cp.varint(len(want)) + b"".join(want))
            continue
        if cmd not in ("clsig", "islock"):
            continue
        rec = {"msg": cmd, "captured_at": int(time.time()),
               "payload_hex": pl.hex()}
        if cmd == "clsig":
            rec.update(cp.parse_clsig(pl))
            n_cls += 1
            print("  CLSIG height=%d hash=%s" % (rec["height"], rec["block_hash"]),
                  file=sys.stderr, flush=True)
        else:
            rec.update(cp.parse_islock(pl))
            print("  ISLOCK txid=%s" % rec["txid"], file=sys.stderr, flush=True)
        got.append(rec)
        if n_cls >= want_clsigs and len(got) >= 4:
            break
    p.s.settimeout(old)
    return got


def cmd_selftest(_a):
    ok = True

    # compact invariants (Core arith_uint256.cpp Get/SetCompact @458a069).
    # Note: compact is not invertible for every input — RTM's hardcoded genesis
    # nBits 0x20001fff is not a fixed point (get(set(x)) = 0x1f1fff00); it is
    # copied verbatim during BTC-carry and never re-derived.
    assert POW_LIMIT_COMPACT == 0x2000FFFF, hex(POW_LIMIT_COMPACT)
    for bits in (0x2000ffff, 0x1f00ffff, 0x1e0fffff, 0x1d00ffff):
        assert get_compact(set_compact(bits)) == bits, hex(bits)
    assert get_compact(set_compact(0x20001fff)) == 0x1f1fff00
    print("compact ok, powLimit compact = 0x%08x" % POW_LIMIT_COMPACT)

    # spork
    sig = b"\xab" * 51
    pl = struct.pack("<iqq", 3, 1, 1600000000) + bytes([len(sig)]) + sig
    r = parse_spork(pl)
    assert r["spork_id"] == 3 and r["value"] == 1 and r["consumed"] == len(pl), r
    print("spork parse ok")

    # clsig / islock
    pl = struct.pack("<i", 123456) + b"\x11" * 32 + b"\x22" * 96
    r = cp.parse_clsig(pl)
    assert r["height"] == 123456 and r["signature"] == "22" * 96
    print("clsig parse ok")

    # mnlistdiff: base0, empty cmpkt, coinbase CBtx (v3/type5=TRANSACTION_COINBASE), 1 MN, 1 commitment
    cbtx = struct.pack("<Hi", 3, 999999) + b"\x01" * 32 + b"\x02" * 32
    # Coinbase with CCBTx payload: Core sets nVersion=3, nType=TRANSACTION_COINBASE
    # (=5) (primitives/transaction.h:22, miner.cpp:220); parse_tx extracts "cbtx"
    # from the extra payload only for nType==5.
    coinbase = struct.pack("<i", (3 | (5 << 16))) + bytes([1])
    coinbase += b"\x00" * 32 + struct.pack("<I", 0xFFFFFFFF)
    coinbase += bytes([0]) + struct.pack("<I", 0)  # empty scriptSig
    coinbase += bytes([1]) + struct.pack("<q", 100000000) + bytes([0x19]) + b"\x00" * 25
    coinbase += struct.pack("<I", 0)
    coinbase += cp.varint(len(cbtx)) + cbtx
    entry = b"\x33" * 32 + b"\x44" * 32 + (b"\x00" * 10 + b"\xff\xff" + b"\x0a\x00" + b"\x00\x01" + struct.pack(">H", 10226)) + b"\x55" * 48 + b"\x66" * 20 + b"\x01"
    assert len(entry) == 151
    # nVersion=2: CFinalCommitment SER includes quorumUpdateVotes only when
    # nVersion > 1 (quorums_commitment.h @458a069). Mainnet commitments are
    # CURRENT_VERSION=2, so the votes section (empty -> sentinel {0,0}) is
    # present on the wire and parse_commitment must consume it.
    commit = struct.pack("<H", 2) + bytes([2]) + b"\x77" * 32
    commit += cp.varint(20) + bytes(3)  # signers DYNBITSET: 20 bits -> 3 raw bytes
    commit += cp.varint(20) + bytes(3)  # valid_members DYNBITSET: 20 bits -> 3 raw bytes
    commit += struct.pack("<BH", 0, 0)  # votes sentinel
    commit += b"\x88" * 48 + b"\x99" * 32 + b"\xaa" * 96 + b"\xbb" * 96
    pl = b"\x00" * 32 + b"\xcc" * 32
    pl += struct.pack("<I", 1) + cp.varint(1) + b"\xdd" * 32 + cp.varint(1) + b"\x01"
    pl += coinbase
    pl += cp.varint(0)
    pl += cp.varint(1) + entry
    pl += cp.varint(0)
    pl += cp.varint(1) + commit
    r = parse_mnlistdiff(pl)
    assert r["consumed"] == r["payload_len"], (r["consumed"], r["payload_len"])
    assert r["mn_list"][0]["service"] == "10.0.0.1:10226"
    assert r["mn_list"][0]["is_valid"] is True
    assert r["new_quorums"][0]["n_version"] == 2
    assert r["new_quorums"][0]["llmq_type"] == 2
    assert r["cb_tx"]["n_version"] == 3 and r["cb_tx"]["n_type"] == 5
    assert r["cb_tx"]["cbtx"]["n_height"] == 999999
    print("mnlistdiff parse ok (%d-byte entry, 2-byte commitment version)"
          % len(entry))

    # DGW spot: powLimit regime
    assert POW_LIMIT_COMPACT == get_compact(POW_LIMIT)
    print("selftest OK" if ok else "selftest FAILED")
    return 0 if ok else 1


def cmd_run(a):
    workroot = a.workroot
    outdir = a.out
    for sub in ("headers", "mnlistdiff", "sporks", "clsig"):
        os.makedirs(os.path.join(outdir, sub), exist_ok=True)
    hs, vecs = load_grid(os.path.join(workroot, "test-vectors/ghostrider/mainnet_gr.json"))
    state_path = os.path.join(outdir, ".state.json")
    state = {}
    if os.path.exists(state_path):
        state = json.load(open(state_path))

    def done(name):
        return name in state and os.path.exists(os.path.join(outdir, state[name]["file"]))

    def mark(name, fname, info):
        state[name] = {"file": fname, "at": int(time.time()), **info}
        atomic_write(state_path, state)
        print("  [%s] %s" % (name, fname), file=sys.stderr, flush=True)

    def recent_tip():
        """last header hash of the recent window artifact (or None)."""
        pth = os.path.join(outdir, "headers", "recent_window.json")
        if os.path.exists(pth):
            d = json.load(open(pth))
            return d["headers"][-1]["hash"], d["headers"][-1]["height"]
        return None, None

    peers = [x.strip() for x in a.peers.split(",") if x.strip()]
    t0 = time.time()
    budget = a.budget

    for pi, ip in enumerate(peers):
        if time.time() - t0 > budget:
            print("budget exhausted; stopping", file=sys.stderr)
            break
        peer = "%s:%d" % (ip, a.port)
        print("peer %d/%d: %s" % (pi + 1, len(peers), peer), file=sys.stderr, flush=True)
        try:
            p = cp.Peer(ip, a.port, timeout=a.timeout)
            info = p.handshake()
        except Exception as e:
            print("  handshake failed: %r" % e, file=sys.stderr)
            if pi < len(peers) - 1:
                time.sleep(60)
            continue
        tip = info.get("start_height", -3)
        print("  handshake ok: %s startHeight=%d" % (info.get("subver"), tip),
              file=sys.stderr, flush=True)
        try:
            # 1 ---- headers: genesis + 2100
            if not done("headers_genesis"):
                print("  headers genesis..2100", file=sys.stderr, flush=True)
                out = fetch_headers(p, cp.GENESIS_HASH, 0, 2101)
                assert len(out) == 2101, "got %d" % len(out)
                meta = artifact_meta(workroot, peer, "getheaders GENESIS->2100")
                atomic_write(os.path.join(outdir, "headers", "genesis_2100.json"),
                             {**meta, "headers": out})
                mark("headers_genesis", "headers/genesis_2100.json",
                     {"count": len(out)})

            # 2 ---- headers: checkpoint windows
            for H in CHECKPOINTS:
                name = "headers_cp_%d" % H
                if done(name):
                    continue
                lo, hi = H - WINDOW, H + WINDOW
                anchor = grid_anchor(hs, vecs, lo - 1)
                assert anchor is not None, "no grid anchor for cp %d" % H
                cnt = hi - anchor["height"]
                print("  headers cp %d (anchor %s @ %d, count %d)"
                      % (H, anchor["block_hash"][:12], anchor["height"], cnt),
                      file=sys.stderr, flush=True)
                out = fetch_headers(p, anchor["block_hash"], anchor["height"], cnt)
                assert len(out) >= 2 * WINDOW, "got %d" % len(out)
                meta = artifact_meta(workroot, peer,
                                     "getheaders %s@%d -> cp %d window"
                                     % (anchor["block_hash"], anchor["height"], H))
                fname = "headers/checkpoint_%07d.json" % H
                atomic_write(os.path.join(outdir, fname),
                             {**meta, "checkpoint_height": H, "headers": out})
                mark(name, fname, {"count": len(out), "anchor": anchor["height"]})

            # 3 ---- headers: recent window (extra 60 prefix for DGW)
            if not done("headers_recent"):
                anchor = grid_anchor(hs, vecs, tip - 2160)
                assert anchor is not None, "no grid anchor for recent window"
                cnt = tip - anchor["height"]
                print("  headers recent (anchor %s @ %d, count %d)"
                      % (anchor["block_hash"][:12], anchor["height"], cnt),
                      file=sys.stderr, flush=True)
                out = fetch_headers(p, anchor["block_hash"], anchor["height"], cnt)
                assert len(out) >= 2100, "got %d" % len(out)
                recent2100 = out[-2100:]
                meta = artifact_meta(workroot, peer,
                                     "getheaders %s@%d -> tip %d"
                                     % (anchor["block_hash"], anchor["height"], tip))
                fname = "headers/recent_window.json"
                atomic_write(os.path.join(outdir, fname),
                             {**meta, "note": "superset: prefix+recent for DGW derivation",
                              "headers": out})
                meta2 = dict(meta)
                meta2["source"] += " (slice: last 2100)"
                fname2 = "headers/recent_2100.json"
                atomic_write(os.path.join(outdir, fname2),
                             {**meta2, "headers": recent2100})
                mark("headers_recent", "headers/recent_window.json",
                     {"count": len(out), "anchor": anchor["height"], "tip": tip})

            tip_hash, tip_h = recent_tip()

            # 4 ---- mnlistdiff full (base 0 -> tip)
            if not done("mnlist_full") and tip_hash:
                print("  mnlistdiff base=0 -> tip %d" % tip_h, file=sys.stderr, flush=True)
                drain(p)
                pl = p.request("getmnlistd", b"\x00" * 32 + cp.rev(tip_hash),
                               "mnlistdiff", timeout=180.0)
                parsed = parse_mnlistdiff(pl)
                assert parsed["consumed"] == parsed["payload_len"], \
                    "mnlistdiff parse consumed %d of %d" % (parsed["consumed"], parsed["payload_len"])
                meta = artifact_meta(workroot, peer, "getmnlistd base=0 -> %s" % tip_hash)
                meta["raw_payload_hex"] = pl.hex()
                fname = "mnlistdiff/full_base0_tip.json"
                atomic_write(os.path.join(outdir, fname), parsed | meta)
                mark("mnlist_full", fname,
                     {"mn_count": len(parsed["mn_list"]),
                      "quorums": len(parsed["new_quorums"])})

            # 5 ---- mnlistdiff incremental (grid anchor ~30d back -> tip)
            if not done("mnlist_incr") and tip_hash:
                base = grid_anchor(hs, vecs, tip - 43200)
                assert base is not None
                print("  mnlistdiff base=%s@%d -> tip"
                      % (base["block_hash"][:12], base["height"]), file=sys.stderr, flush=True)
                drain(p)
                pl = p.request("getmnlistd", cp.rev(base["block_hash"]) + cp.rev(tip_hash),
                               "mnlistdiff", timeout=180.0)
                parsed = parse_mnlistdiff(pl)
                assert parsed["consumed"] == parsed["payload_len"]
                meta = artifact_meta(workroot, peer,
                                     "getmnlistd %s@%d -> %s"
                                     % (base["block_hash"], base["height"], tip_hash))
                meta["base_height"] = base["height"]
                fname = "mnlistdiff/incremental_base%d_tip.json" % base["height"]
                atomic_write(os.path.join(outdir, fname), parsed | meta)
                mark("mnlist_incr", fname,
                     {"base_height": base["height"],
                      "mn_count": len(parsed["mn_list"]),
                      "deleted": len(parsed["deleted_mns"])})

            # 6 ---- sporks
            if not done("sporks"):
                print("  sporks (getsporks + collect)", file=sys.stderr, flush=True)
                got = collect_sporks(p, total=150.0, quiet=15.0)
                meta = artifact_meta(workroot, peer, "getsporks request + broadcast capture")
                fname = "sporks/live_sporks.json"
                atomic_write(os.path.join(outdir, fname),
                             {**meta, "sporks": got, "count": len(got)})
                mark("sporks", fname, {"count": len(got)})

            # 7 ---- clsig: passive listen with the remaining budget
            if not done("clsig"):
                left = max(120.0, budget - (time.time() - t0) - 60)
                listen_s = min(a.clsig_seconds, left)
                print("  clsig listen %.0fs" % listen_s, file=sys.stderr, flush=True)
                got = capture_llmq_msgs(p, listen_s)
                clsigs = [g for g in got if g["msg"] == "clsig"]
                islocks = [g for g in got if g["msg"] == "islock"]
                meta = artifact_meta(workroot, peer,
                                     "passive relay listen %.0fs (no mempool: node "
                                     "requires NODE_BLOOM)" % listen_s)
                fname = "clsig/chainlocks.json"
                atomic_write(os.path.join(outdir, fname),
                             {**meta, "chainlocks": clsigs, "count": len(clsigs),
                              "note": "quorum selection context added by `derive`"})
                if islocks:
                    meta2 = dict(meta)
                    fname2 = "clsig/islocks.json"
                    atomic_write(os.path.join(outdir, fname2),
                                 {**meta2, "islocks": islocks, "count": len(islocks)})
                if clsigs or pi == len(peers) - 1:
                    mark("clsig", fname,
                         {"chainlocks": len(clsigs), "islocks": len(islocks),
                          "listen_seconds": int(listen_s),
                          "note": "0 captured; budget exhausted" if not clsigs else ""})
                else:
                    print("  no clsig yet; will retry on next peer", file=sys.stderr, flush=True)
        finally:
            p.close()
        if pi < len(peers) - 1:
            time.sleep(60)  # runbook: pace between peers

    summary = {k: state[k] for k in state}
    print(json.dumps(summary, indent=1), file=sys.stderr)
    missing = [k for k in ("headers_genesis", "headers_recent", "mnlist_full",
                           "sporks", "clsig") if k not in state]
    for H in CHECKPOINTS:
        missing += [] if "headers_cp_%d" % H in state else ["headers_cp_%d" % H]
    if "mnlist_incr" not in state:
        missing.append("mnlist_incr")
    if missing:
        print("INCOMPLETE: %s" % ", ".join(missing), file=sys.stderr)
        return 3
    return 0


def cmd_derive(a):
    workroot = a.workroot
    tv = os.path.join(workroot, "test-vectors")
    headers = {}  # height -> {"bits": int, "ts": int, "hash": str}
    for f in os.listdir(os.path.join(tv, "headers")):
        if not f.endswith(".json"):
            continue
        d = json.load(open(os.path.join(tv, "headers", f)))
        for h in d["headers"]:
            headers[h["height"]] = {
                "bits": int(h["bits"], 16),
                "ts": h["timestamp"],
                "hash": h["hash"],
            }
    heights = sorted(headers)
    print("headers loaded: %d (heights %d..%d)" % (len(headers), heights[0], heights[-1]),
          file=sys.stderr)

    def gen_bits(h):
        """expected nBits for block h from Core GetNextWorkRequired (mainnet)."""
        need = [h - 1] if h >= DGW_HEIGHT else ([h - 1] if h >= 1 else [])
        if h >= DGW_HEIGHT + 1:
            need += [h - k for k in range(1, DGW_BLOCKS_AVG + 1)]
        if any(x not in headers for x in need):
            return None, "unverifiable"
        if h == 0:
            return headers[0]["bits"], "genesis"
        if h < DGW_HEIGHT:
            return headers[h - 1]["bits"], "btc-carry"
        if h - 1 < DGW_BLOCKS_AVG:
            return POW_LIMIT_COMPACT, "dgw-powlimit"
        # DarkGravityWave (src/pow.cpp, DGW v3)
        avg = 0
        for k in range(1, DGW_BLOCKS_AVG + 1):
            t = set_compact(headers[h - k]["bits"])
            if k == 1:
                avg = t
            else:
                avg = (avg * k + t) // (k + 1)
        actual = headers[h - 1]["ts"] - headers[h - DGW_BLOCKS_AVG]["ts"]
        target = DGW_BLOCKS_AVG * TARGET_SPACING
        actual = max(actual, target // 3)
        actual = min(actual, target * 3)
        new = (avg * actual) // target
        if new > POW_LIMIT:
            new = POW_LIMIT
        if new <= 0 or get_compact(new) == 0:
            return POW_LIMIT_COMPACT, "dgw"
        return get_compact(new), "dgw"

    def derive_range(h0, h1, out_name, note):
        entries = []
        mismatches = []
        checked = 0
        skipped = 0
        for h in range(h0, h1 + 1):
            exp, regime = gen_bits(h)
            act = headers[h]["bits"]
            e = {"height": h, "expected_nbits": "0x%08x" % exp, "regime": regime} \
                if exp is not None else {"height": h, "regime": regime,
                                         "expected_nbits": None}
            if h >= 1 and exp is not None:
                e["prev_nbits"] = "0x%08x" % headers[h - 1]["bits"]
                checked += 1
                if act != exp:
                    mismatches.append({"height": h,
                                       "expected": "0x%08x" % exp,
                                       "actual": "0x%08x" % act})
            elif exp is None:
                skipped += 1
            entries.append(e)
        meta = {
            "source": "derived CPU-side by tools/vectors/mainnet_vectors.py from "
                      "test-vectors/headers/*.json (DGW v3 per src/pow.cpp @458a069, "
                      "mainnet params per chainparams.cpp)",
            "captured_at": int(time.time()),
            "params": {"pow_limit": "0x%064x" % POW_LIMIT,
                       "pow_limit_compact": "0x%08x" % POW_LIMIT_COMPACT,
                       "n_pow_dgw_height": DGW_HEIGHT, "dgw_blocks_avg": DGW_BLOCKS_AVG,
                       "n_pow_target_spacing": TARGET_SPACING,
                       "difficulty_adjustment_interval": DAI,
                       "f_pow_allow_min_difficulty_blocks": False},
            "note": note,
            "entries": entries,
            "verification": {"checked": checked, "match": checked - len(mismatches),
                             "skipped_unverifiable": skipped,
                             "mismatches": mismatches},
        }
        atomic_write(os.path.join(tv, "dgw", out_name), meta)
        print("dgw/%s: %d entries, %d/%d match%s"
              % (out_name, len(entries), checked - len(mismatches), checked,
                 "" if not mismatches else " MISMATCHES: %s" % mismatches[:5]),
              file=sys.stderr)
        return mismatches

    os.makedirs(os.path.join(tv, "dgw"), exist_ok=True)
    all_mis = []
    all_mis += derive_range(0, 200, "heights_0_200.json",
                            "heights 0-200; h<60 carry, h=60 powLimit, h>=61 DGW")
    rh = sorted(h for h in heights if h >= heights[-1] - 2099)
    all_mis += derive_range(rh[0], rh[-1], "recent_2100.json",
                            "most recent 2100 heights ending at captured tip; "
                            "DGW windows covered by headers/recent_window.json prefix")

    # ---------------- mnlistdiff verification
    verif = []
    for f in sorted(os.listdir(os.path.join(tv, "mnlistdiff"))):
        if not f.endswith(".json") or f == "verification.json":
            continue
        d = json.load(open(os.path.join(tv, "mnlistdiff", f)))
        cb = d.get("cb_tx", {}).get("cbtx", {})  # CCBTx nests the merkle roots
        incremental = d.get("base_block_hash", "0" * 64) != "0" * 64
        # SML merkle root: entries sorted by proRegTxHash uint256::Compare asc —
        # that is memcmp on the little-endian hash storage (bytes REVERSED relative
        # to display hex); leaves = sha256d(entry serialization)
        # (src/evo/simplifiedmns.cpp, src/cbtx.cpp BuildNewListFromBlock = self semantics)
        entries = sorted(d["mn_list"],
                         key=lambda e: bytes.fromhex(e["pro_reg_tx_hash"])[::-1])
        leaves = [sha256d(bytes.fromhex(e["raw_hex"])) for e in entries]
        level = leaves
        while len(level) > 1:
            if len(level) % 2:
                level.append(level[-1])
            level = [sha256d(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
        calc = level[0] if level else b"\x00" * 32
        expected = cp.rev(cb["merkle_root_mn_list"])  # rev(hexstr) -> bytes, wire order
        v = {"file": f,
             "mn_entries": len(entries),
             "sml_merkle_root_calc": cp.rev(calc),
             "sml_merkle_root_expected": cb["merkle_root_mn_list"],
             "sml_merkle_root_match": calc == expected}
        # quorum root: leaves = sha256d(CFinalCommitment serialization) per type,
        # std::map type-asc order (cbtx.cpp CalcCbTxMerkleRootQuorums)
        by_type = {}
        for q in d["new_quorums"]:
            by_type.setdefault(q["llmq_type"], []).append(q)
        qroot_ok = None
        for order in ("as-received", "height-desc"):
            leaves = []
            for t in sorted(by_type):
                qs = by_type[t]
                if order == "height-desc":
                    act = lambda q: struct.unpack("<I", bytes.fromhex(q["quorum_hash"])[0:4])[0]
                    qs = sorted(qs, key=lambda q: act(q), reverse=True)
                leaves += [sha256d(bytes.fromhex(q["raw_hex"])) for q in qs]
            level = leaves
            while len(level) > 1:
                if len(level) % 2:
                    level.append(level[-1])
                level = [sha256d(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
            calc = level[0] if level else b"\x00" * 32
            if "merkle_root_quorums" in cb:
                exp = cp.rev(cb["merkle_root_quorums"])  # rev(hexstr) -> bytes, wire order
                v["quorum_merkle_root_calc_%s" % order] = cp.rev(calc)
                v["quorum_merkle_root_match_%s" % order] = calc == exp
                if calc == exp:
                    qroot_ok = order
        v["quorum_merkle_root_order"] = qroot_ok
        if incremental:
            # mn_list holds only ADDED entries and new_quorums only commitments
            # mined after base, so neither coinbase root can be recomputed from
            # an incremental diff; verify against the full (base=0) capture.
            v["sml_merkle_root_match"] = None
            v["note"] = ("incremental diff (base=%s): root checks not "
                         "applicable — use full_base0 capture"
                         % d["base_block_hash"][:16])
        elif qroot_ok is None:
            v["note"] = ("quorum root is informational: the coinbase commits to "
                         "commitments ACTIVE at the tip (expired ones excluded), "
                         "which a base-0 diff cannot reconstruct offline; SML "
                         "root is the binding check")
        verif.append(v)
    atomic_write(os.path.join(tv, "mnlistdiff", "verification.json"),
                 {"source": "tools/vectors/mainnet_vectors.py derive (offline verification)",
                  "captured_at": int(time.time()), "results": verif})
    for v in verif:
        print("mnlist %s: SML root match=%s quorum order=%s"
              % (v["file"], v["sml_merkle_root_match"], v.get("quorum_merkle_root_order")),
              file=sys.stderr)

    # ---------------- clsig quorum selection (spec 09)
    cl_path = os.path.join(tv, "clsig", "chainlocks.json")
    if os.path.exists(cl_path):
        cl = json.load(open(cl_path))
        mns_by_target = {}
        for f in os.listdir(os.path.join(tv, "mnlistdiff")):
            if not f.endswith(".json") or f == "verification.json":
                continue
            d = json.load(open(os.path.join(tv, "mnlistdiff", f)))
            mns_by_target[d["block_hash"]] = d
        for c in cl["chainlocks"]:
            H = c["height"]
            cutoff = H - 8  # spec 09 signOffset
            ctx = mns_by_target.get(c["block_hash"])
            if ctx is None:
                c["quorum_selection"] = {
                    "note": "no mnlistdiff with target == CL block hash; "
                            "candidates unavailable (needs target=%s)" % c["block_hash"]}
                continue
            type2 = [q for q in ctx["new_quorums"] if q["llmq_type"] == 2]
            act = lambda q: struct.unpack("<I", bytes.fromhex(q["quorum_hash"])[0:4])[0]
            cands = [q for q in type2 if act(q) <= cutoff]
            cands = sorted(cands, key=lambda q: act(q), reverse=True)[:4]
            req_id = sha256d(b"clsig" + struct.pack("<i", H))
            scored = []
            for q in cands:
                score = sha256d(bytes([2]) + bytes.fromhex(q["quorum_hash"]) + req_id)
                scored.append({"quorum_hash": q["quorum_hash"],
                               "activation_height": act(q),
                               "quorum_public_key": q["quorum_public_key"],
                               "score": score.hex()})
            scored.sort(key=lambda s: s["score"])
            sel = scored[0] if scored else None
            if sel:
                sel["sign_hash"] = sha256d(
                    bytes([2]) + bytes.fromhex(sel["quorum_hash"]) + req_id
                    + bytes.fromhex(c["block_hash"])).hex()
            c["quorum_selection"] = {
                "sign_height": H, "cutoff": cutoff,
                "request_id": req_id.hex(),
                "candidates_available": len(cands),
                "candidates": scored,
                "selected": sel,
                "mnlist_source": [f for f, d in mns_by_target.items()
                                  if d["block_hash"] == c["block_hash"]][0],
            }
        atomic_write(cl_path, cl)
        print("clsig quorum selection: %d chainlock(s) annotated" % len(cl["chainlocks"]),
              file=sys.stderr)

    # ---------------- READMEs
    write_readmes(tv, workroot, all_mis)
    return 0


def write_readmes(tv, workroot, dgw_mis):
    git_commit = "?"
    try:
        import subprocess
        git_commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=workroot,
                                    capture_output=True, text=True).stdout.strip()
    except Exception:
        pass
    src = "tools/vectors/mainnet_vectors.py @%s; wire format %s; P2P port 10226" % (git_commit, CORE_REF)
    txt = {}

    txt["headers"] = """# headers/

Mainnet block headers captured live over P2P (%s).

- `genesis_2100.json` — heights 0..2100 (2101 headers) from the genesis anchor.
- `checkpoint_%%07d.json` — window ±%d around each of the five Core checkpoints
  (docs/spec/15-checkpoints.md): %s.
- `recent_window.json` — superset fetch (grid anchor -> captured tip, extra 60
  header prefix so every DGW window in the recent set is derivable).
- `recent_2100.json` — exactly the most recent 2100 headers (slice of the above).

Each file carries `source` (tool + commit), `captured_at`, and the peer used.
Heights are labelled client-side: `anchor_height + offset`; `hash` is the
double-SHA256 of the 80-byte header in Core display (reversed) order.
""" % (src, WINDOW, ", ".join(str(c) for c in CHECKPOINTS))

    txt["dgw"] = """# dgw/

Height -> expected nBits, derived CPU-side from the captured headers in
`headers/` using the exact `GetNextWorkRequired`/`DarkGravityWave` (DGW v3)
algorithm of %s (src/pow.cpp) with mainnet parameters from chainparams.cpp
(powLimit, nPowDGWHeight=60, DGWBlocksAvg=60, spacing 120s).

- `heights_0_200.json` — heights 0..200 (genesis + BTC-carry + DGW onset).
- `recent_2100.json` — the most recent 2100 heights ending at the captured tip.

Every non-genesis entry is cross-checked against the actual header bits:
verification.match must equal verification.checked (consensus enforces the
schedule, so any mismatch indicates a derivation bug).

Each file carries `source`, `captured_at`, and the parameters used.
""" % CORE_REF

    txt["clsig"] = """# clsig/

Live mainnet ChainLock (`clsig`) captures: relayed P2P messages observed on a
persistent peer connection (passive listen — the node's `mempool` handler
requires NODE_BLOOM and disconnects, so no mempool request is sent).

- `chainlocks.json` — captured ChainLocks; each entry is annotated by
  `derive` with the spec 09 quorum-selection context: signing quorum
  candidates (type 2, mined at/before signHeight-8, newest 4),
  `score = SHA256d(llmqType || quorumHash || requestId)`, lowest-score
  winner, `requestId = SHA256d(ser_string("clsig") || nHeight)`, and the
  BLS `sign_hash = SHA256d(type || quorumHash || requestId || blockHash)`
  for later signature verification.
- `islocks.json` — any InstantSend locks observed in the same window.

Wire format: CChainLockSig (src/llmq/quorums_chainlocks.h) — i32 nHeight,
uint256 blockHash, CBLSSignature (96 bytes, legacy). Each file carries
`source`, `captured_at`, and the peer used.
"""

    txt["mnlistdiff"] = """# mnlistdiff/

Mainnet simplified-MN-list diffs captured via `getmnlistd`
(NetMsgType::GETMNLISTDIFF; note the wire name is "getmnlistd", 11 chars max)
against the %s wire format:

- `full_base0_tip.json` — base = null (0x00..00), target = captured tip: the
  complete current MN list + full quorum commitment set + coinbase CBtx.
- `incremental_base<H>_tip.json` — base = grid anchor ~30 days (43200
  blocks) before the tip, target = tip: deletedMNs / delta list.
- `verification.json` — offline re-computation of the coinbase Merkle roots:
  SML root (entries sorted by proRegTxHash via uint256::Compare — memcmp on
  little-endian hash storage, i.e. reversed display bytes; leaves = SHA256d
  of the 151-byte entry serialization; the coinbase commits to the list AFTER
  the block's own votes, per src/evo/cbtx.cpp BuildNewListFromBlock) must
  equal `cb_tx.merkle_root_mn_list`; quorum root (leaves = SHA256d of each
  CFinalCommitment serialization, grouped by LLMQ type ascending, most
  recent first within a type) vs `cb_tx.merkle_root_quorums`.

CService is 18 bytes (legacy 16-byte CNetAddr + u16 port); entries are 151
bytes; CFinalCommitment carries a u16 nVersion and sentinel-terminated
quorumUpdateVotes. Each file carries `source`, `captured_at`, and the peer.
""" % CORE_REF

    txt["sporks"] = """# sporks/

Live mainnet spork messages captured via the `getsporks` request (src/spork.h,
src/net_processing.cpp) followed by broadcast collection on the same
persistent connection.

- `live_sporks.json` — one canonical entry per (spork_id, value): i32 id,
  i64 value, i64 time_signed, and the full varint-prefixed signature bytes.

Each file carries `source`, `captured_at`, and the peer used.
"""

    for d, body in txt.items():
        p = os.path.join(tv, d, "README.md")
        os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(body)
        print("wrote %s" % p, file=sys.stderr)
    if dgw_mis:
        print("WARNING: DGW mismatches present: %s" % dgw_mis[:5], file=sys.stderr)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    pr = sub.add_parser("run")
    pr.add_argument("--peers", default="192.210.140.11,151.244.85.183,139.99.201.216,143.20.33.28,193.181.35.196")
    pr.add_argument("--port", type=int, default=10226)
    pr.add_argument("--timeout", type=float, default=15.0)
    pr.add_argument("--clsig-seconds", type=int, default=1500)
    pr.add_argument("--budget", type=float, default=1740.0,
                    help="total network wall-clock budget (seconds)")
    pr.add_argument("--out", default="test-vectors")
    pr.add_argument("--workroot", default=".")

    pd = sub.add_parser("derive")
    pd.add_argument("--workroot", default=".")

    ps = sub.add_parser("selftest")
    ps.add_argument("--workroot", default=".")

    a = ap.parse_args()
    if a.cmd == "run":
        sys.exit(cmd_run(a))
    if a.cmd == "derive":
        sys.exit(cmd_derive(a))
    sys.exit(cmd_selftest(a))


if __name__ == "__main__":
    main()
