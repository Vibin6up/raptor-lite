#!/usr/bin/env python3
"""P0-04: capture a live Raptoreum mainnet ChainLock (clsig) over raw P2P.

Flow (all against one reachable full node discovered live):
  1. Peer discovery: DNS A records of lbdn.raptoreum.com + the
     `getpeerlist` protocol on the IP-based seeds (51.89.21.112, lbdn.raptoreum.com,
     TCP port 10226).
  2. For each candidate: P2P version handshake (magic "rtm.", PROTOCOL_VERSION
     70220). Our version advertises NODE_NETWORK|NODE_BLOOM so the node does not
     ban us for the mempool request below.
  3. CLSIG capture WITHOUT walking ~1.6M headers: send a `mempool` request. Core
     (net_processing.cpp, NetMsgType::MEMPOOL handler) replies with invs for the
     mempool txs AND, unconditionally, one CInv(MSG_CLSIG=29, SerializeHash(clsig))
     for its best chainlock. On seeing that inv we reply
     getdata(MSG_CLSIG, hash) and Core serves the `clsig` message
     (CChainLockSig { nHeight i32, blockHash 32, sig 96 } = 132 bytes) because
     GetChainLockByHash() matches the peer's current bestChainLock. Fallback:
     we also accept spontaneous CLSIG invs (Core RelayInv()s a newly confirmed
     chainlock, roughly every new block).
  4. getmnlistd(base=0x00..0, target=the clsig's blockHash): the node replies
     `mnlistdiff` (CSimplifiedMNListDiff). Parse it and keep every
     CFinalCommitment with llmqType == 2 (llmq_20_60, the ChainLock quorum type).
  5. Save raw bytes + JSON metadata under tools/vectors/clsig/.

Outputs (tools/vectors/clsig/):
  clsig.bin        132 raw bytes of the captured CChainLockSig
  quorums.json     {"llmq_type": 2, "entries": [{quorum_hash, activation_height,
                    public_key}, ...]}  (hex strings; activation_height = LE u32 of
                    the first 4 bytes of quorum_hash, i.e. the mining block height)
  quorums.bin      packed form for Rust tests: u32le count, then per entry
                    u32le activation_height + 32B quorum_hash + 48B public_key
  provenance.json  peer, timestamps, heights, block hash, sha256 of saved files
  README.md        human-readable provenance

Protocol references (Raptor3um/raptoreum develop@458a069; identical on master
900794ea9 for these files): src/chainparams.cpp (magic "rtm.", port 10226),
src/protocol.h (service flags: NODE_NETWORK=1, NODE_BLOOM=1<<2),
src/protocol.cpp (message names mempool/getdata/inv/clsig/getmnlistd/mnlistdiff,
MSG_CLSIG=29), src/net_processing.cpp (MEMPOOL handler pushes the best-chainlock
inv; ProcessNewChainLock RelayInv on confirm), src/llmq/quorums_chainlocks.cpp
(CChainLockSig wire + CLSIG_REQUESTID_PREFIX "clsig"), src/evo/simplifiedmns.h
(CSimplifiedMNListDiff / CSimplifiedMNListEntry wire), src/llmq/quorums_commitment.h
(CFinalCommitment v2 wire incl. quorumVvecHash/quorumSig/membersSig tail we skip),
src/merkleblock.h (CPartialMerkleTree), src/primitives/transaction.h (CTransaction).
"""
import hashlib
import json
import os
import socket
import struct
import sys
import time

MAGIC = b"rtm."
PROTOCOL_VERSION = 70220
LLMQS_PROTO_VERSION = 70214
PORT = 10226
GENESIS_HASH = bytes.fromhex(
    "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0"
)[::-1]  # internal (reversed) form used on the wire
CLSIG_REQUESTID_PREFIX = b"clsig"
MSG_CLSIG = 29
MSG_BLOCK = 1
MSG_TX = 2
NODE_NETWORK = 1
NODE_BLOOM = 1 << 2
SEED_HOSTS = ["lbdn.raptoreum.com"]
SEED_IPS = ["51.89.21.112"]
USER_AGENT = b"/RaptorLite-P0-04:0.0/"

# Timebox (network waits are hard-capped; see card orchestrator note).
CONNECT_TIMEOUT_S = 6
HANDSHAKE_TIMEOUT_S = 30
CLSIG_BUDGET_S = 240         # per peer: covers mempool-inv + getdata, or a couple of new-block relays
MNLIST_TIMEOUT_S = 120
MAX_PEERS = 30


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def varint(n):
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xfd" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xfe" + struct.pack("<I", n)
    return b"\xff" + struct.pack("<Q", n)


def read_varint(buf, off):
    b0 = buf[off]
    off += 1
    if b0 < 0xFD:
        return b0, off
    if b0 == 0xFD:
        return struct.unpack_from("<H", buf, off)[0], off + 2
    if b0 == 0xFE:
        return struct.unpack_from("<I", buf, off)[0], off + 4
    return struct.unpack_from("<Q", buf, off)[0], off + 8


def frame(cmd, payload):
    out = MAGIC + cmd.lower().ljust(12, b"\x00")
    out += struct.pack("<I", len(payload))
    out += sha256d(payload)[:4]
    out += payload
    return out


class Reader:
    """Assembles P2P frames from a socket."""

    def __init__(self, sock, timeout=10.0):
        self.sock = sock
        self.buf = b""
        self.timeout = timeout

    def _fill(self, want):
        while len(self.buf) < want:
            self.sock.settimeout(self.timeout)
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("peer closed connection")
            self.buf += chunk

    def read(self, n):
        while len(self.buf) < n:
            self._fill(n)
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def read_frame(self):
        # Frame = magic(4) + command(12, NUL-padded) + length(4) + checksum(4) = 24B
        # header, then `length` payload bytes. The checksum is part of the 24-byte
        # header (we skip validation; Core validates ours and we validate nothing
        # of theirs beyond framing sanity in handshake()).
        head = self.read(4 + 12 + 4 + 4)
        if head[:4] != MAGIC:
            raise ConnectionError("bad magic %r" % head[:4])
        cmd = head[4:16].rstrip(b"\x00").decode()
        (length,) = struct.unpack("<I", head[16:20])
        payload = self.read(length)
        return cmd, payload


def _ip16(ip):
    """IPv4 -> 16-byte CNetAddr (IPv4-mapped prefix)."""
    return b"\x00" * 10 + b"\xff\xff" + bytes(int(p) for p in ip.split("."))


def _caddr(services, ip, port=0):
    """CAddress on the wire = uint64 nServices + CNetAddr(16) + uint16 port = 26B.

    NOTE: CAddress only serializes its uint32 nTime when the message's protocol
    version >= CADDR_TIME_VERSION (31402, version.h:36). Version frames are made
    with CNetMsgMaker(INIT_PROTO_VERSION) and INIT_PROTO_VERSION = 209 (version.h:17)
    < 31402, so nTime is NOT present on the wire. Adding it desyncs the peer's
    parser -> REJECT malformed. (Verified against a real v2.0.4.1 version frame
    captured via tools/vectors oracle: 143B payload = 4+8+8+26+26+8+1+24+4+1+32+1.)
    """
    return struct.pack("<Q", services) + _ip16(ip) + struct.pack("<H", port)


def build_version():
    # Wire order (net_processing.cpp PushNodeVersion ~line 497):
    # nVersion u32, nServices u64, nTime i64, addrYou (26B), addrMe (26B),
    # nonce u64, varstr strSubVersion, startHeight i32, fRelay bool,
    # mnauthChallenge uint256, fOtherSmartnode bool.
    # addrYou mirrors the proven frame: all zeros (proxy-style connection).
    p = struct.pack("<IQ", PROTOCOL_VERSION, NODE_NETWORK | NODE_BLOOM)
    p += struct.pack("<q", int(time.time()))
    p += _caddr(0, "0.0.0.0", 0)  # addrYou (peer) — zeroed
    own = own_ip()
    p += _caddr(NODE_NETWORK | NODE_BLOOM, own if own else "0.0.0.0", 0)  # addrMe (self)
    p += struct.pack("<Q", int(time.time() * 1e6))  # nonce
    p += varint(len(USER_AGENT)) + USER_AGENT
    p += struct.pack("<i", 0)  # startHeight
    p += b"\x01"  # relay
    p += b"\x00" * 32  # mnauthChallenge (uint256 — must be present)
    p += b"\x00"  # fOtherSmartnode — 0 for a normal node
    return p


def parse_peer_version(payload):
    """(nVersion, startHeight, user_agent).

    Layout: nVersion(4) nServices(8) nTime(8) addrYou(26) addrFrom(26)
    nonce(8) varstr strSubVer, then startHeight(4) relay(1) mnauthChallenge(32)
    fOtherSmartnode(1).
    """
    (nVersion,) = struct.unpack_from("<I", payload, 0)
    off = 4 + 8 + 8 + 26 + 26 + 8
    ua_len, off = read_varint(payload, off)
    ua = payload[off : off + ua_len].decode(errors="replace")
    off += ua_len
    startHeight = struct.unpack_from("<i", payload, off)[0] if len(payload) >= off + 4 else -1
    return nVersion, startHeight, ua


def getpeerlist(host):
    """Ask a seed (TCP:10226) for its peer list via the getpeerlist protocol."""
    try:
        s = socket.create_connection((host, PORT), timeout=CONNECT_TIMEOUT_S)
    except OSError as e:
        print(f"getpeerlist {host}: connect failed ({e})", flush=True)
        return []
    try:
        s.sendall(b"getpeerlist")
        data = b""
        s.settimeout(12)
        while b"\x3f\x3f\x3f\x3f" not in data:
            chunk = s.recv(4096)
            if not chunk:
                break
            data += chunk
        lines = data.split(b"\x3f\x3f\x3f\x3f")[0].split(b",")
        out = []
        for line in lines:
            line = line.strip()
            if not line:
                continue
            host_part = line.rsplit(b":", 1)[0].decode(errors="replace")
            out.append(host_part)
        return out
    except OSError as e:
        print(f"getpeerlist {host}: failed ({e})", flush=True)
        return []
    finally:
        s.close()


def resolve_dns(host):
    try:
        infos = socket.getaddrinfo(host, PORT, type=socket.SOCK_STREAM)
        return sorted({info[4][0] for info in infos})
    except OSError as e:
        print(f"resolve {host}: failed ({e})", flush=True)
        return []


def own_ip():
    try:
        s = socket.create_connection(("api.ipify.org", 80), timeout=5)
        req = b"GET / HTTP/1.1\r\nHost: api.ipify.org\r\nConnection: close\r\n\r\n"
        s.sendall(req)
        data = b""
        while True:
            c = s.recv(4096)
            if not c:
                break
            data += c
        s.close()
        return data.split(b"\n")[-2].strip().decode()
    except Exception:
        return None


def is_excluded(ip, own):
    if ip.startswith(("10.", "192.168.", "169.254.", "127.", "172.16", "172.17", "172.18", "172.19", "172.2", "172.3")):
        return True
    if own and ip == own:
        return True
    return False


def handshake(sock):
    """Send version, wait for version+verack. Returns (reader, peer_info)."""
    sock.sendall(frame(b"version", build_version()))
    reader = Reader(sock, timeout=HANDSHAKE_TIMEOUT_S)
    seen = set()
    info = {}
    deadline = time.time() + HANDSHAKE_TIMEOUT_S
    while len(seen) < 2 and time.time() < deadline:
        try:
            cmd, payload = reader.read_frame()
        except (socket.timeout, OSError) as e:
            raise ConnectionError(f"handshake timed out: {e}")
        if cmd == "version" and payload:
            nVersion, startHeight, ua = parse_peer_version(payload)
            print(f"  peer nVersion={nVersion} startHeight={startHeight} ua={ua!r}", flush=True)
            # Frame sanity: a Raptoreum version frame must parse to a plausible
            # protocol version and subver. If not, the stream is desynced —
            # abort this peer (dump head hex for diagnosis) instead of trusting it.
            if not (60000 <= nVersion <= 71000 and "Raptoreum" in ua):
                raise ConnectionError(
                    f"implausible version frame (nVersion={nVersion} ua={ua!r}); "
                    f"head hex: {payload[:24].hex()}"
                )
            info = {"nVersion": nVersion, "startHeight": startHeight, "ua": ua}
            seen.add(cmd)
            # Complete the handshake OUR side. Core sets fSuccessfullyConnected
            # only when it receives our VERACK (net_processing.cpp:2629); until
            # then InactivityCheck (net.cpp:1343) disconnects us m_peer_connect_timeout
            # (60s) after connecting with "version handshake timeout" — this is
            # why earlier captures died at exactly +61s on every peer.
            reader.sock.sendall(frame(b"verack", b""))
        elif cmd == "verack":
            seen.add(cmd)
        elif cmd == "reject":
            reason = payload[:12].decode(errors="replace")
            extra = payload[13:].decode(errors="replace") if len(payload) > 13 else ""
            raise ConnectionError(f"peer rejected {reason}: {extra}")
        elif cmd == "ping":
            reader.sock.sendall(frame(b"pong", struct.pack("<Q", 0)))
    if len(seen) < 2:
        raise ConnectionError("handshake incomplete")
    return reader, info


def send_getdata(reader, invs):
    payload = varint(len(invs))
    for t, h in invs:
        payload += struct.pack("<I", t) + h
    reader.sock.sendall(frame(b"getdata", payload))


def parse_inv_entries(payload):
    n, off = read_varint(payload, 0)
    out = []
    for _ in range(n):
        if off + 36 > len(payload):
            break
        (t,) = struct.unpack_from("<I", payload, off)
        h = payload[off + 4 : off + 36]
        off += 36
        out.append((t, h))
    return out


def get_clsig(reader, budget_s=CLSIG_BUDGET_S):
    """Request a `mempool` frame, then wait for the best-chainlock CLSIG inv and
    fetch it via getdata. Also accepts spontaneous CLSIG invs (RelayInv on a new
    confirmed chainlock). Returns (clsig_payload, how) or (None, reason).

    The node disconnects idle peers after ~60s (no pings were observed within
    that window on v2.0.4.1), so we send a keepalive ping every 30s. A hard
    socket error (peer closed) ends the attempt on THIS peer immediately —
    re-reading a closed socket would only spin; the caller moves to the next
    peer, which gets a fresh connection.
    """
    reader.sock.sendall(frame(b"mempool", b""))
    reader.timeout = 20
    deadline = time.time() + budget_s
    last_ping = time.time()
    tx_inv_count = 0
    getdata_sent = False
    while time.time() < deadline:
        # Keepalive FIRST: on an idle socket read_frame() raises socket.timeout
        # and continues, so a ping placed after a successful read would never
        # fire while the peer is silent (and the node drops idle peers ~60s).
        if time.time() - last_ping >= 30:
            try:
                reader.sock.sendall(frame(b"ping", struct.pack("<Q", 0)))
            except OSError as e:
                print(f"  ping failed (peer gone): {e}", flush=True)
                return None, f"peer closed on ping: {e}"
            last_ping = time.time()
        try:
            cmd, payload = reader.read_frame()
        except socket.timeout:
            continue
        except (ConnectionError, OSError) as e:
            print(f"  peer gone while waiting for clsig (+{time.time() - (deadline - budget_s):.0f}s): {e}", flush=True)
            return None, f"peer closed: {e}"
        if cmd == "inv":
            for t, h in parse_inv_entries(payload):
                if t == MSG_CLSIG and not getdata_sent:
                    print(f"  CLSIG inv from mempool/relay: {h.hex()[:16]}...", flush=True)
                    send_getdata(reader, [(MSG_CLSIG, h)])
                    getdata_sent = True
                elif t == MSG_TX:
                    tx_inv_count += 1
        elif cmd == "clsig":
            (height,) = struct.unpack_from("<i", payload, 0)
            bh = payload[4:36]
            print(f"  CLSIG msg: height={height} blockHash={bh.hex()}", flush=True)
            return payload, ("mempool-inv" if getdata_sent else "spontaneous")
        elif cmd == "ping":
            reader.sock.sendall(frame(b"pong", struct.pack("<Q", 0)))
        elif cmd == "headers":
            pass
        else:
            print(f"  (ignoring {cmd} {len(payload)}B)", flush=True)
        if tx_inv_count and tx_inv_count % 5000 == 0:
            print(f"  ...{tx_inv_count} tx invs so far", flush=True)
    return None, f"no clsig within {budget_s}s (saw {tx_inv_count} tx invs)"


def send_getmnlistd(reader, target_block_hash=b"\x00" * 32):
    # BuildSimplifiedMNListDiff (evo/simplifiedmns.cpp) requires a non-null
    # target block hash: LookupBlockIndex(null) fails and the node Misbehaving()s
    # instead of replying. Pass the block the captured clsig locks so the quorum
    # set (4 most recent commitments until that block) matches the selection
    # semantics for the clsig's height exactly.
    reader.sock.sendall(frame(b"getmnlistd", bytes(32) + target_block_hash))


def parse_cbtx(buf, off):
    (version,) = struct.unpack_from("<i", buf, off)
    off += 4
    n, off = read_varint(buf, off)
    for _ in range(n):
        off += 32 + 4  # prevout
        sl, off = read_varint(buf, off)
        off += sl
        off += 4  # nSequence
    n, off = read_varint(buf, off)
    for _ in range(n):
        off += 8
        sl, off = read_varint(buf, off)
        off += sl
    off += 4  # nLockTime
    return off


def parse_pmt(buf, off):
    n, off = read_varint(buf, off)
    nbytes, off = read_varint(buf, off)
    off += nbytes
    nh, off = read_varint(buf, off)
    off += nh * 32
    return off


def parse_dynbitset(buf, off):
    nbytes, off = read_varint(buf, off)
    data = buf[off : off + nbytes]
    return data, off + nbytes


def parse_final_commitment(buf, off):
    (nVersion,) = struct.unpack_from("<H", buf, off)
    off += 2
    (llmqType,) = struct.unpack_from("<B", buf, off)
    off += 1
    quorumHash = buf[off : off + 32]
    off += 32
    signers, off = parse_dynbitset(buf, off)
    validMembers, off = parse_dynbitset(buf, off)
    # CQuorumUpdateVoteVec: sequence of (bit u8, votes u16), terminated by (0, 0)
    while True:
        bit = buf[off]
        votes = struct.unpack_from("<H", buf, off + 1)[0]
        off += 3
        if bit == 0 and votes == 0:
            break
    quorumPublicKey = buf[off : off + 48]
    off += 48
    # (remaining commitment fields — quorumVvecHash/quorumSig/membersSig — skipped;
    # the caller advances through the varint-counted newQuorums sequence)
    return {
        "nVersion": nVersion,
        "llmq_type": llmqType,
        "quorum_hash": quorumHash.hex(),
        "signers_bytes": len(signers),
        "public_key": quorumPublicKey.hex(),
    }, off


def parse_mnlistdiff(payload):
    off = 0
    base = payload[off : off + 32]
    off += 32
    block = payload[off : off + 32]
    off += 32
    off = parse_pmt(payload, off)
    off = parse_cbtx(payload, off)
    ndel, off = read_varint(payload, off)
    off += ndel * 32
    nentries, off = read_varint(payload, off)
    mn_count = nentries
    for _ in range(nentries):
        off += 32 + 32  # proRegTxHash + confirmedHash
        off += 4 + 16 + 2  # CService: CNetAddr(nVersion u32, ip16) + port u16
        plen, off = read_varint(payload, off)  # CBLSLazyPublicKey: varint len
        if plen > 0:
            off += plen
        off += 20 + 1  # keyIDVoting + isValid
    ndq, off = read_varint(payload, off)
    for _ in range(ndq):
        off += 1 + 32
    nq, off = read_varint(payload, off)
    commitments = []
    for _ in range(nq):
        c, off = parse_final_commitment(payload, off)
        commitments.append(c)
    return {
        "base_block_hash": base.hex(),
        "block_hash": block.hex(),
        "mn_entries": mn_count,
        "deleted_quorums": ndq,
        "new_quorums": nq,
        "commitments": commitments,
    }


def close_quietly(sock):
    try:
        sock.close()
    except OSError:
        pass


def main():
    outdir = os.path.join(os.path.dirname(__file__), "clsig")
    os.makedirs(outdir, exist_ok=True)

    t0 = time.time()
    own = own_ip()
    print(f"own ip: {own}", flush=True)

    # Optional peer list (one `ip` or `ip:port` per line), e.g. extracted from a
    # node's peers.dat, or "127.0.0.1:<port>" to capture from a local full node.
    extra_peers = []
    if len(sys.argv) > 1 and sys.argv[1] != "--":
        try:
            with open(sys.argv[1]) as f:
                for line in f:
                    line = line.strip()
                    if line and line[0].isdigit():
                        entry = line.split()[0]
                        if ":" in entry:
                            host, _, port_s = entry.rpartition(":")
                            extra_peers.append((host, int(port_s)))
                        else:
                            extra_peers.append((entry, None))
        except OSError as e:
            print(f"peer file {sys.argv[1]} unreadable: {e}", flush=True)

    # (host, port, explicit_port): an explicit port means the caller named this
    # endpoint deliberately (e.g. a local node), so private ranges are not skipped.
    candidates = [
        (ip, port if port is not None else PORT, port is not None)
        for ip, port in extra_peers
    ]
    for h in SEED_HOSTS:
        for ip in resolve_dns(h):
            if (ip, PORT) not in candidates:
                candidates.append((ip, PORT, False))
        for ip in getpeerlist(h):
            if (ip, PORT) not in candidates:
                candidates.append((ip, PORT, False))
    for ip in SEED_IPS:
        for peer in getpeerlist(ip):
            if (peer, PORT) not in candidates:
                candidates.append((peer, PORT, False))
    candidates = [c for c in candidates if c[2] or not is_excluded(c[0], own)]
    print(f"candidate peers: {len(candidates)}", flush=True)
    if not candidates:
        print("FAIL: no candidate peers", flush=True)
        sys.exit(1)

    clsig = None
    method = None
    good_peer = None
    good_port = None
    peer_info = {}
    diff_payload = None

    for ip, port, _explicit in candidates[:MAX_PEERS]:
        print(f"trying {ip}:{port} (t+{time.time() - t0:.0f}s)...", flush=True)
        sock = None
        try:
            sock = socket.create_connection((ip, port), timeout=CONNECT_TIMEOUT_S)
            reader, info = handshake(sock)
            peer_info = info
            clsig, method = get_clsig(reader)
            if clsig is None:
                print(f"  {method}", flush=True)
                close_quietly(sock)
                sock = None
                continue
            print(f"captured clsig from {ip}:{port} via {method}", flush=True)
            good_peer = ip
            good_port = port
            # Simplified MN list: base=0 -> full list; target = the block the
            # captured clsig locks (a null target is rejected by the node).
            send_getmnlistd(reader, clsig[4:36])
            reader.timeout = 30
            deadline = time.time() + MNLIST_TIMEOUT_S
            while time.time() < deadline:
                try:
                    cmd, payload = reader.read_frame()
                except (ConnectionError, socket.timeout, OSError) as e:
                    print(f"  read error waiting for mnlistdiff: {e}", flush=True)
                    continue
                if cmd == "mnlistdiff":
                    diff_payload = payload
                    break
                if cmd == "ping":
                    reader.sock.sendall(frame(b"pong", struct.pack("<Q", 0)))
            if diff_payload is None:
                print(f"  no mnlistdiff from {ip}; trying next peer", flush=True)
                clsig = None
                close_quietly(sock)
                sock = None
                continue
            close_quietly(sock)
            sock = None
            break
        except Exception as e:
            print(f"  {ip} failed: {e!r}", flush=True)
            if sock:
                close_quietly(sock)
            continue

    if clsig is None or diff_payload is None:
        print(f"FAIL: no usable peer within {time.time() - t0:.0f}s (budget)", flush=True)
        sys.exit(1)

    (clsig_height,) = struct.unpack_from("<i", clsig, 0)
    clsig_block_hash = clsig[4:36]
    clsig_sig = clsig[36:132]
    print(
        f"captured clsig: height={clsig_height} blockHash={clsig_block_hash.hex()} sig16={clsig_sig[:16].hex()}",
        flush=True,
    )

    clsig_path = os.path.join(outdir, "clsig.bin")
    with open(clsig_path, "wb") as f:
        f.write(clsig)

    print(f"mnlistdiff: {len(diff_payload)} bytes", flush=True)
    raw_path = os.path.join(outdir, "mnlistdiff.raw")
    with open(raw_path, "wb") as f:
        f.write(diff_payload)
    try:
        diff = parse_mnlistdiff(diff_payload)
    except Exception as e:
        print(f"  mnlistdiff parse failed ({e!r}); raw saved at {raw_path}", flush=True)
        sys.exit(3)
    type2 = [c for c in diff["commitments"] if c["llmq_type"] == 2]
    print(f"commitments: {diff['new_quorums']} total, {len(type2)} llmq_20_60, {diff['mn_entries']} MNs", flush=True)
    mn_list_height = struct.unpack("<I", bytes.fromhex(diff["block_hash"])[0:4])[0]
    print(f"mnlist block height: {mn_list_height}", flush=True)

    clsig_path = os.path.join(outdir, "clsig.bin")
    quorums_path = os.path.join(outdir, "quorums.json")
    quorum_entries = []
    for c in type2:
        qh = bytes.fromhex(c["quorum_hash"])
        activation_height = struct.unpack("<I", qh[0:4])[0]
        quorum_entries.append(
            {
                "quorum_hash": c["quorum_hash"],
                "activation_height": activation_height,
                "public_key": c["public_key"],
            }
        )
    quorum_entries.sort(key=lambda e: e["activation_height"])
    with open(quorums_path, "w") as f:
        json.dump(
            {"llmq_type": 2, "count": len(quorum_entries), "entries": quorum_entries},
            f,
            indent=1,
        )
    provenance = {
        "peer": f"{good_peer}:{good_port}",
        "peer_user_agent": peer_info.get("ua"),
        "peer_start_height": peer_info.get("startHeight"),
        "peer_protocol_version": peer_info.get("nVersion"),
        "capture_method": (method or "unknown") + ": mempool request -> best-chainlock CLSIG inv -> getdata(MSG_CLSIG)",
        "captured_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "clsig_height": clsig_height,
        "clsig_block_hash": clsig_block_hash.hex(),
        "clsig_sha256": hashlib.sha256(clsig).hexdigest(),
        "mnlist_diff_block_hash": diff["block_hash"],
        "mnlist_diff_block_height": mn_list_height,
        "quorum_set_size": len(quorum_entries),
        "quorum_set_note": "all llmq_20_60 mined commitments up to the mnlist block; selection filters to activation <= clsig_height-8",
        "script": "tools/vectors/capture_p2p.py",
        "elapsed_seconds": int(time.time() - t0),
    }
    prov_path = os.path.join(outdir, "provenance.json")
    with open(prov_path, "w") as f:
        json.dump(provenance, f, indent=1)
    quorum_bin_path = os.path.join(outdir, "quorums.bin")
    with open(quorum_bin_path, "wb") as f:
        f.write(struct.pack("<I", len(quorum_entries)))
        for e in quorum_entries:
            f.write(struct.pack("<I", e["activation_height"]))
            f.write(bytes.fromhex(e["quorum_hash"]))
            f.write(bytes.fromhex(e["public_key"]))
    pool = [e for e in quorum_entries if e["activation_height"] <= clsig_height - 8]
    top4 = sorted(pool, key=lambda e: e["activation_height"], reverse=True)[:4]
    readme = (
        "# Captured Raptoreum mainnet ChainLock (P0-04 spike vector)\n\n"
        "## Contents\n"
        "- `clsig.bin` — raw 132-byte `CChainLockSig`: nHeight i32le + blockHash (32) + BLS signature (96).\n"
        "- `quorums.json` / `quorums.bin` — llmq_20_60 final-commitment quorum set (public key = aggregated 48-byte BLS key) reported by `getmnlistd(base=0x00, target=0x00)` at capture time. `quorums.bin` is the packed form read by the Rust acceptance tests (u32le count, then u32le activation_height + 32B quorum_hash + 48B public_key per entry).\n"
        "- `provenance.json` — machine-readable provenance.\n\n"
        "## Capture\n"
        f"- Peer: {good_peer}:{good_port}\n"
        f"- UA: {provenance['peer_user_agent']}\n"
        f"- Method: {provenance['capture_method']}\n"
        f"- Captured: {provenance['captured_at_utc']}\n"
        f"- CLSIG height: **{clsig_height}**\n"
        f"- CLSIG block hash: {clsig_block_hash.hex()}\n"
        f"- CLSIG sha256: {provenance['clsig_sha256']}\n"
        f"- mnlistdiff: block height {mn_list_height}, {len(quorum_entries)} llmq_20_60 commitments\n"
        f"- Quorum set size (llmq_20_60): {len(quorum_entries)}\n\n"
        "## Quorum-selection context (spec 09-llmq-chainlocks.md §3.9)\n"
        f"- Pool: commitments with activation_height <= {clsig_height} - 8 = {clsig_height - 8} -> {len(pool)} candidates.\n"
        "- Top-4 pool (signing pool, largest activation heights first):\n"
    )
    for e in top4:
        readme += f"  - height {e['activation_height']}  quorumHash {e['quorum_hash']}\n"
    readme += (
        "\n## Verification\n"
        "Rust tests in `crates/rl-bls` (`verify_chainlock` / `verify_legacy` + `select_signing_quorum`)\n"
        "verify the captured signature against the selected quorum's aggregated public key.\n"
    )
    readme_path = os.path.join(outdir, "README.md")
    with open(readme_path, "w") as f:
        f.write(readme)
    print("saved:", flush=True)
    print(f"  {clsig_path} ({os.path.getsize(clsig_path)} bytes)", flush=True)
    print(f"  {quorums_path} ({os.path.getsize(quorums_path)} bytes)", flush=True)
    print(f"  {quorum_bin_path} ({os.path.getsize(quorum_bin_path)} bytes)", flush=True)
    print(f"  {prov_path}", flush=True)
    print(f"  {readme_path}", flush=True)
    print(f"SUCCESS in {time.time() - t0:.0f}s", flush=True)


if __name__ == "__main__":
    main()
