#!/usr/bin/env python3
"""rl_electrum.py — P6-X85: a regtest Electrum server for the test harness.

The product's Fast path (restore --fast, import --fast, the asset-name ladder)
talks Electrum protocol 1.4. ElectrumX is not installed on the build box, so
this is the lightest compatible server: Python standard library only, nothing
to install, and not a product dependency. It indexes the harness controller's
chain (node0, the faucet) over JSON-RPC and answers the calls rl-electrum
makes, over plain TCP on 127.0.0.1. Port 50002 is never used: the product
treats 50002 as TLS.

`--servers N` (default 2) listens on N ports backed by ONE index, so the
product's completeness cross-check (it asks the other configured servers for
each scripthash status) has a second server to ask.

Started by `rl_env.py electrum` (or `up --electrum`) and stopped by
`rl_env.py down`. It also exits on its own when the harness runner dies or
node0 stops answering for RPC_FAIL_EXIT_S. Every request is logged on stdout
(rl_env.py sends it to RUN_ROOT/electrum.log), one line each:

    [HH:MM:SS] :<port> <method> <first param>

The live tests read that log to show which path the product took.

Methods: server.version / ping / banner / features / peers.subscribe /
donation_address; blockchain.headers.subscribe / unsubscribe;
blockchain.block.header (plain, or the cp_height header-Merkle object) and
block.headers; blockchain.scripthash.get_history / get_balance / listunspent /
subscribe / unsubscribe; blockchain.transaction.get (raw, or verbose) /
get_merkle / id_from_pos. Anything else answers JSON-RPC error -32601.
No header or status notifications are pushed (the product only polls).

Mempool entries follow the protocol: height 0 when every input is confirmed,
-1 when one spends another mempool tx.
"""

import argparse
import base64
import hashlib
import json
import os
import signal
import socketserver
import sys
import threading
import time
import urllib.error
import urllib.request
from decimal import Decimal

PROTOCOL = "1.4"
SERVER_NAME = "rl-regtest-electrum 1.0"
TLS_PORT = 50002            # the product's TLS port: never listen here
REFRESH_SECS = 0.5          # at most one index refresh per this many seconds per request
IDLE_REFRESH_SECS = 2.0     # the background refresh period
RPC_FAIL_EXIT_S = 120       # node0 gone this long: exit
BLOCK_BATCH = 50            # blocks per batched getblock RPC
MAX_LINE = 1 << 20          # longest accepted request line
MAX_HEADERS = 2016          # blockchain.block.headers cap, as ElectrumX

# JSON-RPC error codes (ElectrumX uses 1 = bad request, 2 = daemon error).
BAD_REQUEST = 1
DAEMON_ERROR = 2
METHOD_NOT_FOUND = -32601
INVALID_REQUEST = -32600
INTERNAL_ERROR = -32603
PARSE_ERROR = -32700


def log(msg):
    print("[%s] %s" % (time.strftime("%H:%M:%S"), msg), flush=True)


# ------------------------------------------------------------------ pure helpers

def sha256(b):
    return hashlib.sha256(b).digest()


def sha256d(b):
    return sha256(sha256(b))


def hex_to_hash(h):
    """Display hex (txid / block hash) to internal byte order."""
    return bytes.fromhex(h)[::-1]


def hash_to_hex(b):
    """Internal byte order to display hex."""
    return b[::-1].hex()


def script_hash(script_hex):
    """Electrum scripthash: sha256 of the full output script, display order."""
    return hash_to_hex(sha256(bytes.fromhex(script_hex)))


def header_hash(header_hex):
    """Block hash (display hex) of a raw header: sha256d, as the product checks it."""
    return hash_to_hex(sha256d(bytes.fromhex(header_hex)))


def merkle_branch_and_root(hashes, index):
    """ElectrumX's branch_and_root over internal-order hashes.

    An odd level repeats its last hash. Returns (branch, root); a one-hash
    tree has an empty branch and the hash itself as root.
    """
    if not hashes:
        raise ValueError("no hashes")
    if not 0 <= index < len(hashes):
        raise ValueError("index %d out of range 0..%d" % (index, len(hashes) - 1))
    branch = []
    level = list(hashes)
    while len(level) > 1:
        if len(level) & 1:
            level.append(level[-1])
        branch.append(level[index ^ 1])
        index >>= 1
        level = [sha256d(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
    return branch, level[0]


def fold_branch(leaf, branch, pos):
    """Fold a branch back to the root (the client's check): bit i of pos set
    means the sibling is on the left."""
    h = leaf
    for i, sib in enumerate(branch):
        h = sha256d(sib + h) if (pos >> i) & 1 else sha256d(h + sib)
    return h


def history_status(items):
    """scripthash status: sha256 of "txid:height:" for each history entry, or
    None for no history (protocol 1.4)."""
    if not items:
        return None
    return sha256("".join("%s:%d:" % (txid, h) for txid, h in items).encode()).hex()


def sats(vout):
    """Output value in sats: the node's valueSat when present, else value."""
    v = vout.get("valueSat")
    if isinstance(v, int) and not isinstance(v, bool):
        return v
    return int((Decimal(str(vout["value"])) * 100000000).to_integral_value())


def is_hex64(s):
    if not isinstance(s, str) or len(s) != 64:
        return False
    try:
        bytes.fromhex(s)
        return True
    except ValueError:
        return False


class ElectrumError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


class ChainMoved(Exception):
    """The node's chain changed under a sync batch: rebuild."""


# ------------------------------------------------------------------ node RPC

class RpcError(Exception):
    pass


class Rpc:
    def __init__(self, host, port, user, password):
        self.url = "http://%s:%d/" % (host, port)
        token = base64.b64encode(("%s:%s" % (user, password)).encode()).decode()
        self.headers = {"Authorization": "Basic " + token, "Content-Type": "application/json"}

    def _post(self, payload):
        req = urllib.request.Request(self.url, data=json.dumps(payload).encode(), headers=self.headers)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                body = r.read()
        except urllib.error.HTTPError as e:  # the node answers RPC errors with HTTP 500 + JSON
            body = e.read()
        return json.loads(body, parse_float=Decimal)

    def call(self, method, *params):
        r = self._post({"jsonrpc": "1.0", "id": 0, "method": method, "params": list(params)})
        if r.get("error"):
            raise RpcError("%s: %s" % (method, r["error"]))
        return r["result"]

    def batch(self, calls, allow_errors=False):
        if not calls:
            return []
        rs = self._post([
            {"jsonrpc": "1.0", "id": i, "method": m, "params": list(p)}
            for i, (m, p) in enumerate(calls)
        ])
        out = [None] * len(calls)
        for r in rs:
            i = r.get("id")
            if not isinstance(i, int) or not 0 <= i < len(calls):
                continue
            if r.get("error"):
                if not allow_errors:
                    raise RpcError("%s: %s" % (calls[i][0], r["error"]))
                continue
            out[i] = r["result"]
        return out


# ------------------------------------------------------------------ the index

class Index:
    """Confirmed chain + mempool overlay, built from node0 over RPC."""

    def __init__(self, rpc):
        self.rpc = rpc
        self.reset()

    def reset(self):
        self.hashes = []        # height -> block hash (display hex)
        self.headers = []       # height -> raw header hex
        self.block_txids = []   # height -> [txid] in block order
        self.tx_raw = {}        # txid -> raw hex (confirmed)
        self.tx_height = {}     # txid -> height
        self.history = {}       # scripthash -> [(height, txid)] in chain order
        self.outputs = {}       # (txid, n) -> (scripthash, sats, height), unspent
        self.mempool = {}       # txid -> verbose tx from the node
        self.mem_hist = {}      # scripthash -> [(txid, 0 | -1)]
        self.mem_outputs = {}   # scripthash -> [(txid, n, sats)]
        self.mem_spent = set()  # outpoints spent by a mempool tx

    def tip(self):
        return len(self.hashes) - 1

    def sync(self):
        count = self.rpc.call("getblockcount")
        if self.hashes:
            tip = self.tip()
            if tip > count or self.rpc.call("getblockhash", tip) != self.hashes[tip]:
                log("chain changed at height %d (reorg or new harness): rebuilding the index" % tip)
                self.reset()
        start = len(self.hashes)
        try:
            for lo in range(start, count + 1, BLOCK_BATCH):
                hi = min(count, lo + BLOCK_BATCH - 1)
                hashes = self.rpc.batch([("getblockhash", [h]) for h in range(lo, hi + 1)])
                calls = []
                for bh in hashes:
                    calls.append(("getblock", [bh, 2]))
                    calls.append(("getblockheader", [bh, False]))
                res = self.rpc.batch(calls)
                for i, bh in enumerate(hashes):
                    self.add_block(lo + i, bh, res[2 * i], res[2 * i + 1])
        except ChainMoved:
            log("chain moved during a sync batch: rebuilding on the next refresh")
            self.reset()
            return
        if start == 0 and self.hashes:
            log("indexed %d blocks (tip %d %s)" % (len(self.hashes), self.tip(), self.hashes[-1]))
        self.sync_mempool()

    def add_block(self, height, bh, block, header_hex):
        if height and block.get("previousblockhash") != self.hashes[-1]:
            raise ChainMoved()
        if header_hash(header_hex) != bh:
            log("WARNING: sha256d(header %d) != block hash %s" % (height, bh))
        txids = []
        for tx in block["tx"]:
            txid = tx["txid"]
            txids.append(txid)
            self.tx_raw[txid] = tx["hex"]
            self.tx_height[txid] = height
            touched = []
            for vin in tx.get("vin", []):
                if "txid" not in vin:   # coinbase
                    continue
                o = self.outputs.pop((vin["txid"], vin["vout"]), None)
                if o is not None and o[0] not in touched:
                    touched.append(o[0])
            for vout in tx.get("vout", []):
                spk = (vout.get("scriptPubKey") or {}).get("hex")
                if not spk:
                    continue
                sh = script_hash(spk)
                self.outputs[(txid, vout["n"])] = (sh, sats(vout), height)
                if sh not in touched:
                    touched.append(sh)
            for sh in touched:
                self.history.setdefault(sh, []).append((height, txid))
        root = merkle_branch_and_root([hex_to_hash(t) for t in txids], 0)[1]
        if hash_to_hex(root) != block.get("merkleroot"):
            log("WARNING: merkle root of block %d does not match the node's" % height)
        self.hashes.append(bh)
        self.headers.append(header_hex)
        self.block_txids.append(txids)

    def sync_mempool(self):
        txids = self.rpc.call("getrawmempool")
        live = set(txids)
        for t in list(self.mempool):
            if t not in live or t in self.tx_height:
                del self.mempool[t]
        new = [t for t in txids if t not in self.mempool and t not in self.tx_height]
        if new:
            res = self.rpc.batch([("getrawtransaction", [t, 1]) for t in new], allow_errors=True)
            for t, r in zip(new, res):
                if r is not None and r.get("hex"):
                    self.mempool[t] = r
        self.rebuild_mempool_overlay()

    def rebuild_mempool_overlay(self):
        """mem_hist / mem_outputs / mem_spent from self.mempool (verbose txs)."""
        self.mem_hist, self.mem_outputs, self.mem_spent = {}, {}, set()
        out_sh = {}
        for txid, tx in self.mempool.items():
            for vout in tx.get("vout", []):
                spk = (vout.get("scriptPubKey") or {}).get("hex")
                if spk:
                    out_sh[(txid, vout["n"])] = (script_hash(spk), sats(vout))
        for txid, tx in self.mempool.items():
            touched, unconfirmed_parent = [], False
            for vin in tx.get("vin", []):
                if "txid" not in vin:
                    continue
                op = (vin["txid"], vin["vout"])
                self.mem_spent.add(op)
                if vin["txid"] in self.mempool:
                    unconfirmed_parent = True
                    sh = (out_sh.get(op) or (None,))[0]
                else:
                    sh = (self.outputs.get(op) or (None,))[0]
                if sh is not None and sh not in touched:
                    touched.append(sh)
            for vout in tx.get("vout", []):
                o = out_sh.get((txid, vout["n"]))
                if o is None:
                    continue
                self.mem_outputs.setdefault(o[0], []).append((txid, vout["n"], o[1]))
                if o[0] not in touched:
                    touched.append(o[0])
            for sh in touched:
                self.mem_hist.setdefault(sh, []).append((txid, -1 if unconfirmed_parent else 0))
        for items in self.mem_hist.values():
            items.sort(key=lambda e: (e[1] != 0, e[0]))

    # -- queries

    def history_items(self, sh):
        return [(t, h) for h, t in self.history.get(sh, [])] + self.mem_hist.get(sh, [])

    def unspent(self, sh):
        out = []
        for (txid, n), (osh, value, height) in self.outputs.items():
            if osh == sh and (txid, n) not in self.mem_spent:
                out.append((height, txid, n, value))
        for txid, n, value in self.mem_outputs.get(sh, []):
            if (txid, n) not in self.mem_spent:
                out.append((0, txid, n, value))
        out.sort(key=lambda e: (e[0] == 0, e[0], e[1], e[2]))
        return out


# ------------------------------------------------------------------ the app

class App:
    def __init__(self, rpc):
        self.index = Index(rpc)
        self.lock = threading.Lock()
        self.last_refresh = 0.0
        self.last_ok = time.monotonic()

    def refresh(self, force=False):
        """Bring the index up to node0's tip. Caller holds self.lock."""
        now = time.monotonic()
        if not force and now - self.last_refresh < REFRESH_SECS:
            return
        self.last_refresh = now
        self.index.sync()
        self.last_ok = time.monotonic()

    def process(self, port, req):
        """One JSON-RPC request object -> reply object (None for a notification)."""
        if not isinstance(req, dict):
            return {"jsonrpc": "2.0", "id": None, "error": {"code": INVALID_REQUEST, "message": "not an object"}}
        rid = req.get("id")
        method = req.get("method")
        params = req.get("params") or []
        if isinstance(params, dict):
            params = list(params.values())
        first = params[0] if params else ""
        print("[%s] :%d %s %s" % (time.strftime("%H:%M:%S"), port, method, str(first)[:80]), flush=True)
        try:
            if not isinstance(method, str) or not isinstance(params, list):
                raise ElectrumError(INVALID_REQUEST, "bad method or params")
            with self.lock:
                try:
                    self.refresh(force=(method == "blockchain.headers.subscribe"))
                except Exception as e:  # node gone / odd reply: an error reply, not a dropped connection
                    raise ElectrumError(DAEMON_ERROR, "daemon error: %s" % e)
                try:
                    result = self.dispatch(method, params)
                except ElectrumError:
                    raise
                except Exception as e:  # a bad param shape the checks missed
                    raise ElectrumError(INTERNAL_ERROR, "internal error: %s" % e)
        except ElectrumError as e:
            if "id" not in req:
                return None
            return {"jsonrpc": "2.0", "id": rid, "error": {"code": e.code, "message": e.message}}
        if "id" not in req:
            return None
        return {"jsonrpc": "2.0", "id": rid, "result": result}

    def dispatch(self, method, params):
        ix = self.index
        if not ix.hashes:
            raise ElectrumError(DAEMON_ERROR, "index not ready")
        if method == "server.version":
            return [SERVER_NAME, PROTOCOL]
        if method == "server.ping":
            return None
        if method == "server.banner":
            return "Raptor Lite regtest Electrum (test harness only)"
        if method == "server.donation_address":
            return ""
        if method == "server.peers.subscribe":
            return []
        if method == "server.features":
            return {
                "genesis_hash": ix.hashes[0], "hosts": {}, "protocol_max": PROTOCOL,
                "protocol_min": PROTOCOL, "pruning": None, "server_version": SERVER_NAME,
                "hash_function": "sha256",
            }
        if method == "blockchain.headers.subscribe":
            return {"height": ix.tip(), "hex": ix.headers[ix.tip()]}
        if method in ("blockchain.headers.unsubscribe", "blockchain.scripthash.unsubscribe"):
            return True
        if method == "blockchain.block.header":
            height = self.int_param(params, 0)
            cp = self.int_param(params, 1, 0)
            self.check_height(height)
            if cp == 0:
                return ix.headers[height]
            out = {"header": ix.headers[height]}
            out.update(self.header_proof(cp, height))
            return out
        if method == "blockchain.block.headers":
            start = self.int_param(params, 0)
            count = self.int_param(params, 1)
            cp = self.int_param(params, 2, 0)
            if start < 0 or count < 0:
                raise ElectrumError(BAD_REQUEST, "bad start or count")
            got = ix.headers[start:start + min(count, MAX_HEADERS)]
            out = {"count": len(got), "hex": "".join(got), "max": MAX_HEADERS}
            if cp and got:
                out.update(self.header_proof(cp, start + len(got) - 1))
            return out
        if method.startswith("blockchain.scripthash."):
            sh = params[0] if params else None
            if not is_hex64(sh):
                raise ElectrumError(BAD_REQUEST, "bad scripthash")
            sh = sh.lower()
            if method == "blockchain.scripthash.get_history":
                return [{"tx_hash": t, "height": h} for t, h in ix.history_items(sh)]
            if method == "blockchain.scripthash.subscribe":
                return history_status(ix.history_items(sh))
            if method == "blockchain.scripthash.listunspent":
                return [{"height": h, "tx_hash": t, "tx_pos": n, "value": v} for h, t, n, v in ix.unspent(sh)]
            if method == "blockchain.scripthash.get_balance":
                conf = sum(v for h, _, _, v in ix.unspent(sh) if h > 0)
                unconf = sum(v for h, _, _, v in ix.unspent(sh) if h <= 0)
                return {"confirmed": conf, "unconfirmed": unconf}
        if method == "blockchain.transaction.get":
            txid = self.txid_param(params)
            verbose = bool(params[1]) if len(params) > 1 else False
            if txid in ix.tx_raw:
                raw, height = ix.tx_raw[txid], ix.tx_height[txid]
            elif txid in ix.mempool:
                raw, height = ix.mempool[txid]["hex"], None
            else:
                raise ElectrumError(BAD_REQUEST, "no such transaction %s" % txid)
            if not verbose:
                return raw
            out = {"hex": raw, "txid": txid, "size": len(raw) // 2}
            if height is not None:
                out.update({"height": height, "blockhash": ix.hashes[height],
                            "confirmations": ix.tip() - height + 1})
            else:
                out["confirmations"] = 0
            return out
        if method == "blockchain.transaction.get_merkle":
            txid = self.txid_param(params)
            height = self.int_param(params, 1)
            self.check_height(height)
            txids = ix.block_txids[height]
            if txid not in txids:
                raise ElectrumError(BAD_REQUEST, "tx %s is not in block %d" % (txid, height))
            pos = txids.index(txid)
            branch, _ = merkle_branch_and_root([hex_to_hash(t) for t in txids], pos)
            return {"block_height": height, "pos": pos, "merkle": [hash_to_hex(b) for b in branch]}
        if method == "blockchain.transaction.id_from_pos":
            height = self.int_param(params, 0)
            pos = self.int_param(params, 1)
            want_merkle = bool(params[2]) if len(params) > 2 else False
            self.check_height(height)
            txids = ix.block_txids[height]
            if not 0 <= pos < len(txids):
                raise ElectrumError(BAD_REQUEST, "no tx at position %d in block %d" % (pos, height))
            if not want_merkle:
                return txids[pos]
            branch, _ = merkle_branch_and_root([hex_to_hash(t) for t in txids], pos)
            return {"tx_hash": txids[pos], "merkle": [hash_to_hex(b) for b in branch]}
        raise ElectrumError(METHOD_NOT_FOUND, "unknown method %s" % method)

    # -- param helpers

    @staticmethod
    def int_param(params, i, default=None):
        if i >= len(params):
            if default is None:
                raise ElectrumError(BAD_REQUEST, "missing parameter %d" % i)
            return default
        v = params[i]
        if isinstance(v, bool) or not isinstance(v, int):
            raise ElectrumError(BAD_REQUEST, "parameter %d is not an integer" % i)
        return v

    @staticmethod
    def txid_param(params):
        txid = params[0] if params else None
        if not is_hex64(txid):
            raise ElectrumError(BAD_REQUEST, "bad tx hash")
        return txid.lower()

    def check_height(self, height):
        if not 0 <= height <= self.index.tip():
            raise ElectrumError(BAD_REQUEST, "height %d out of range 0..%d" % (height, self.index.tip()))

    def header_proof(self, cp, height):
        """The cp_height object part: Merkle root over block hashes 0..=cp and
        the branch for `height` (ElectrumX's header_branch_and_root)."""
        if not height <= cp <= self.index.tip():
            raise ElectrumError(BAD_REQUEST, "header height %d must be <= cp_height %d <= tip %d"
                                % (height, cp, self.index.tip()))
        branch, root = merkle_branch_and_root([hex_to_hash(h) for h in self.index.hashes[:cp + 1]], height)
        return {"branch": [hash_to_hex(b) for b in branch], "root": hash_to_hex(root)}


# ------------------------------------------------------------------ TCP

class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        port = self.server.server_address[1]
        app = self.server.app
        while True:
            try:
                line = self.rfile.readline(MAX_LINE)
            except OSError:
                return
            if not line:
                return
            line = line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except ValueError:
                reply = {"jsonrpc": "2.0", "id": None, "error": {"code": PARSE_ERROR, "message": "parse error"}}
            else:
                if isinstance(req, list):
                    replies = [r for r in (app.process(port, q) for q in req) if r is not None]
                    reply = replies or None
                else:
                    reply = app.process(port, req)
            if reply is None:
                continue
            try:
                self.wfile.write((json.dumps(reply) + "\n").encode())
                self.wfile.flush()
            except OSError:
                return


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def bind_server(app):
    """A listener on an ephemeral 127.0.0.1 port that is not the TLS port."""
    while True:
        s = Server(("127.0.0.1", 0), Handler)
        if s.server_address[1] != TLS_PORT:
            s.app = app
            return s
        s.server_close()


def pid_alive(pid):
    if not pid or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def atomic_write_json(path, data):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(data, f, indent=2)
        f.write("\n")
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def main():
    ap = argparse.ArgumentParser(description="regtest Electrum server for the Raptor Lite harness")
    ap.add_argument("--env", required=True, help="the harness env json (node0 RPC)")
    ap.add_argument("--state", required=True, help="where to write this server's state json")
    ap.add_argument("--servers", type=int, default=2, help="listening ports sharing one index")
    args = ap.parse_args()
    if not 1 <= args.servers <= 4:
        log("ERROR: --servers must be 1..4")
        return 2

    with open(args.env) as f:
        envj = json.load(f)
    fct = envj["faucet"]
    rpc = Rpc(fct.get("host") or "127.0.0.1", int(fct["rpc_port"]), fct["rpc_user"], fct["rpc_password"])
    runner_pid = envj.get("runner_pid") or 0
    app = App(rpc)

    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())

    t0 = time.monotonic()
    while not stop.is_set():
        try:
            with app.lock:
                app.refresh(force=True)
            if app.index.hashes:
                break
        except (RpcError, OSError, ValueError, KeyError) as e:
            if time.monotonic() - t0 > RPC_FAIL_EXIT_S:
                log("ERROR: node0 not answering (%s); giving up" % e)
                return 1
        time.sleep(1)
    if stop.is_set():
        return 0

    servers = [bind_server(app) for _ in range(args.servers)]
    ports = [s.server_address[1] for s in servers]
    for s in servers:
        threading.Thread(target=s.serve_forever, daemon=True).start()
    state = {
        "pid": os.getpid(),
        "ports": ports,
        "endpoints": ["127.0.0.1:%d" % p for p in ports],
        "runner_pid": runner_pid,
        "env_json": os.path.abspath(args.env),
        "ready": True,
    }
    atomic_write_json(args.state, state)
    log("electrum ready on %s (tip %d)" % (", ".join(state["endpoints"]), app.index.tip()))

    rc = 0
    while not stop.wait(IDLE_REFRESH_SECS):
        if runner_pid and not pid_alive(runner_pid):
            log("harness runner %d is gone: exiting" % runner_pid)
            break
        try:
            with app.lock:
                app.refresh(force=True)
        except (RpcError, OSError, ValueError, KeyError) as e:
            if time.monotonic() - app.last_ok > RPC_FAIL_EXIT_S:
                log("ERROR: node0 not answering for %ds (%s): exiting" % (RPC_FAIL_EXIT_S, e))
                rc = 1
                break
    for s in servers:
        s.shutdown()
        s.server_close()
    try:
        with open(args.state) as f:
            if json.load(f).get("pid") == os.getpid():
                os.remove(args.state)
    except (OSError, ValueError):
        pass
    log("electrum stopped")
    return rc


if __name__ == "__main__":
    sys.exit(main())
