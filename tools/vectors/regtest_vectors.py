#!/usr/bin/env python3
"""P0-07B regtest vector capture driver.

Captures the regtest-derived vector sets into test-vectors/:
  tx/        raw txs of types 0 (normal), 1-4 (ProTx ops), 5 (coinbase),
             6 (quorum commitment)
  isdlock/   deterministic InstantSend locks seen on the P2P wire ("isdlock")
  assets/    NewAsset (create-asset), mint (mint-asset), transfer (send-asset)
  mnlistdiff/ full (base=0) + incremental diffs with expected SML roots

Uses P0-05's regtest env (5 nodes: controller + 4 smartnodes, llmq_test
quorum, ChainLock + InstantSend active). The env must already be UP
(`cargo xtask regtest up` from the p0-05 worktree); mocktime stays ON for
the whole run (disabling it stales every quorum ~5.7 y — the P0-05 root
cause). IS locks are waited for with monotonic tip-relative mocktime bumps
before mining, exactly like rl_env.mine_until_confirmed.

Asset verbs (create-asset / mint-asset / send-asset) run through P0-05's
xtask so the P0-05-F asset pipeline (ensure_assets_ready spork/height gates)
is applied; plain RPC + protx verbs use direct faucet RPC with the same
credentials rl_env.py reads from regtest-env.json.

Every JSON records `source` (exact command + pinned commit), `captured_at`,
and data. Types 7/8/9/10 + asset transfers are DEFERRED to P1-B1/P1-A2 for
the tx/ corpus (documented in tx/README.md); assets/ holds the NewAsset and
transfer scripts as raw txs per this card's scope.

Usage:
  regtest_vectors.py env            # print env summary
  regtest_vectors.py run [--out DIR] [--skip-tx] [--skip-assets] [--skip-mn]
"""

import argparse
import base64
import hashlib
import json
import os
import random
import re
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import p2p_capture as cp  # noqa: E402

P05_ROOT = "/home/superinodez/src/raptor-lite/.worktrees/p0-05-regtest-env"
ENV_JSON = os.environ.get("RAPTOR_LITE_ENV_JSON") or os.path.join(
    P05_ROOT, "tools", "regtest", "regtest-env.json")
DEFAULT_OUT = os.path.normpath(os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "..", "..", "test-vectors"))
TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)))


def log(msg):
    print("%s %s" % (time.strftime("%H:%M:%S"), msg), file=sys.stderr,
          flush=True)


def atomic_write(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f, indent=1)
        f.write("\n")
    os.replace(tmp, path)


def _is_read_only(method, params):
    if method in ("getblock", "getblockchaininfo", "getbestblockhash",
                  "getrawtransaction", "spork", "getdifficulty"):
        return True
    return method == "protx" and len(params) >= 1 and params[0] == "list"


def rpc(port, user, pw, method, *params, timeout=60):
    body = json.dumps({"jsonrpc": "1.0", "id": 1, "method": method,
                       "params": list(params)}).encode()
    auth = base64.b64encode(("%s:%s" % (user, pw)).encode()).decode()
    req = urllib.request.Request(
        "http://127.0.0.1:%d/" % port,
        data=body,
        headers={"Content-Type": "application/json",
                 "Authorization": "Basic " + auth},
    )
    # read-only calls are retryable: the env node occasionally hangs in
    # RPC mid-DKG/IS-activity; mutating calls are NOT retried
    retries = 3 if _is_read_only(method, params) else 1
    for attempt in range(retries):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                out = json.loads(r.read().decode())
            if out.get("error"):
                raise RuntimeError("RPC %s failed: %s"
                                   % (method, out["error"]))
            return out.get("result")
        except (socket.timeout, TimeoutError,
                urllib.error.URLError) as e:
            if attempt == retries - 1:
                raise
            log("RPC %s attempt %d failed (%s) — retrying"
                % (method, attempt + 1, e))
            time.sleep(2 * (attempt + 1))
    raise RuntimeError("RPC %s: unreachable" % method)


def envj_load():
    if not os.path.isfile(ENV_JSON):
        die("no env json at %s — run `cargo xtask regtest up` from %s first"
            % (ENV_JSON, P05_ROOT))
    with open(ENV_JSON) as f:
        return json.load(f)


def die(msg):
    log("FATAL: %s" % msg)
    sys.exit(2)


def faucet(envj, method, *params, **kw):
    f = envj["faucet"]
    return rpc(f["rpc_port"], f["rpc_user"], f["rpc_password"], method,
               *params, **kw)


def xtask(verb, *args, timeout=900):
    """Run P0-05's regtest xtask verb (reads rl_env.py at runtime)."""
    cmd = ["cargo", "xtask", "regtest", verb] + list(args)
    log("xtask: %s" % " ".join(cmd[2:]))
    r = subprocess.run(cmd, cwd=P05_ROOT, capture_output=True, text=True,
                       timeout=timeout)
    if r.returncode != 0:
        raise RuntimeError("xtask %s rc=%d\nstdout: %s\nstderr: %s"
                           % (verb, r.returncode, r.stdout, r.stderr))
    return r.stdout


def mock_bump(envj, secs=3):
    """Monotonic mocktime bump — exact port of rl_env.mock_bump:
    target = max(tip_block_time, last_stored_mocktime) + secs, applied to
    every node AND persisted to the env json so later rl_env/xtask verbs
    continue monotonically. A backward jump strands quorum relays (the
    IS signer only fires while the mocked clock keeps advancing)."""
    tip = faucet(envj, "getbestblockhash", timeout=30)
    base = faucet(envj, "getblock", tip, timeout=30)["time"]
    stored = envj_load()
    last = int(stored.get("mocktime") or 0)
    target = int(max(base, last) + secs)
    for n in envj["nodes"]:
        rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"],
            "setmocktime", target, timeout=30)
    stored["mocktime"] = target
    tmp = ENV_JSON + ".tmp"
    with open(tmp, "w") as f:
        json.dump(stored, f, indent=1)
    os.replace(tmp, ENV_JSON)
    return target


def mine(envj, n=1):
    addr = faucet(envj, "getnewaddress", timeout=30)
    hashes = faucet(envj, "generatetoaddress", n, addr, timeout=120)
    log("mined %d block(s); tip=%s" % (n, hashes[-1][:16]))
    return hashes[-1]


def wait_islock(envj, txid, timeout=90.0):
    """Poll for the InstantSend lock on txid, bumping the mocked clock on
    EVERY poll (rl_env.cmd_fund semantics: bump 3s per 0.5s poll). The IS
    relay runs on the mocked clock, so the clock must keep advancing."""
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            r = faucet(envj, "getrawtransaction", txid, True, timeout=10)
            if r.get("instantlock"):
                log("IS lock on %s (%.0fs)" % (txid[:12], time.time() - t0))
                return True
        except Exception:
            pass
        try:
            mock_bump(envj, 3)
        except Exception:
            pass
        time.sleep(0.5)
    log("NO IS lock on %s within %.0fs" % (txid[:12], timeout))
    return False


def confirm(envj, txid):
    """Wait for IS lock, mine 1 block, verify the tx is in a block.
    Raises on failure — a vector file may only ever record a confirmed,
    IS-locked tx."""
    if not wait_islock(envj, txid):
        raise RuntimeError("no IS lock on %s — aborting capture" % txid)
    mine(envj, 1)
    r = faucet(envj, "getrawtransaction", txid, True, timeout=30)
    bh = r.get("blockhash")
    if not bh:
        mine(envj, 1)
        r = faucet(envj, "getrawtransaction", txid, True, timeout=30)
        bh = r.get("blockhash")
    if not bh:
        raise RuntimeError("tx %s still unconfirmed — aborting capture" % txid)
    log("confirmed %s in %s" % (txid[:12], bh[:16]))
    return bh


def get_raw(envj, txid):
    return faucet(envj, "getrawtransaction", txid, 0, timeout=30)


# ---------------------------------------------------------------- listener

class IsdlockListener(threading.Thread):
    """Passively captures `isdlock` messages from node0's P2P port."""

    def __init__(self, ip, port, outdir):
        super().__init__(daemon=True)
        self.ip, self.port, self.outdir = ip, int(port), outdir
        self.stopped = threading.Event()
        self.captures = []
        self.msg_counts = {}
        self.last_err = None

    def run(self):
        os.makedirs(self.outdir, exist_ok=True)
        backoff = 2.0
        while not self.stopped.is_set():
            peer = None
            try:
                peer = cp.Peer(self.ip, self.port, timeout=30.0,
                               magic=cp.REGTEST_MAGIC)
                peer.handshake()
                backoff = 2.0
                while not self.stopped.is_set():
                    cmd, payload = peer.read_message()
                    self.msg_counts[cmd] = self.msg_counts.get(cmd, 0) + 1
                    if cmd == "inv":
                        # The fork relays IS locks as inv entries (type 31
                        # = MSG_ISDLOCK); the lock itself arrives only as the
                        # answer to a getdata for that entry (node0 debug.log:
                        # "queued inv: isdlock ...").
                        want = [(t, h) for t, h in cp.parse_inv(payload)
                                if t == cp.MSG_ISDLOCK]
                        if want:
                            peer.send_message("getdata",
                                              cp.build_getdata(want))
                    if cmd == "isdlock":
                        self._capture(payload)
            except (socket.timeout, TimeoutError, OSError) as e:
                self.last_err = repr(e)
                if self.stopped.is_set():
                    break
                time.sleep(backoff)
                backoff = min(backoff * 2, 30.0)
            finally:
                if peer:
                    peer.close()

    def _capture(self, payload):
        try:
            parsed = cp.parse_isdlock(payload)
        except Exception as e:
            log("isdlock parse failed: %r" % e)
            parsed = None
        txid = parsed["txid"] if parsed else "unparsed"
        fname = os.path.join(self.outdir, "isdlock_%s.json" % txid)
        rec = {
            "source": "passive p2p listen on node0 (regtest env, "
                      "raptoreumd develop@458a069); message 'isdlock' "
                      "(protocol 70220, nVersion=1)",
            "captured_at": int(time.time()),
            "raw_payload_hex": payload.hex(),
        }
        if parsed:
            rec.update(parsed)
        atomic_write(fname, rec)
        self.captures.append(txid)
        log("isdlock captured: txid=%s -> %s" % (txid[:12], fname))

    def stop(self):
        self.stopped.set()
        self.join(timeout=10)


# ------------------------------------------------------------------- main

def cmd_env(_a):
    envj = envj_load()
    ok = bool(envj.get("ready")) and \
        pid_alive(envj.get("runner_pid", 0))
    print(json.dumps({
        "env_json": ENV_JSON,
        "ready": envj.get("ready"),
        "runner_alive": pid_alive(envj.get("runner_pid", 0)),
        "ok": ok,
        "pinned_commit": envj.get("pinned_commit"),
        "mocktime": envj.get("mocktime"),
        "quorum": envj.get("quorum"),
        "chainlock": envj.get("chainlock"),
        "sporks_enabled": envj.get("sporks_enabled"),
        "faucet_balance": envj.get("faucet", {}).get("balance"),
        "nodes": [(n["idx"], n["role"], n["rpc_port"], n["p2p_port"])
                  for n in envj.get("nodes", [])],
    }, indent=1))
    return 0 if ok else 2


def pid_alive(pid):
    if not pid:
        return False
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def preflight():
    envj = envj_load()
    problems = []
    if not envj.get("ready"):
        problems.append("env not ready")
    if not pid_alive(envj.get("runner_pid", 0)):
        problems.append("runner pid %s dead" % envj.get("runner_pid"))
    if not envj.get("mocktime"):
        problems.append("mocktime OFF (quorums would stale ~5.7y)")
    if not (envj.get("quorum") or {}).get("hash"):
        problems.append("no llmq_test quorum")
    if problems:
        die("; ".join(problems))
    log("env ok: commit=%s mocktime=%s quorum=%s nodes=%d"
        % (envj["pinned_commit"], envj["mocktime"],
           envj["quorum"]["hash"][:16], len(envj["nodes"])))
    return envj


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def sml_root(mn_entries):
    """SML merkle root (src/evo/simplifiedmns.cpp): entries sorted by
    proRegTxHash uint256::Compare asc (memcmp on the little-endian storage,
    i.e. REVERSED relative to display hex); leaves = sha256d(entry
    serialization). Same algorithm mainnet_vectors.py verified byte-exact
    against the locked mainnet vectors."""
    entries = sorted(mn_entries,
                     key=lambda e: bytes.fromhex(e["pro_reg_tx_hash"])[::-1])
    leaves = [sha256d(bytes.fromhex(e["raw_hex"])) for e in entries]
    level = leaves
    while len(level) > 1:
        if len(level) % 2:
            level.append(level[-1])
        level = [sha256d(level[i] + level[i + 1])
                 for i in range(0, len(level), 2)]
    return level[0] if level else b"\x00" * 32


def quorum_root(new_quorums):
    """CbTx quorum merkle root (cbtx.cpp CalcCbTxMerkleRootQuorums):
    leaves = sha256d(CFinalCommitment serialization) grouped per llmqType,
    std::map type-asc order. Returns the two candidate orderings."""
    by_type = {}
    for q in new_quorums:
        by_type.setdefault(q["llmq_type"], []).append(q)
    out = {}
    for order in ("as-received", "height-desc"):
        leaves = []
        for t in sorted(by_type):
            qs = list(by_type[t])
            if order == "height-desc":
                act = lambda q: struct.unpack(
                    "<I", bytes.fromhex(q["quorum_hash"])[0:4])[0]
                qs = sorted(qs, key=act, reverse=True)
            leaves += [sha256d(bytes.fromhex(q["raw_hex"])) for q in qs]
        level = leaves
        while len(level) > 1:
            if len(level) % 2:
                level.append(level[-1])
            level = [sha256d(level[i] + level[i + 1])
                     for i in range(0, len(level), 2)]
        out[order] = level[0] if level else b"\x00" * 32
    return out


def capture_mnlistdiff(envj, base, target, out_path, note):
    node = envj["nodes"][0]
    out = subprocess.run(
        [sys.executable, os.path.join(TOOL, "p2p_capture.py"),
         "mnlistdiff", "127.0.0.1", str(node["p2p_port"]), base, target,
         "--regtest", "--out", out_path],
        capture_output=True, text=True, timeout=300)
    if out.returncode != 0:
        raise RuntimeError("mnlistdiff %s->%s failed:\n%s\n%s"
                           % (base, target, out.stdout, out.stderr))
    with open(out_path) as f:
        d = json.load(f)
    d["source"] += ("; regtest env commit=%s mocktime=%s (%s)"
                    % (envj["pinned_commit"], envj["mocktime"], note))
    atomic_write(out_path, d)
    log("mnlistdiff %s..%s: mn=%d quorums=%d -> %s"
        % (base[:8], target[:8], len(d.get("mn_list", [])),
           len(d.get("new_quorums", [])), out_path))
    return d


def derive_roots(full_path, incr_path):
    """Verify SML (and quorum) roots for the regtest mnlistdiff vectors and
    write verification.json. Full: root from mn_list vs cbTx. Incremental:
    merge base list + diff vs the target block's cbTx root."""
    full = json.load(open(full_path))
    res = {"full": {}, "incremental": {}}

    cb = full.get("cb_tx", {}).get("cbtx", {})
    calc = sml_root(full["mn_list"])
    res["full"].update({
        "file": os.path.basename(full_path),
        "mn_entries": len(full["mn_list"]),
        "sml_merkle_root_calc": cp.rev(calc),
        "sml_merkle_root_expected": cb.get("merkle_root_mn_list"),
        "sml_merkle_root_match":
            calc == cp.rev(cb["merkle_root_mn_list"]) if cb.get(
                "merkle_root_mn_list") else None,
    })
    if cb.get("merkle_root_quorums"):
        for order, root in quorum_root(full["new_quorums"]).items():
            res["full"]["quorum_merkle_root_%s" % order] = cp.rev(root)
            res["full"]["quorum_merkle_root_match_%s" % order] = \
                root == cp.rev(cb["merkle_root_quorums"])

    if incr_path and os.path.isfile(incr_path):
        inc = json.load(open(incr_path))
        # base list: full mn_list minus entries deleted between base and
        # incremental base (none: incremental base == full target), plus
        # incremental additions minus deletions.
        entries = {e["pro_reg_tx_hash"]: e for e in full["mn_list"]}
        for h in inc["deleted_mns"]:
            entries.pop(h, None)
        for e in inc["mn_list"]:
            entries[e["pro_reg_tx_hash"]] = e
        calc = sml_root(list(entries.values()))
        cb2 = inc.get("cb_tx", {}).get("cbtx", {})
        res["incremental"].update({
            "file": os.path.basename(incr_path),
            "base_block_hash": inc["base_block_hash"],
            "mn_entries_after_merge": len(entries),
            "sml_merkle_root_calc": cp.rev(calc),
            "sml_merkle_root_expected": cb2.get("merkle_root_mn_list"),
            "sml_merkle_root_match":
                calc == cp.rev(cb2["merkle_root_mn_list"]) if cb2.get(
                    "merkle_root_mn_list") else None,
        })
    return res


def save_tx_vec(outdir, name, envj, txid, raw_hex, context):
    tx = cp.parse_tx(bytes.fromhex(raw_hex))
    rec = {
        "source": "%s; getrawtransaction %s on regtest node0 (raptoreumd "
                  "develop@%s)" % (context, txid, envj["pinned_commit"]),
        "captured_at": int(time.time()),
        "txid": txid,
        "raw_hex": raw_hex,
        "parsed": tx,
    }
    p = os.path.join(outdir, name)
    atomic_write(p, rec)
    log("tx vec: %s (type=%s version=%s)" % (name, tx["n_type"],
                                             tx["n_version"]))
    return p


def find_quorum_commitment(envj, lookback=80):
    """Scan recent blocks (verbose 2 = raw tx hex) for a type-6 tx.
    Returns (block_hash, raw_hex, txid, height)."""
    blk_h = faucet(envj, "getbestblockhash", timeout=30)
    seen = 0
    while seen < lookback:
        b = faucet(envj, "getblock", blk_h, 2, timeout=60)
        for t in b.get("tx", []):
            if t.get("type") == 6:
                return b["hash"], t["hex"], t["txid"], b["height"]
        seen += 1
        if not b.get("previousblockhash"):
            break
        blk_h = b["previousblockhash"]
    return None, None, None, None


def run(a):
    out = a.out
    envj = preflight()
    commit = envj["pinned_commit"]
    node0 = envj["nodes"][0]

    txdir = os.path.join(out, "tx")
    isddir = os.path.join(out, "isdlock")
    asdir = os.path.join(out, "assets")
    mndir = os.path.join(out, "mnlistdiff")
    for d in (txdir, isddir, asdir):
        os.makedirs(d, exist_ok=True)
    os.makedirs(mndir, exist_ok=True)

    lst = IsdlockListener("127.0.0.1", node0["p2p_port"], isddir)
    lst.start()
    time.sleep(2)  # let the handshake settle

    try:
        if not a.skip_tx:
            # --- type 0: normal spend (faucet -> fresh address)
            a0 = faucet(envj, "getnewaddress")
            txid = faucet(envj, "sendtoaddress", a0, 1.0, timeout=60)
            log("fund txid=%s" % txid)
            confirm(envj, txid)
            save_tx_vec(txdir, "type0_normal.json", envj, txid,
                        get_raw(envj, txid),
                        "sendtoaddress %s 1.0 (faucet wallet, node0)" % a0)

            # --- BLS keypair for our own ProTx (bls generate)
            bls = faucet(envj, "bls", "generate", timeout=60)
            sk, pk = bls["secret"], bls["public"]

            # --- type 1: protx register_fund (own ProTx, own operator key)
            # Fork rule (providertx.cpp: bad-protx-collateral-reuse): the
            # collateral destination must differ from BOTH owner and voting.
            # FundSpecialTx sources fees/collateral from fundDest, which
            # defaults to the PAYOUT address, so it must hold funds first.
            collateral = faucet(envj, "getnewaddress")
            owner = faucet(envj, "getnewaddress")
            voting = faucet(envj, "getnewaddress")
            payout = faucet(envj, "getnewaddress")
            service = "127.0.0.1:%d" % random.randint(20000, 29999)
            mock_bump(envj)
            txid = faucet(envj, "sendtoaddress", payout, 15.0, timeout=60)
            log("payout-fund txid=%s" % txid)
            confirm(envj, txid)
            mock_bump(envj)
            txid = faucet(envj, "protx", "register_fund", collateral, 10, service,
                          owner, pk, voting, 0.0, payout, timeout=120)
            log("register txid=%s" % txid)
            confirm(envj, txid)
            # find our ProTx hash (detailed list; fork returns an array of
            # objects, Dash-era builds keyed by proTxHash — handle both)
            reg = faucet(envj, "protx", "list", "registered", True, timeout=60)
            our = None
            if isinstance(reg, dict):
                entries = [(h, e) for h, e in reg.items()]
            else:
                entries = [(e.get("proTxHash"), e) for e in reg]
            for hsh, entry in entries:
                opk = entry.get("operatorPublicKey") or \
                    entry.get("state", {}).get("pubKeyOperator")
                if str(opk or "").lower() == pk.lower():
                    our = hsh
                    break
            if our is None:
                raise RuntimeError("cannot find our ProTx in `protx list` "
                                   "(operator pubkey mismatch)")
            log("our ProTx: %s" % our)
            save_tx_vec(txdir, "type1_protx_register.json", envj, txid,
                        get_raw(envj, txid),
                        "protx register_fund %s 10 %s owner=%s "
                        "operatorPub=%s voting=%s payout=%s (collateral "
                        "10 RTM, regtest nCollaterals)" % (collateral, service,
                                                          owner, pk[:16],
                                                          voting, payout))

            # --- type 2: update_service (our operator key signs)
            mock_bump(envj)
            svc2 = "127.0.0.1:%d" % random.randint(20000, 29999)
            txid = faucet(envj, "protx", "update_service", our,
                          svc2, sk, timeout=120)
            log("update_service txid=%s" % txid)
            confirm(envj, txid)
            save_tx_vec(txdir, "type2_protx_update_service.json", envj,
                        txid, get_raw(envj, txid),
                        "protx update_service %s %s "
                        "(operator key from bls generate)" % (our, svc2))

            # --- type 3: update_registrar (owner key = faucet wallet's
            #     collateral-output key, held by node0)
            new_bls = faucet(envj, "bls", "generate", timeout=60)
            new_pk = new_bls["public"]
            mock_bump(envj)
            # fork signature: (proTxHash, operatorPubKey_update,
            # votingAddress_update, payoutAddress_update, feeSourceAddress?)
            # empty strings keep the existing voting/payout; fees then come
            # from the (already funded) payout address
            txid = faucet(envj, "protx", "update_registrar", our, new_pk,
                          "", "", timeout=120)
            log("update_registrar txid=%s" % txid)
            confirm(envj, txid)
            save_tx_vec(txdir, "type3_protx_update_registrar.json", envj,
                        txid, get_raw(envj, txid),
                        "protx update_registrar %s <new operator bls pubkey>"
                        % our)

            # --- type 4: revoke (fork signature: proTxHash, operatorKey,
            #     reason?; the operator key must be the CURRENT one, i.e.
            #     the one installed by the type-3 registrar update above)
            mock_bump(envj)
            txid = faucet(envj, "protx", "revoke", our, new_bls["secret"], 0,
                          timeout=120)
            log("revoke txid=%s" % txid)
            confirm(envj, txid)
            save_tx_vec(txdir, "type4_protx_revoke.json", envj, txid,
                        get_raw(envj, txid),
                        "protx revoke %s reason=0" % our)

            # --- type 5: coinbase (any recent block, verbose 2 raw hex)
            tip = faucet(envj, "getbestblockhash", timeout=30)
            blk = faucet(envj, "getblock", tip, 2, timeout=60)
            save_tx_vec(txdir, "type5_coinbase.json", envj,
                        blk["tx"][0]["txid"], blk["tx"][0]["hex"],
                        "coinbase of block %s (height %d), getblock -2"
                        % (tip, blk["height"]))

            # --- type 6: quorum commitment (scan recent blocks)
            qh, qhex, qtxid, _ = find_quorum_commitment(envj)
            if qhex is None:
                log("WARNING: no type-6 quorum commitment found in last "
                    "80 blocks — type6 vector not captured")
            else:
                t = cp.parse_tx(bytes.fromhex(qhex))
                rec = {
                    "source": "getblock -2 scan: first nType=6 tx in blocks "
                              "ending at %s (raptoreumd develop@%s)"
                              % (qh, commit),
                    "captured_at": int(time.time()),
                    "txid": qtxid,
                    "block_hash": qh,
                    "raw_hex": qhex,
                    "parsed": t,
                }
                atomic_write(os.path.join(txdir,
                                          "type6_quorum_commitment.json"),
                             rec)
                log("tx vec: type6_quorum_commitment.json (block %s)"
                    % qh[:16])

        if not a.skip_assets:
            # create-asset goes through P0-05's xtask (P0-05-F asset
            # pipeline: ensure_assets_ready gates the spork + height)
            # unique asset name per run (root-asset names are global; a
            # rerun must not collide with a name already on chain)
            asset_name = "RLVEC%04X" % random.randint(0, 0xFFFF)
            so = xtask("create-asset", asset_name, "--maxmint", "1000",
                       "--decimals", "2")
            m = re.search(r"txid=(?:\{[^}]*?:[^}]*?)?['\"]?([0-9a-f]{64})",
                          so)
            if not m:
                raise RuntimeError("create-asset: no txid in output:\n%s"
                                   % so)
            create_txid = m.group(1)
            log("create-asset txid=%s" % create_txid)
            save_tx_vec(asdir, "newasset_create.json", envj, create_txid,
                        get_raw(envj, create_txid),
                        "cargo xtask regtest create-asset %s --maxmint "
                        "1000 --decimals 2 (P0-05 worktree; tx type 8 = "
                        "TRANSACTION_NEW_ASSET)" % asset_name)
            # the asset id IS the create-asset txid (rl_env cmd_mint_asset)
            asset_id = create_txid
            log("asset id=%s" % asset_id)

            so = xtask("mint-asset", asset_id)
            m = re.search(r"txid=(?:\{[^}]*?:[^}]*?)?['\"]?([0-9a-f]{64})",
                          so)
            if not m:
                raise RuntimeError("mint-asset: no txid in output:\n%s" % so)
            mint_txid = m.group(1)
            log("mint-asset txid=%s" % mint_txid)
            save_tx_vec(asdir, "mintasset.json", envj, mint_txid,
                        get_raw(envj, mint_txid),
                        "cargo xtask regtest mint-asset %s (tx type 10 = "
                        "TRANSACTION_MINT_ASSET)" % asset_id)

            dst = faucet(envj, "getnewaddress")
            so = xtask("send-asset", asset_id, "1.5", dst)
            m = re.search(r"txid=(?:\{[^}]*?:[^}]*?)?['\"]?([0-9a-f]{64})",
                          so)
            if not m:
                raise RuntimeError("send-asset: no txid in output:\n%s" % so)
            send_txid = m.group(1)
            log("send-asset txid=%s" % send_txid)
            save_tx_vec(asdir, "asset_transfer.json", envj, send_txid,
                        get_raw(envj, send_txid),
                        "cargo xtask regtest send-asset %s 1.5 %s "
                        "(asset transfer to %s)" % (asset_id, dst, dst))

        if not a.skip_mn:
            tip0 = faucet(envj, "getbestblockhash", timeout=30)
            capture_mnlistdiff(
                envj, "0", tip0,
                os.path.join(mndir, "regtest_full_base0_tip.json"),
                "full diff base=0")
            # register ONE more ProTx so the incremental diff carries a real
            # MN-list change (new operator key; four distinct addresses per
            # the collateral-reuse rule; payout pre-funded)
            bls2 = faucet(envj, "bls", "generate", timeout=60)
            collateral2 = faucet(envj, "getnewaddress")
            owner2 = faucet(envj, "getnewaddress")
            voting2 = faucet(envj, "getnewaddress")
            payout2 = faucet(envj, "getnewaddress")
            mock_bump(envj)
            txid = faucet(envj, "sendtoaddress", payout2, 15.0, timeout=60)
            log("incremental payout-fund txid=%s" % txid)
            confirm(envj, txid)
            mock_bump(envj)
            txid = faucet(envj, "protx", "register_fund", collateral2, 10,
                          "127.0.0.1:%d" % random.randint(20000, 29999),
                          owner2, bls2["public"], voting2,
                          0.0, payout2, timeout=120)
            log("incremental-register txid=%s" % txid)
            confirm(envj, txid)
            tip1 = faucet(envj, "getbestblockhash", timeout=30)
            capture_mnlistdiff(
                envj, tip0, tip1,
                os.path.join(mndir,
                             "regtest_incremental_%s_%s.json"
                             % (tip0[0:16], tip1[0:16])),
                "incremental diff base=%s (full-capture tip) after one more "
                "ProTx registration" % tip0[:16])

            verif = derive_roots(
                os.path.join(mndir, "regtest_full_base0_tip.json"),
                os.path.join(mndir,
                             "regtest_incremental_%s_%s.json"
                             % (tip0[0:16], tip1[0:16])))
            verif["source"] = ("SML/quorum merkle roots recomputed per "
                               "src/evo/simplifiedmns.cpp + cbtx.cpp "
                               "(algorithm verified byte-exact against "
                               "P0-07A mainnet vectors in "
                               "tools/vectors/mainnet_vectors.py); regtest "
                               "env commit=%s" % commit)
            verif["captured_at"] = int(time.time())
            atomic_write(os.path.join(mndir, "regtest_verification.json"),
                         verif)
            log("root verification: %s" % json.dumps(verif, indent=1))
    finally:
        lst.stop()

    # ---- summary
    isd = sorted(os.listdir(isddir))
    isd_json = [f for f in isd if f.endswith(".json")]
    summary = {
        "commit": commit,
        "env_up": "cargo xtask regtest up (p0-05 worktree), mocktime ON",
        "p2p_messages_seen": lst.msg_counts,
        "isdlock_captured": isd_json,
        "tx": sorted(os.listdir(txdir)),
        "assets": sorted(os.listdir(asdir)),
        "mnlistdiff": sorted(f for f in os.listdir(mndir)
                             if f.startswith("regtest")),
    }
    print(json.dumps(summary, indent=1))
    log("listener saw %d message(s): %s"
        % (sum(lst.msg_counts.values()), lst.msg_counts))
    log("done.")
    return 0


def cmd_run(a):
    return run(a)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd")
    pe = sub.add_parser("env")
    pe.set_defaults(fn=cmd_env)
    pr = sub.add_parser("run")
    pr.add_argument("--out", default=DEFAULT_OUT)
    pr.add_argument("--skip-tx", action="store_true")
    pr.add_argument("--skip-assets", action="store_true")
    pr.add_argument("--skip-mn", action="store_true")
    pr.set_defaults(fn=cmd_run)
    a = ap.parse_args()
    if not hasattr(a, "fn"):
        ap.print_help()
        sys.exit(1)
    sys.exit(a.fn(a))


if __name__ == "__main__":
    main()
