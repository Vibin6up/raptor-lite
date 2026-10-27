#!/usr/bin/env python3
"""p2p_capture.py — Raptoreum P2P capture client for vector generation (P0-07).

Spawns a plain TCP P2P connection to a Raptoreum node (mainnet or regtest),
performs the version/verack handshake (protocol 70220, magic "rtm."), then:

  probe      handshake only; print peer version/services/startHeight/subVer
  headers    fetch a run of block headers via getheaders from an anchor hash
  mnlistdiff request + parse getmnlistdiff (base -> target)
  gettx      fetch a raw transaction by txid via getdata
  listen     passively capture spork / clsig / islock / isdlock messages
  selftest   parse the locked mainnet mnlistdiff vectors + synthetic messages

Wire formats are pinned to Raptoreum Core develop @ 458a069
(protocol 70220): message framing (src/main.cpp), CService (src/netaddress.h,
18 bytes: 16B address + 2B port BE, NO version prefix), CAddress = 34 bytes
(CService 18 + nTime 8 + nServices 8), spork (src/spork.h), clsig
(src/llmq/chainlocks.h), isdlock = deterministic InstantSend lock (msg name
"isdlock", nVersion=1: u8 version + varvec(COutPoint) + uint256 txid +
uint256 cycleHash + 96B sig; src/llmq/quorums_instantsend.h), legacy islock
(old Dash layout), mnlistdiff + CFinalCommitment (src/evo/simplifiedmns.h,
src/llmq/quorums_commitment.h — mn entry 151 bytes, commitment nVersion u16),
transactions (src/primitives/transaction.h: int32 nVersion|(nType<<16), vin,
vout, u32 nLockTime, then vExtraPayload var-bytes iff nVersion==3 && nType!=0).
BLS keys are legacy: G1 public key 48 bytes, signature 96 bytes (src/bls/bls.h).
Hashes are displayed reversed (Core RPC style) but stored as received.

NOTE (provenance): P0-04's tools/vectors/capture_p2p.py was still uncommitted
in its worktree when this card ran, so this client was written in parallel
against the same Core source. It intentionally does NOT depend on it.
"""

import argparse
import hashlib
import json
import os
import socket
import struct
import sys
import time

MAGIC = b"rtm."  # mainnet (chainparams.cpp CMainParams)
REGTEST_MAGIC = b"\xfc\xc1\xb7\xdc"  # regtest (chainparams.cpp CRegTestParams)
PROTO_VERSION = 70220
SUBVER = "/RaptorLite-probe/1.0"
GENESIS_HASH = "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0"
MAX_HEADERS_PER_GETHEADERS = 2000


def dhash(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def rev(h):
    """reversed-hex display string <-> stored bytes (Core display order)."""
    if isinstance(h, bytes):
        return h[::-1].hex()
    return bytes.fromhex(h)[::-1]


# ---------------------------------------------------------------- primitives
def varint(n):
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xfd" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xfe" + struct.pack("<I", n)
    return b"\xff" + struct.pack("<Q", n)


def read_varint(b, off):
    x = b[off]
    if x < 0xFD:
        return x, off + 1
    if x == 0xFD:
        return struct.unpack_from("<H", b, off + 1)[0], off + 3
    if x == 0xFE:
        return struct.unpack_from("<I", b, off + 1)[0], off + 5
    return struct.unpack_from("<Q", b, off + 1)[0], off + 9


def read_varbytes(b, off):
    n, off = read_varint(b, off)
    return b[off:off + n], off + n


def read_varvec_u32(b, off):
    n, off = read_varint(b, off)
    out = [b[off + i * 32:off + (i + 1) * 32] for i in range(n)]
    return out, off + 32 * n


def caddr(ip, port):
    """18-byte CService: 16B address (IPv4-mapped) + 2B port BE (no version field)."""
    raw = socket.inet_pton(socket.AF_INET, ip)
    ip16 = b"\x00" * 10 + b"\xff\xff" + raw
    return ip16 + struct.pack(">H", port)


def caddress(ip, port, service_time=0):
    """CAddress = CService(18) + nTime(8) + nServices(8) = 34 bytes."""
    return caddr(ip, port) + struct.pack("<qQ", service_time, 0)


def caddr26(ip, port, services=0):
    """26-byte classic CAddress (nServices 8 + 16B ip + 2B port BE) as used by
    this fork's CNetMsgVersion — verified against a live node's version
    message (154-byte payload, subvar at offset 80)."""
    raw = socket.inet_pton(socket.AF_INET, ip)
    ip16 = b"\x00" * 10 + b"\xff\xff" + raw
    return struct.pack("<Q", services) + ip16 + struct.pack(">H", port)


def read_cservice(b, off):
    """18-byte CService (src/netaddress.h): 16B address + 2B port BE."""
    if off + 18 > len(b):
        raise ValueError("truncated CService at %d" % off)
    ip16 = b[off:off + 16]
    port = struct.unpack_from(">H", b, off + 16)[0]
    if ip16[:10] == b"\x00" * 10 and ip16[10:12] == b"\xff\xff":
        ip = socket.inet_ntop(socket.AF_INET, ip16[12:16])
    else:
        ip = socket.inet_ntop(socket.AF_INET6, ip16)
    return "%s:%d" % (ip, port), off + 18


def parse_header(h):
    version, prev_hash, mroot, ts, bits, nonce = struct.unpack("<i32s32sIII", h)
    return {
        "version": version,
        "prev_hash": rev(prev_hash),
        "merkle_root": rev(mroot),
        "timestamp": ts,
        "bits": "0x%08x" % bits,
        "nonce": nonce,
        "header": h.hex(),
    }


def block_hash(h):
    """Block hash = SHA256d of the 80-byte header, display order (NOT the first 32 header bytes)."""
    return rev(dhash(h))


def getheaders_payload(locator_hash):
    """getheaders = CBlockLocator (int32 nVersion + vector<uint256>) + hashStop (primitives/block.h:130)."""
    return struct.pack("<i", PROTO_VERSION) + varint(1) + rev(locator_hash) + b"\x00" * 32


def parse_headers_msg(pl):
    """headers = CompactSize count, then per entry the 80-byte header + CompactSize tx count (always 0)."""
    n, off = read_varint(pl, 0)
    out = []
    for _ in range(n):
        out.append(pl[off:off + 80])
        off += 80
        _tx_count, off = read_varint(pl, off)
    if off != len(pl):
        raise ValueError("headers message: %d trailing bytes" % (len(pl) - off))
    return out


MSG_CLSIG = 29  # protocol.h GetDataMsg


def clsig_invs(pl):
    """The 36-byte inv entries (uint32 type + uint256 hash) of type MSG_CLSIG in an inv payload."""
    n, off = read_varint(pl, 0)
    out = []
    for _ in range(n):
        entry = pl[off:off + 36]
        off += 36
        if struct.unpack_from("<I", entry, 0)[0] == MSG_CLSIG:
            out.append(entry)
    return out


# ------------------------------------------------------------------- client
class Peer:
    def __init__(self, ip, port, timeout=15.0, magic=MAGIC):
        self.ip, self.port, self.timeout = ip, int(port), timeout
        self.magic = magic
        self.s = socket.create_connection((ip, int(port)), timeout=self.timeout)
        self.buf = b""
        self.nonce = int.from_bytes(os.urandom(8), "little")

    def close(self):
        try:
            self.s.close()
        except OSError:
            pass

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.s.recv(65536)
            if not chunk:
                raise ConnectionError("peer closed connection")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def send_message(self, cmd, payload):
        data = self.magic + cmd.encode()[:12].ljust(12, b"\x00") + struct.pack("<I", len(payload))
        data += dhash(payload)[:4] + payload
        self.s.sendall(data)

    def read_message(self):
        hdr = self._read(24)
        if hdr[:4] != self.magic:
            raise ValueError("bad magic: %r" % hdr[:4])
        cmd = hdr[4:16].rstrip(b"\x00").decode()
        (length,) = struct.unpack("<I", hdr[16:20])
        checksum = hdr[20:24]
        payload = self._read(length)
        if dhash(payload)[:4] != checksum:
            raise ValueError("checksum mismatch for %s" % cmd)
        return cmd, payload

    def build_version(self, services=0, start_height=0):
        now = int(time.time())
        payload = struct.pack("<iQq", PROTO_VERSION, services, now)
        payload += caddr26("0.0.0.0", 0) + caddr26("0.0.0.0", 0)
        payload += struct.pack("<Q", self.nonce)
        payload += varint(len(SUBVER)) + SUBVER.encode()
        payload += struct.pack("<i", start_height) + b"\x01"
        return payload

    def handshake(self):
        self.send_message("version", self.build_version())
        deadline = time.time() + self.timeout
        while time.time() < deadline:
            cmd, payload = self.read_message()
            if cmd != "version":
                continue
            proto, services = struct.unpack_from("<iQ", payload, 0)
            (nTime,) = struct.unpack_from("<q", payload, 12)
            # nVersion(4) nServices(8) nTime(8), then addrMe + addrFrom are
            # each the 26-byte classic CAddress (nServices + ip16 + port),
            # then nNonce (8). This fork's CNetMsgVersion has NO client
            # version field after the nonce and no trailing hash is needed
            # for the fields we read (start_height is last useful field).
            off = 4 + 8 + 8 + 26 + 26 + 8
            n, off = read_varint(payload, off)
            subver = payload[off:off + n].decode(errors="replace")
            off += n
            (start_height,) = struct.unpack_from("<i", payload, off)
            self.peer_version = {
                "protocol_version": proto,
                "services": services,
                "time": nTime,
                "subver": subver,
                "start_height": start_height,
            }
            self.send_message("verack", b"")
            try:
                self.s.settimeout(min(5.0, max(1.0, deadline - time.time())))
                self.read_message()
            except (socket.timeout, OSError, ValueError):
                pass
            self.s.settimeout(self.timeout)
            return self.peer_version
        raise TimeoutError("no version from peer")

    def request(self, cmd, payload, expect, timeout=60.0):
        old = self.s.gettimeout()
        self.s.settimeout(timeout)
        self.send_message(cmd, payload)
        deadline = time.time() + timeout
        while time.time() < deadline:
            got, pl = self.read_message()
            if got == expect:
                self.s.settimeout(old)
                return pl
            if got == "ping":
                self.send_message("pong", pl)
        self.s.settimeout(old)
        raise TimeoutError("no %s reply within %.0fs" % (expect, timeout))


# ---------------------------------------------------------------- subcommands
def _magic(a):
    return REGTEST_MAGIC if getattr(a, "regtest", False) else MAGIC


def cmd_probe(a):
    p = Peer(a.ip, a.port, magic=_magic(a))
    try:
        info = p.handshake()
        print(json.dumps({"peer": "%s:%s" % (a.ip, a.port), **info}, indent=2))
    finally:
        p.close()


def cmd_headers(a):
    p = Peer(a.ip, a.port, magic=_magic(a))
    try:
        p.handshake()
    except Exception as e:
        print("handshake failed: %r" % e, file=sys.stderr)
        sys.exit(2)
    anchor = GENESIS_HASH if a.anchor.upper() == "GENESIS" else a.anchor
    height = a.anchor_height
    out = []
    last_hash = anchor
    while len(out) < a.count:
        want = min(a.count - len(out), MAX_HEADERS_PER_GETHEADERS)
        pl = p.request("getheaders", getheaders_payload(last_hash),
                       "headers", timeout=a.timeout)
        hdrs = parse_headers_msg(pl)[:want]  # a node returns up to 2000; keep only what was asked
        n = len(hdrs)
        if n == 0:
            print("warning: getheaders returned 0 headers; chain end or "
                  "anchor not on peer's chain", file=sys.stderr)
            break
        for i, hdr in enumerate(hdrs):
            parsed = parse_header(hdr)
            if parsed["prev_hash"] != last_hash:
                raise ValueError("header %d does not link to %s" % (height + 1 + i, last_hash))
            parsed["height"] = height + 1 + i
            parsed["hash"] = block_hash(hdr)
            out.append(parsed)
            last_hash = parsed["hash"]
        height += n
        if n < want:
            break
    if a.out:
        with open(a.out, "w") as f:
            json.dump(out, f)
    else:
        json.dump(out, sys.stdout)
    print("fetched %d headers (anchor %s @ %d)" % (len(out), anchor, a.anchor_height),
          file=sys.stderr)


def parse_ccbtx(payload):
    """CCbTx: u16 nVersion, i32 nHeight, uint256 merkleRootMNList,
    [uint256 merkleRootQuorums if nVersion >= 2] (src/evo/cbtx.h)."""
    nversion, = struct.unpack_from("<H", payload, 0)
    nh, = struct.unpack_from("<i", payload, 2)
    mn = payload[6:38]
    res = {"n_version": nversion, "n_height": nh, "merkle_root_mn_list": rev(mn)}
    if nversion >= 2:
        res["merkle_root_quorums"] = rev(payload[38:70])
    return res


def parse_tx(b):
    (n32bit,) = struct.unpack_from("<i", b, 0)
    nversion = n32bit & 0xFFFF
    ntype = (n32bit >> 16) & 0xFFFF
    off = 4
    nv, off = read_varint(b, off)
    vin = []
    for _ in range(nv):
        txid = b[off:off + 32]
        (n,) = struct.unpack_from("<I", b, off + 32)
        off += 36
        script, off = read_varbytes(b, off)
        (seq,) = struct.unpack_from("<I", b, off)
        off += 4
        vin.append({"txid": rev(txid), "n": n, "script_sig": script.hex(),
                    "sequence": seq})
    no, off = read_varint(b, off)
    vout = []
    for _ in range(no):
        (value,) = struct.unpack_from("<q", b, off)
        off += 8
        script, off = read_varbytes(b, off)
        vout.append({"value_sat": value, "script_pub_key": script.hex()})
    (locktime,) = struct.unpack_from("<I", b, off)
    off += 4
    extra = None
    if nversion == 3 and ntype != 0:
        extra, off = read_varbytes(b, off)
    res = {
        "n_version": nversion,
        "n_type": ntype,
        "vin": vin,
        "vout": vout,
        "lock_time": locktime,
        "extra_payload": extra.hex() if extra is not None else None,
    }
    if extra is not None and ntype == 5:
        res["cbtx"] = parse_ccbtx(bytes.fromhex(extra.hex()))
    return res


def tx_len(b):
    """serialized byte length of a transaction (see parse_tx)."""
    off = 4
    nv, off = read_varint(b, off)
    for _ in range(nv):
        off += 36                      # prevout (32 txid + 4 n)
        n, off = read_varint(b, off)   # scriptSig
        off += n
        off += 4                       # sequence
    no, off = read_varint(b, off)
    for _ in range(no):
        off += 8                       # value
        n, off = read_varint(b, off)   # scriptPubKey
        off += n
    off += 4                           # nLockTime
    n32bit, = struct.unpack_from("<i", b, 0)
    nversion = n32bit & 0xFFFF
    ntype = (n32bit >> 16) & 0xFFFF
    if nversion == 3 and ntype != 0:
        n, off = read_varint(b, off)   # vExtraPayload
        off += n
    return off


def parse_final_commitment(b, off):
    """CFinalCommitment (src/llmq/quorums_commitment.h) — layout verified
    byte-exact on mainnet data by tools/vectors/mainnet_vectors.py:
    u16 nVersion, u8 llmqType, uint256 quorumHash, DYNBITSET signers,
    DYNBITSET validMembers, votes [(u8 bit, u16 n)* until n==0] ONLY when
    nVersion > 1 (SERIALIZE_METHODS guard), CBLSPublicKey(48),
    uint256 quorumVvecHash, CBLSSignature(96), CBLSSignature membersSig(96).
    Verified against live regtest mnlistdiff: v1 commitment = 272 tail bytes
    with zero votes."""
    start = off
    (nversion,) = struct.unpack_from("<H", b, off)
    off += 2
    llmq_type = b[off]
    off += 1
    quorum_hash = rev(b[off:off + 32])
    off += 32

    def dynbitset():
        nonlocal off
        n, off = read_varint(b, off)
        nbytes = (n + 7) // 8
        raw = b[off:off + nbytes]
        off += nbytes
        return {"bits": n, "raw": raw.hex()}

    signers = dynbitset()
    valid_members = dynbitset()
    votes = []
    if nversion > 1:  # fork: quorumUpdateVotes serialized only for nVersion > 1
        for _ in range(100000):  # guard against malformed streams
            bit = b[off]
            (n,) = struct.unpack_from("<H", b, off + 1)
            off += 3
            if n == 0:
                break
            votes.append({"bit": bit, "votes": n})
    res = {
        "n_version": nversion,
        "llmq_type": llmq_type,
        "quorum_hash": quorum_hash,
        "signers": signers,
        "valid_members": valid_members,
        "quorum_update_votes": votes,
        "quorum_public_key": b[off:off + 48].hex(),
    }
    off += 48
    res["quorum_vvec_hash"] = rev(b[off:off + 32])
    off += 32
    res["quorum_sig"] = b[off:off + 96].hex()
    off += 96
    res["members_sig"] = b[off:off + 96].hex()
    off += 96
    return res, off, b[start:off]


def parse_mn_entry(b, off):
    """CSimplifiedMNListEntry, 151 bytes (src/evo/simplifiedmns.h):
    uint256 proRegTxHash + uint256 confirmedHash + CService(18) +
    operator public key(48) + keyIDVoting(20) + is_valid(1)."""
    if off + 151 > len(b):
        raise ValueError("truncated mn entry at %d" % off)
    raw = b[off:off + 151]
    service, _ = read_cservice(raw, 64)
    return {
        "pro_reg_tx_hash": rev(raw[0:32]),
        "confirmed_hash": rev(raw[32:64]),
        "service": service,
        "operator_public_key": raw[82:130].hex(),
        "key_id_voting": rev(raw[130:150]),
        "is_valid": bool(raw[150]),
        "raw_hex": raw.hex(),
    }, off + 151


def parse_mnlistdiff(pl):
    """CSimplifiedMNListDiff (src/evo/simplifiedmns.h):
    baseBlockHash, blockHash, CPartialMerkleTree (u32 totalTx + varvec(uint256)
    + bitmap varbytes — hashes BEFORE the bitmap, src/merkleblock.h),
    cbTx (full CTransaction), deletedMNs, mnList, deletedQuorums, newQuorums.
    Layout verified byte-exact on mainnet data by tools/vectors/mainnet_vectors.py."""
    base_hash = rev(pl[0:32])
    block_hash = rev(pl[32:64])
    off = 64
    (total_tx,) = struct.unpack_from("<I", pl, off)
    off += 4
    nhash, off = read_varint(pl, off)
    hashes = [rev(pl[off + i * 32:off + (i + 1) * 32]) for i in range(nhash)]
    off += 32 * nhash
    bitmap, off = read_varbytes(pl, off)
    cb_tx_raw = pl[off:off + tx_len(pl[off:])]
    cb_tx = parse_tx(cb_tx_raw)
    off += len(cb_tx_raw)
    ndel, off = read_varint(pl, off)
    deleted_mns = [rev(pl[off + i * 32:off + (i + 1) * 32]) for i in range(ndel)]
    off += 32 * ndel
    nmns, off = read_varint(pl, off)
    mn_list = []
    for _ in range(nmns):
        e, off = parse_mn_entry(pl, off)
        mn_list.append(e)
    nq, off = read_varint(pl, off)
    deleted_quorums = []
    for _ in range(nq):
        deleted_quorums.append([pl[off], rev(pl[off + 1:off + 33])])
        off += 33
    nq2, off = read_varint(pl, off)
    new_quorums = []
    for _ in range(nq2):
        q, off, raw = parse_final_commitment(pl, off)
        q["raw_hex"] = raw.hex()
        new_quorums.append(q)
    if off != len(pl):
        raise ValueError("mnlistdiff: %d trailing bytes" % (len(pl) - off))
    return {
        "base_block_hash": base_hash,
        "block_hash": block_hash,
        "cmpkt": {
            "total_transactions": total_tx,
            "hashes": hashes,
            "bitmap": bitmap.hex(),
        },
        "cb_tx_raw_hex": cb_tx_raw.hex(),
        "cb_tx": cb_tx,
        "deleted_mns": deleted_mns,
        "mn_list": mn_list,
        "deleted_quorums": deleted_quorums,
        "new_quorums": new_quorums,
        "consumed": off,
    }


def cmd_mnlistdiff(a):
    p = Peer(a.ip, a.port, magic=_magic(a))
    try:
        p.handshake()
        base = b"\x00" * 32 if a.base == "0" else rev(a.base)
        target = rev(a.target)
        # Wire command is "getmnlistd" (protocol.cpp NetMsgType::GETMNLISTDIFF)
        # — the full word is not what the node expects.
        pl = p.request("getmnlistd", base + target, "mnlistdiff", timeout=90.0)
        parsed = parse_mnlistdiff(pl)
        out = {
            "source": "getmnlistdiff base=%s target=%s via peer %s:%d "
                      "(Raptoreum Core develop@458a069 wire format)"
                      % (a.base, a.target, a.ip, a.port),
            "captured_at": int(time.time()),
            "raw_payload_hex": pl.hex(),
            **parsed,
        }
        if a.out:
            with open(a.out, "w") as f:
                json.dump(out, f, indent=1)
            print("wrote %s (%d bytes)" % (a.out, os.path.getsize(a.out)),
                  file=sys.stderr)
        else:
            json.dump(out, sys.stdout, indent=1)
    finally:
        p.close()


def cmd_gettx(a):
    p = Peer(a.ip, a.port, magic=_magic(a))
    try:
        p.handshake()
        inv = struct.pack("<i", 1) + rev(a.txid)
        pl = p.request("getdata", varint(1) + inv, "tx", timeout=30.0)
        out = {
            "source": "getdata txid=%s via peer %s:%d" % (a.txid, a.ip, a.port),
            "captured_at": int(time.time()),
            "txid": a.txid,
            "raw_hex": pl.hex(),
            "parsed": parse_tx(pl),
        }
        if a.out:
            with open(a.out, "w") as f:
                json.dump(out, f, indent=1)
        else:
            json.dump(out, sys.stdout, indent=1)
    finally:
        p.close()


def cmd_selftest(_a):
    """Offline parser selftest: parse every locked mnlistdiff vector that
    carries raw_payload_hex (full consumption required) + synthetic
    isdlock/clsig/spork round-trips. Exits non-zero on any failure."""
    vdir = _a.vectors_dir
    if vdir is None:
        vdir = os.path.normpath(os.path.join(
            os.path.dirname(os.path.abspath(__file__)), "..", "..", "test-vectors"))
    failures = []

    # CService round-trip (18 bytes, no version prefix)
    svc_raw = caddr("127.0.0.1", 12345)
    assert len(svc_raw) == 18, "CService must be 18 bytes, got %d" % len(svc_raw)
    svc, _ = read_cservice(svc_raw, 0)
    if svc != "127.0.0.1:12345":
        failures.append("CService round-trip: %r" % svc)
    if len(caddress("0.0.0.0", 0)) != 34:
        failures.append("CAddress must be 34 bytes")

    # synthetic isdlock: 1 input, nVersion=1
    inp = bytes.fromhex("11" * 32) + struct.pack("<I", 1)
    txid = bytes.fromhex("22" * 32)
    cycle = bytes.fromhex("33" * 32)
    sig = bytes.fromhex("ab" * 96)
    pl = b"\x01" + varint(1) + inp + txid + cycle + sig
    d = parse_isdlock(pl)
    ok = (d["n_version"] == 1 and len(d["inputs"]) == 1
          and d["inputs"][0]["out_index"] == 1
          and d["txid"] == rev(txid) and d["cycle_hash"] == rev(cycle)
          and d["signature"] == sig.hex())
    if not ok:
        failures.append("synthetic isdlock: %r" % d)

    # synthetic clsig / spork round-trips
    cpl = struct.pack("<i", 123) + bytes.fromhex("aa" * 32) + bytes(96)
    c = parse_clsig(cpl)
    if not (c["height"] == 123 and len(c["signature"]) == 192):
        failures.append("synthetic clsig: %r" % c)
    spl = struct.pack("<iqq", 17, 0, 999) + bytes(512)
    s = parse_spork(spl)
    if not (s["spork_id"] == 17 and s["time_signed"] == 999):
        failures.append("synthetic spork: %r" % s)

    # locked mainnet mnlistdiff vectors: full-consumption parse
    mn_dir = os.path.join(vdir, "mnlistdiff")
    checked = 0
    if os.path.isdir(mn_dir):
        for f in sorted(os.listdir(mn_dir)):
            if not f.endswith(".json") or f == "verification.json":
                continue
            d = json.load(open(os.path.join(mn_dir, f)))
            if "raw_payload_hex" not in d:
                continue
            pl = bytes.fromhex(d["raw_payload_hex"])
            try:
                parsed = parse_mnlistdiff(pl)
            except Exception as e:
                failures.append("%s: parse failed: %r" % (f, e))
                continue
            if parsed["consumed"] != len(pl):
                failures.append("%s: consumed %d != %d"
                                % (f, parsed["consumed"], len(pl)))
            checked += 1
            print("selftest mnlistdiff %s: consumed=%d/%d mn=%d quorums=%d OK"
                  % (f, parsed["consumed"], len(pl),
                     len(parsed["mn_list"]), len(parsed["new_quorums"])),
                  file=sys.stderr)

    if failures:
        for m in failures:
            print("SELFTEST FAIL: %s" % m, file=sys.stderr)
        sys.exit(1)
    print("selftest OK (%d mnlistdiff vector(s) parsed, synthetic round-trips pass)"
          % checked, file=sys.stderr)


def parse_spork(pl):
    """CSporkMessage (src/spork.h): i32 nSporkID, i64 nValue, i64 nTimeSigned,
    vchSig (raw bytes to end of message)."""
    (nid,) = struct.unpack_from("<i", pl, 0)
    (nvalue,) = struct.unpack_from("<q", pl, 4)
    (ntime,) = struct.unpack_from("<q", pl, 12)
    return {"spork_id": nid, "value": nvalue, "time_signed": ntime,
            "signature": pl[20:].hex()}


def parse_clsig(pl):
    """CChainLockSig (src/llmq/chainlocks.h): i32 nHeight, uint256 blockHash,
    CBLSSignature sig (96 bytes legacy)."""
    (height,) = struct.unpack_from("<i", pl, 0)
    return {"height": height, "block_hash": rev(pl[4:36]),
            "signature": pl[36:36 + 96].hex()}


def parse_islock(pl):
    """Legacy islock (old Dash layout, not emitted by this fork at protocol
    70220): uint256 txid, LLMQType llmqType, uint256 quorumHash,
    CBLSSignature sig (96 bytes)."""
    return {"txid": rev(pl[0:32]), "llmq_type": pl[32],
            "quorum_hash": rev(pl[33:65]), "signature": pl[65:65 + 96].hex()}


def parse_isdlock(pl):
    """Deterministic InstantSend lock, msg name "isdlock" (protocol 70220,
    nVersion=1; src/llmq/quorums_instantsend.h):
    u8 nVersion + varvec(COutPoint inputs) + uint256 txid + uint256 cycleHash
    + CBLSLazySignature (96 raw bytes, src/bls/bls.h BLS_CURVE_SIG_SIZE)."""
    nversion = pl[0]
    if nversion != 1:
        raise ValueError("unsupported isdlock nVersion %d" % nversion)
    off = 1
    n, off = read_varint(pl, off)
    inputs = []
    for _ in range(n):
        inputs.append({"txid": rev(pl[off:off + 32]), "out_index":
                       struct.unpack_from("<I", pl, off + 32)[0]})
        off += 36
    txid = rev(pl[off:off + 32])
    off += 32
    cycle_hash = rev(pl[off:off + 32])
    off += 32
    sig = pl[off:off + 96]
    off += 96
    if off != len(pl):
        raise ValueError("isdlock: %d trailing bytes" % (len(pl) - off))
    return {"n_version": nversion, "inputs": inputs, "txid": txid,
            "cycle_hash": cycle_hash, "signature": sig.hex()}


PARSERS = {"spork": parse_spork, "clsig": parse_clsig,
           "islock": parse_islock, "isdlock": parse_isdlock}

# src/protocol.h GetDataMsg (ISDLOCK is the deterministic lock type)
MSG_ISDLOCK = 31


def parse_inv(pl):
    """inv entries: varint count + (u32 LE type + 32-byte hash each)."""
    n, off = read_varint(pl, 0)
    out = []
    for _ in range(n):
        t = struct.unpack_from("<I", pl, off)[0]
        out.append((t, pl[off + 4:off + 36]))
        off += 36
    return out


def build_getdata(entries):
    pl = varint(len(entries))
    for t, h in entries:
        pl += struct.pack("<I", t) + h
    return pl


def cmd_listen(a):
    p = Peer(a.ip, a.port, magic=_magic(a))
    expect = set(x for x in a.expect.split(",") if x)
    lines = []
    got = {}
    try:
        p.handshake()
    except Exception as e:
        print("handshake failed: %r" % e, file=sys.stderr)
        sys.exit(2)
    p.s.settimeout(10.0)
    deadline = time.time() + a.seconds
    last_hb = time.time()
    while time.time() < deadline:
        try:
            cmd, pl = p.read_message()
        except socket.timeout:
            if time.time() - last_hb >= 60:
                print("heartbeat %s: %s" % (time.strftime("%H:%M:%S"), got),
                      file=sys.stderr, flush=True)
                last_hb = time.time()
            continue
        except (ConnectionError, OSError) as e:
            print("connection lost: %r" % e, file=sys.stderr)
            break
        if cmd == "ping":
            p.send_message("pong", pl)
            continue
        if cmd not in expect:
            continue
        rec = {"msg": cmd, "captured_at": int(time.time()), "payload_hex": pl.hex()}
        try:
            rec.update(PARSERS[cmd](pl))
        except Exception as e:
            rec["parse_error"] = repr(e)
        lines.append(rec)
        got[cmd] = got.get(cmd, 0) + 1
        line = json.dumps(rec)
        if a.out:
            with open(a.out, "a") as f:
                f.write(line + "\n")
            print(line, file=sys.stderr, flush=True)
        else:
            print(line, flush=True)
    print("listen done: %s" % got, file=sys.stderr)
    if a.summary_out:
        with open(a.summary_out, "w") as f:
            json.dump({"peer": "%s:%d" % (a.ip, a.port), "seconds": a.seconds,
                       "counts": got, "events": lines}, f, indent=1)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    def add_peer(p, timeout=15.0):
        p.add_argument("ip")
        p.add_argument("port", type=int)
        p.add_argument("--timeout", type=float, default=timeout)
        p.add_argument("--regtest", action="store_true",
                       help="use the regtest wire magic (fc c1 b7 dc) instead "
                            "of mainnet (rtm.)")

    pp = sub.add_parser("probe"); add_peer(pp); pp.set_defaults(fn=cmd_probe)

    ph = sub.add_parser("headers"); add_peer(ph, timeout=30.0)
    ph.add_argument("anchor", help="anchor block hash (display order) or GENESIS")
    ph.add_argument("--anchor-height", type=int, default=0)
    ph.add_argument("--count", type=int, default=2100)
    ph.add_argument("--out")
    ph.set_defaults(fn=cmd_headers)

    pm = sub.add_parser("mnlistdiff"); add_peer(pm, timeout=90.0)
    pm.add_argument("base", help="base block hash or 0")
    pm.add_argument("target", help="target block hash (display order)")
    pm.add_argument("--out")
    pm.set_defaults(fn=cmd_mnlistdiff)

    pt = sub.add_parser("gettx"); add_peer(pt)
    pt.add_argument("txid")
    pt.add_argument("--out")
    pt.set_defaults(fn=cmd_gettx)

    pl = sub.add_parser("listen"); add_peer(pl, timeout=30.0)
    pl.add_argument("seconds", type=int)
    pl.add_argument("--expect", default="spork,clsig,islock,isdlock")
    pl.add_argument("--out")
    pl.add_argument("--summary-out")
    pl.set_defaults(fn=cmd_listen)

    ps = sub.add_parser("selftest")
    ps.add_argument("--vectors-dir", default=None,
                    help="test-vectors dir (default: ../../test-vectors)")
    ps.set_defaults(fn=cmd_selftest)

    a = ap.parse_args()
    a.fn(a)


if __name__ == "__main__":
    main()
