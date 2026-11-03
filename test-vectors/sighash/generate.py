#!/usr/bin/env python3
"""P1-B3 sighash vector capture — scratch driver, committed with the corpus
(the card's Owns globs exclude tools/vectors/**, so the driver lives with the
vectors). Provenance (commands + semantics) is documented in
test-vectors/sighash/README.md.

Produces test-vectors/sighash/*.json: type-0 payments (1-in and 2-in),
type-7 CFutureTx (x2), and — since P3-H8 — 2-in/2-out shells signed with
the special hashtypes SINGLE, NONE and ALL|ANYONECANPAY. Each vector
records the private key (WIF), unsigned + signed raw hex, prev scripts,
flags, the expected sighash (32 bytes fed to ECDSA, natural SHA256d
order), the scriptSig, and the DER signature. The type-0 and type-7
vectors are broadcast to regtest node0 and mined, so Core itself
validated those signatures end-to-end; the special-hashtype vectors are
NOT broadcast (SIGHASH_SINGLE/NONE are non-standard — Core refuses to
relay them) and are verified offline by the Rust vector test instead
(legacy_sighash recompute + RFC 6979 re-sign + ecdsa::verify).

The expected sighash is computed HERE (independent Python implementation of
Core's CTransactionSignatureSerializer, develop@458a069) and cross-checked
by the Rust vector test (recompute + RFC6979 re-sign must be byte-identical
to the node-produced signature).
"""
import base64
import hashlib
import json
import os
import subprocess
import struct
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

# The corpus lives with the driver in whatever worktree runs it: derive
# the repo root from the script location (P3-H8: the old hard-coded
# p1-b3 path made regeneration write into the wrong tree).
REPO = Path(__file__).resolve().parents[2]
ENV_JSON = Path(os.environ.get(
    "RAPTOR_LITE_ENV_JSON", str(REPO / "tools" / "regtest" / "regtest-env.json")))
OUT_DIR = REPO / "test-vectors" / "sighash"


def die(msg):
    print("FATAL: %s" % msg, file=sys.stderr)
    sys.exit(1)


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def b58encode(b):
    n = int.from_bytes(b, "big")
    out = ""
    while n > 0:
        n, r = divmod(n, 58)
        out = B58[r] + out
    pad = len(b) - len(b.lstrip(b"\x00"))
    return "1" * pad + out


def b58decode(x):
    n = 0
    for c in x:
        n = n * 58 + B58.index(c)
    b = n.to_bytes((n.bit_length() + 7) // 8 or 1, "big")
    pad = len(x) - len(x.lstrip("1"))
    return b"\x00" * pad + b


def p2pkh_address(h160, version_byte):
    payload = bytes([version_byte]) + h160
    return b58encode(payload + sha256d(payload)[:4])


def txid_display(raw):
    """Display-reversed digest — raptoreumd's RPC txid string (B1 verified
    live: node txid == sha256d(raw)[::-1].hex())."""
    return sha256d(raw)[::-1].hex()


# ---------------------------------------------------------------- RPC ----
class Rpc:
    def __init__(self, host, port, user, pw):
        self.url = "http://%s:%d/" % (host, port)
        self.auth = "Basic " + base64.b64encode(
            ("%s:%s" % (user, pw)).encode()).decode()

    def call(self, method, *params, tries=6, timeout=120):
        body = json.dumps({"jsonrpc": "2.0", "id": 1,
                           "method": method, "params": list(params)}).encode()
        last = None
        for t in range(tries):
            req = urllib.request.Request(
                self.url, data=body, headers={
                    "Authorization": self.auth,
                    "Content-Type": "application/json"})
            try:
                out = json.load(urllib.request.urlopen(req, timeout=timeout))
                if out.get("error") is not None:
                    raise RuntimeError(json.dumps(out["error"]))
                return out["result"]
            except urllib.error.HTTPError as e:
                b = e.read().decode(errors="replace")
                try:
                    j = json.loads(b)
                    if isinstance(j, dict) and j.get("error") is not None:
                        # semantic RPC error — do NOT retry
                        raise RuntimeError("RPC %s: %s" % (method, j["error"]))
                except ValueError:
                    pass
                last = "HTTP %s: %s" % (e.code, b[:300])
                print("  retry %d/%d %s: %s" % (t + 1, tries, method, last))
            except Exception as e:  # noqa: BLE001
                last = "%s: %s" % (type(e).__name__, e)
                print("  retry %d/%d %s: %s" % (t + 1, tries, method, last))
            time.sleep(2 + 2 * t)
        raise RuntimeError("RPC %s failed: %s" % (method, last))


def mock_bump(rpc, envj, secs):
    """Monotonic mocked-clock bump on every node (port of rl_env.mock_bump:
    the mocktime CLI verb re-anchors to tip time and can jump backwards,
    stranding the quorum session). IS relay runs on the mocked clock, so
    every IS-lock wait must move it each poll."""
    tip = rpc.call("getbestblockhash", timeout=30)
    base = rpc.call("getblock", tip, timeout=30)["time"]
    stored = json.loads(ENV_JSON.read_text()) if ENV_JSON.exists() else {}
    last = int(stored.get("mocktime") or 0)
    target = max(base, last) + secs
    host = envj.get("faucet", {}).get("host", "127.0.0.1")
    for n in envj["nodes"]:
        nr = Rpc(host, n["rpc_port"], n["rpc_user"], n["rpc_password"])
        nr.call("setmocktime", target, timeout=30)
    stored["mocktime"] = target
    atomic_write(ENV_JSON, stored)
    return target


def atomic_write(path, obj):
    tmp = Path(str(path) + ".tmp")
    tmp.write_text(json.dumps(obj, indent=2))
    tmp.replace(path)


def rl_env(*args):
    p = subprocess.run(
        [sys.executable, str(REPO / "tools" / "regtest" / "rl_env.py"), *args],
        cwd=REPO, capture_output=True, text=True,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1",
             "RAPTOR_LITE_ENV_JSON": str(ENV_JSON)})
    if p.returncode != 0:
        die("rl_env %r failed (rc=%d)\nstdout:\n%s\nstderr:\n%s"
            % (list(args), p.returncode, p.stdout, p.stderr))
    return p.stdout


# ------------------------------------------------------- tx parsing -----
def read_varint(b, off):
    v = b[off]
    if v < 0xFD:
        return v, off + 1
    if v == 0xFD:
        return struct.unpack_from("<H", b, off + 1)[0], off + 3
    if v == 0xFE:
        return struct.unpack_from("<I", b, off + 1)[0], off + 5
    return struct.unpack_from("<Q", b, off + 1)[0], off + 9


def write_varint(n):
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xfd" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xfe" + struct.pack("<I", n)
    return b"\xff" + struct.pack("<Q", n)


def read_varbytes(b, off):
    n, off = read_varint(b, off)
    return b[off:off + n], off + n


def parse_tx(b):
    (n32bit,) = struct.unpack_from("<I", b, 0)
    version = n32bit & 0xFFFF
    tx_type = (n32bit >> 16) & 0xFFFF
    off = 4
    nv, off = read_varint(b, off)
    vin = []
    for _ in range(nv):
        txid_stored = b[off:off + 32]
        (n,) = struct.unpack_from("<I", b, off + 32)
        off += 36
        script, off = read_varbytes(b, off)
        (seq,) = struct.unpack_from("<I", b, off)
        off += 4
        vin.append({"txid_display": txid_stored[::-1].hex(), "vout": n,
                    "script_sig": script.hex(), "sequence": seq,
                    "txid_stored": txid_stored.hex()})
    no, off = read_varint(b, off)
    vout = []
    for _ in range(no):
        (value,) = struct.unpack_from("<q", b, off)
        off += 8
        script, off = read_varbytes(b, off)
        vout.append({"value": value, "script": script.hex()})
    (locktime,) = struct.unpack_from("<I", b, off)
    off += 4
    extra = b""
    if version == 3 and tx_type != 0:
        extra, off = read_varbytes(b, off)
    return {"n32bit": n32bit, "version": version, "tx_type": tx_type,
            "vin": vin, "vout": vout, "locktime": locktime,
            "extra": extra.hex()}


# ------------------------------------------- sighash preimage (oracle) --
PUSHDATA1, PUSHDATA2, PUSHDATA4 = 0x4C, 0x4D, 0x4E
OP_CODESEPARATOR = 0x61


def script_code(script):
    """SerializeScriptCode: length minus separators, then script with every
    opcode-level OP_CODESEPARATOR removed (0x61 inside push data is data).
    Mirrors Core's GetOp walk (interpreter.cpp, develop@458a069)."""
    out = bytearray()
    pos = 0
    while pos < len(script):
        op = script[pos]
        if op == OP_CODESEPARATOR:  # dropped (the ONLY skipped bytes)
            pos += 1
            continue
        if op <= 0x4B:
            ln = op
        elif op == PUSHDATA1:
            ln = 1 + script[pos + 1]
        elif op == PUSHDATA2:
            ln = 2 + struct.unpack_from("<H", script, pos + 1)[0]
        elif op == PUSHDATA4:
            ln = 4 + struct.unpack_from("<I", script, pos + 1)[0]
        else:
            ln = 0
        out.extend(script[pos:pos + 1 + ln])  # push bytes pass through verbatim
        pos += 1 + ln
    return bytes(out)


def sighash_preimage(tx, input_index, prev_script, flags):
    """CTransactionSignatureSerializer preimage + 4-byte LE flags (RTM fork
    serializes the REAL nLockTime; v3 special txs fold vExtraPayload in).
    Returns the 32-byte digest in natural SHA256d order — the bytes Core
    feeds to secp256k1_ecdsa_verify."""
    acp = bool(flags & 0x80)
    base = flags & 0x1F
    # Core numerics: SIGHASH_ALL=1, SIGHASH_NONE=2, SIGHASH_SINGLE=3.
    single = base == 3
    none = base == 2
    p = parse_tx(tx)
    buf = struct.pack("<I", p["n32bit"])
    inputs = p["vin"]
    n_inputs = 1 if acp else len(inputs)
    buf += write_varint(n_inputs)
    for i in range(n_inputs):
        j = input_index if acp else i
        inp = inputs[j]
        buf += bytes.fromhex(inp["txid_stored"])
        buf += struct.pack("<I", inp["vout"])
        if j != input_index:
            buf += b"\x00"
        else:
            sc = script_code(bytes.fromhex(prev_script))
            buf += write_varint(len(sc)) + sc
        if j != input_index and (single or none):
            buf += b"\x00" * 4
        else:
            buf += struct.pack("<I", inp["sequence"])
    n_outputs = 0 if none else (input_index + 1 if single else len(p["vout"]))
    buf += write_varint(n_outputs)
    for k in range(n_outputs):
        if single and k != input_index:
            # blanked output: Core serializes a DEFAULT CTxOut() whose
            # SetNull leaves nValue = -1 (primitives/transaction.h:150),
            # so the value bytes are ff*8, NOT zero, plus an empty script.
            buf += b"\xff" * 8 + b"\x00"
        else:
            o = p["vout"][k]
            buf += struct.pack("<q", o["value"])
            s = bytes.fromhex(o["script"])
            buf += write_varint(len(s)) + s
    buf += struct.pack("<I", p["locktime"])
    if p["version"] == 3 and p["tx_type"] != 0:
        ex = bytes.fromhex(p["extra"])
        buf += write_varint(len(ex)) + ex
    buf += struct.pack("<I", flags)
    return sha256d(buf)


# ----------------------------------------------------------------- flow --
def sign_with_key(rpc, shell, wif, ht="ALL"):
    # The fork's ParseSighashString (src/core_read.cpp:141) accepts only
    # the SHORT names (ALL / NONE / SINGLE / <base>|ANYONECANPAY) — the
    # legacy "SIGHASH_ALL" spelling is rejected.
    try:
        res = rpc.call("signrawtransactionwithkey", shell, [wif], [], ht)
    except RuntimeError as e:
        if "signrawtransactionwithkey" not in str(e):
            raise
        print("  4-arg form rejected (%s) — retrying 2-arg" % e)
        res = rpc.call("signrawtransactionwithkey", shell, [wif])
    if not res.get("complete"):
        die("signature incomplete: %s" % json.dumps(res.get("errors")))
    return res["hex"]


def broadcast_confirm(rpc, envj, rl_mine, signed_hex, name):
    """Broadcast, assert the node's txid matches the corpus convention, then
    mine one block so ConnectBlock fully validates the signatures."""
    txid_calc = txid_display(bytes.fromhex(signed_hex))
    try:
        v = rpc.call("getrawtransaction", txid_calc, True)
    except RuntimeError:
        v = None
    if v is not None and v.get("blockhash"):
        print("  already confirmed in block %s" % v["blockhash"], flush=True)
        return txid_calc, v["blockhash"]
    if v is None:
        txid_node = rpc.call("sendrawtransaction", signed_hex)
        if txid_node != txid_calc:
            die("%s: node txid %s != computed %s"
                % (name, txid_node, txid_calc))
        print("  broadcast ok: %s" % txid_node, flush=True)
    else:
        print("  already in mempool: %s" % txid_calc, flush=True)
    # IsTxSafeForMining: a tx younger than WAIT_FOR_ISLOCK_TIMEOUT=600s only
    # enters a block once the active quorum has IS-locked it, and quorum
    # signing runs on the mocked clock — so bump the clock while polling.
    deadline = time.monotonic() + 180
    while True:
        v = rpc.call("getrawtransaction", txid_calc, True)
        # break as soon as either mined or IS-locked; the mine below
        # handles a locked-but-unmined tx (no other miner on regtest).
        if v.get("blockhash") or v.get("instantlock") is True:
            break
        if time.monotonic() > deadline:
            die("%s: no InstantSend lock within 180s (tx=%s)"
                % (name, txid_calc))
        mock_bump(rpc, envj, 3)
        time.sleep(0.5)
    if not v.get("blockhash"):
        print("  IS-locked, mining…", flush=True)
        rl_env(*rl_mine)
        v = rpc.call("getrawtransaction", txid_calc, True)
        if not v.get("blockhash"):
            die("%s: tx not in a block after mine: %s" % (name, v))
    print("  confirmed in block %s" % v["blockhash"], flush=True)
    return txid_calc, v["blockhash"]


def split_scriptsig(sig_hex):
    """P2PKH scriptSig = <varint L> <L bytes: DER-sig || hashtype> <0x21>
    <33-byte pubkey>. (No separate hashtype push — that is P2WPKH.)"""
    n = int(sig_hex[0:2], 16)
    if n >= 0xFD:
        die("scriptSig too large for a one-byte varint: %d" % n)
    sig_push = bytes.fromhex(sig_hex[2:2 + 2 * n])
    hashtype = sig_push[-1]
    der = sig_push[:-1].hex()
    tail = bytes.fromhex(sig_hex[2 + 2 * n:])
    if len(tail) != 34 or tail[0] != 0x21:
        die("scriptSig tail is not <0x21><33-byte pubkey>: %s"
            % sig_hex[2 + 2 * n:])
    return der, hashtype, tail[1:].hex()


def known_tx(rpc, signed_hex):
    """True if the node knows this tx (mempool or chain) — resume check."""
    try:
        return rpc.call("getrawtransaction",
                        txid_display(bytes.fromhex(signed_hex)),
                        True) is not None
    except RuntimeError:
        return False


def refresh_utxos(rpc, faucet_addr):
    """Re-list the main faucet's spendable UTXOs (minconf=1). The snapshot
    taken at the top of main() goes stale as soon as a previous vector is
    mined, so each multi-input section re-lists before picking inputs
    (P3-H8: the stale list otherwise re-uses an already-consumed UTXO and
    the signature comes back incomplete)."""
    return [u for u in rpc.call("listunspent")
            if u.get("address") == faucet_addr]


def input_owner(rpc, shell_hex, faucet_addr):
    """Recover (addr, pubkey, spk, wif) of the key that owns the input UTXO
    spent by this shell tx — from the prev tx's output on-chain."""
    p = parse_tx(bytes.fromhex(shell_hex))
    vin = p["vin"][0]
    v = rpc.call("getrawtransaction", vin["txid_display"], True)
    out = v["vout"][vin["vout"]]
    spk = out["scriptPubKey"]
    spk_hex = spk["hex"] if isinstance(spk, dict) else spk
    addr = out.get("address")
    if addr is None:  # regtest P2PKH: same version byte as the main faucet
        assert spk_hex[:6] == "76a914", "not P2PKH: %s" % spk_hex
        ver = b58decode(faucet_addr)[0]
        addr = p2pkh_address(bytes.fromhex(spk_hex)[3:23], ver)
    info = rpc.call("getaddressinfo", addr)
    return addr, info["pubkey"], spk_hex, rpc.call("dumpprivkey", addr)


def main():
    if not ENV_JSON.exists():
        die("no %s — regtest env must be up" % ENV_JSON)
    envj = json.loads(ENV_JSON.read_text())
    f = envj["faucet"]
    rpc = Rpc(f["host"], f["rpc_port"], f["rpc_user"], f["rpc_password"])
    commit = envj.get("pinned_commit", "unknown")
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    utxos = rpc.call("listunspent")
    # The faucet wallet holds several addresses (getnewaddress destinations
    # accumulate); the MAIN faucet is the one carrying the largest UTXO
    # balance. Everything below signs with THAT key.
    groups = {}
    for u in utxos:
        g = groups.setdefault(u["address"], {"total": 0.0, "n": 0})
        g["total"] += u["amount"]
        g["n"] += 1
    faucet_addr = max(groups, key=lambda a: (groups[a]["total"], groups[a]["n"]))
    mine = [u for u in utxos if u["address"] == faucet_addr]
    big = max(mine, key=lambda u: u["amount"])
    print("faucet wallet: %d addr(s), main=%s (%.8f RTM in %d utxo)"
          % (len(groups), faucet_addr, groups[faucet_addr]["total"],
             groups[faucet_addr]["n"]), flush=True)

    info = rpc.call("getaddressinfo", faucet_addr)
    faucet_pubkey = info["pubkey"]
    spk = info["scriptPubKey"]
    faucet_spk = spk["hex"] if isinstance(spk, dict) else spk
    wif = rpc.call("dumpprivkey", faucet_addr)
    print("faucet %s (pubkey %s…)" % (faucet_addr, faucet_pubkey[:16]), flush=True)

    vectors = []

    # --------------------------------------------------- shared helpers --
    def finalize(name, ck, rec, shell, signed):
        """Checkpoint the pair, confirm on-chain, write the vector file."""
        if signed not in ("done",):
            ck.write_text(json.dumps({"unsigned_raw_hex": shell,
                                      "signed_raw_hex": signed}))
            txid, blk = broadcast_confirm(rpc, envj, ["mine", "1"],
                                          signed, name)
            rec["txid"] = txid
            rec["confirmed_in_block"] = blk
        path = OUT_DIR / name
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(rec, indent=1) + "\n")
        tmp.replace(path)
        print("wrote %s (txid=%s, sighash=%s…)"
              % (path, rec["txid"], rec["expected_sighash"][:16]), flush=True)

    def common_rec(source, wif, pubkey, p, flags, in_spk, dh, der, sig_ht):
        return {
            "source": source,
            "captured_at": datetime.now(timezone.utc).strftime(
                "%Y-%m-%dT%H:%M:%SZ"),
            "network": "regtest",
            "node_commit": commit,
            "private_key_wif": wif,
            "public_key_hex": pubkey,
            "unsigned_raw_hex": None,   # filled by caller
            "signed_raw_hex": None,
            "version": p["version"],
            "tx_type": p["tx_type"],
            "nlocktime": p["locktime"],
            "extra_payload_hex": p["extra"],
            "num_inputs": len(p["vin"]),
            "signing_input_index": 0,
            "prev_script_0": in_spk,
            "inputs": [{"txid": v["txid_display"], "vout": v["vout"],
                        "prev_script_hex": in_spk if i == 0 else None}
                       for i, v in enumerate(p["vin"])],
            "outputs": p["vout"],
            "flags": flags,
            "hashtype": flags,
            "expected_sighash": bytes(reversed(dh)).hex(),  # stored order = as_bytes()
            "signature_hashtype_byte": sig_ht,
            "produced_signature_der_hex": der,
            "script_sig_hex": p["vin"][0]["script_sig"],
        }

    # --------------------------------------------------- type 0 (single)
    print("== type 0: normal payment ==", flush=True)
    ck0 = OUT_DIR / ".ckpt_type0.json"
    signed0 = shell0 = None
    if ck0.exists():
        ck = json.loads(ck0.read_text())
        if ck["signed_raw_hex"] in rpc.call("getrawmempool") or known_tx(
                rpc, ck["signed_raw_hex"]):
            print("  resuming from checkpoint", flush=True)
            signed0, shell0 = ck["signed_raw_hex"], ck["unsigned_raw_hex"]
    if signed0 is None:
        dest = rpc.call("getnewaddress")
        amt = round(big["amount"] - 0.0001, 8)
        shell0 = rpc.call("createrawtransaction",
                          [{"txid": big["txid"], "vout": big["vout"]}],
                          {dest: amt})
        signed0 = sign_with_key(rpc, shell0, wif)
    p0 = parse_tx(bytes.fromhex(signed0))
    dh0 = sighash_preimage(bytes.fromhex(shell0), 0, faucet_spk, 1)
    der0, ht0, pub0 = split_scriptsig(p0["vin"][0]["script_sig"])
    assert ht0 == 1 and pub0 == faucet_pubkey
    rec0 = common_rec(
        "createrawtransaction + signrawtransactionwithkey(WIF from "
        "dumpprivkey) + sendrawtransaction + mine 1 (faucet wallet, "
        "regtest node0, raptoreumd develop@%s)" % commit,
        wif, faucet_pubkey, p0, 1, faucet_spk, dh0, der0, ht0)
    rec0.update({"unsigned_raw_hex": shell0, "signed_raw_hex": signed0})
    finalize("type0_normal.json", ck0, rec0, shell0, signed0)
    vectors.append("type0_normal.json")

    # ----------------------------------------------- type 0 (multi-input)
    print("== type 0: two-input payment ==", flush=True)
    ck0m = OUT_DIR / ".ckpt_type0_multi.json"
    signed0m = shell0m = None
    if ck0m.exists():
        ck = json.loads(ck0m.read_text())
        if ck["signed_raw_hex"] in rpc.call("getrawmempool") or known_tx(
                rpc, ck["signed_raw_hex"]):
            print("  resuming from checkpoint", flush=True)
            signed0m, shell0m = ck["signed_raw_hex"], ck["unsigned_raw_hex"]
    if signed0m is None:
        # both inputs must be main-faucet-owned: single WIF signs them
        tops = sorted(refresh_utxos(rpc, faucet_addr),
                      key=lambda u: u["amount"], reverse=True)[:2]
        if len(tops) < 2:
            die("main faucet has <2 utxos for the multi-input vector")
        dest = rpc.call("getnewaddress")
        amt = round(sum(u["amount"] for u in tops) - 0.0001, 8)
        shell0m = rpc.call("createrawtransaction",
                           [{"txid": u["txid"], "vout": u["vout"]}
                            for u in tops],
                           {dest: amt})
        signed0m = sign_with_key(rpc, shell0m, wif)
    p0m = parse_tx(bytes.fromhex(signed0m))
    assert len(p0m["vin"]) == 2
    dh0m = sighash_preimage(bytes.fromhex(shell0m), 0, faucet_spk, 1)
    der0m, ht0m, pub0m = split_scriptsig(p0m["vin"][0]["script_sig"])
    assert ht0m == 1 and pub0m == faucet_pubkey
    rec0m = common_rec(
        "createrawtransaction (TWO faucet UTXOs) + "
        "signrawtransactionwithkey(WIF from dumpprivkey) + "
        "sendrawtransaction + mine 1 (regtest node0, raptoreumd "
        "develop@%s); signing_input_index=0 so input 1's empty scriptSig "
        "and real sequence enter the preimage" % commit,
        wif, faucet_pubkey, p0m, 1, faucet_spk, dh0m, der0m, ht0m)
    rec0m["prev_script_1"] = faucet_spk
    rec0m["inputs"][1]["prev_script_hex"] = faucet_spk
    rec0m.update({"unsigned_raw_hex": shell0m, "signed_raw_hex": signed0m})
    finalize("type0_multi_input.json", ck0m, rec0m, shell0m, signed0m)
    vectors.append("type0_multi_input.json")

    # ------------------------------------------------------- type 7 (x2)
    for tag, maturity, fut_amt in (("", 10, 1.0), ("2", 5, 2.0)):
        want = round(fut_amt + 0.000256, 8)
        print("== type 7%s: CFutureTx (maturity=%d, amount=%s) =="
              % (tag, maturity, fut_amt), flush=True)
        fut_addr = rpc.call("getnewaddress")
        u7 = next((x for x in rpc.call("listunspent")
                   if abs(x["amount"] - want) < 1e-8
                   and x.get("address", "") == fut_addr), None)
        ck7 = OUT_DIR / (".ckpt_type7%s.json" % tag)
        signed7 = shell7 = None
        if ck7.exists():
            ck = json.loads(ck7.read_text())
            if ck["signed_raw_hex"] in rpc.call("getrawmempool") or known_tx(
                    rpc, ck["signed_raw_hex"]):
                print("  resuming from checkpoint", flush=True)
                signed7, shell7 = (ck["signed_raw_hex"],
                                   ck["unsigned_raw_hex"])
        if signed7 is None:
            if u7 is None:
                print("  funding dedicated %.8f UTXO …" % want, flush=True)
                fund_tx = rpc.call("sendtoaddress", fut_addr, want)
                deadline = time.monotonic() + 180
                locked = False
                while time.monotonic() < deadline:
                    v = rpc.call("getrawtransaction", fund_tx, True)
                    if v.get("instantlock") is True:
                        locked = True
                        break
                    mock_bump(rpc, envj, 3)
                    time.sleep(0.5)
                if not locked:
                    die("funding tx %s not IS-locked within 180s" % fund_tx)
                rl_env("mine", "1")
                u7 = next((x for x in rpc.call("listunspent")
                           if abs(x["amount"] - want) < 1e-8), None)
                if u7 is None:
                    die("funded UTXO %s not spendable" % fund_tx)
            shell7 = rpc.call("createrawtransaction",
                              [{"txid": u7["txid"], "vout": u7["vout"]}],
                              {fut_addr: {"future_maturity": maturity,
                                          "future_locktime": -1,
                                          "future_amount": fut_amt}})
            # input owner's key != main faucet key in general → whole wallet
            res = rpc.call("signrawtransactionwithwallet", shell7)
            if not res.get("complete"):
                die("wallet signature incomplete: %s"
                    % json.dumps(res.get("errors")))
            signed7 = res["hex"]
        p7 = parse_tx(bytes.fromhex(signed7))
        assert p7["version"] == 3 and p7["tx_type"] == 7
        assert p7["extra"], "type-7 tx must carry an extra payload"
        in_addr, in_pubkey, in_spk, wif7 = input_owner(rpc, shell7,
                                                       faucet_addr)
        dh7 = sighash_preimage(bytes.fromhex(shell7), 0, in_spk, 1)
        der7, ht7, pub7 = split_scriptsig(p7["vin"][0]["script_sig"])
        assert ht7 == 1 and pub7 == in_pubkey
        rec7 = common_rec(
            "createrawtransaction (per-output future_* fields: "
            "future_maturity=%d, future_locktime=-1, future_amount=%s) + "
            "signrawtransactionwithwallet + sendrawtransaction + mine 1 "
            "(regtest node0, raptoreumd develop@%s); the %.8f input covers "
            "the future amount + the spork-22 special-tx fee exactly"
            % (maturity, fut_amt, commit, want),
            wif7, in_pubkey, p7, 1, in_spk, dh7, der7, ht7)
        rec7.update({"unsigned_raw_hex": shell7, "signed_raw_hex": signed7})
        finalize("type7_future%s.json" % tag, ck7, rec7, shell7, signed7)
        vectors.append("type7_future%s.json" % tag)

    # ---------------------------------- special hashtypes (P3-H8: F8) ----
    # 2-in/2-out shells signed with SINGLE / NONE / ALL|ANYONECANPAY. These
    # are NOT broadcast or mined: SIGHASH_SINGLE and SIGHASH_NONE txs are
    # non-standard (Core refuses to relay them), so the acceptance oracle is
    # offline — the Rust vector test recomputes legacy_sighash, re-signs
    # byte-identical (RFC 6979), and runs ecdsa::verify on each recording.
    # Both inputs are main-faucet-owned, so the one WIF signs every input;
    # `signing_input_index` picks which input's digest + signature to
    # record (1 for SINGLE/NONE — the signed input is NOT the first; 0 for
    # ACP, whose preimage carries only that input).
    print("== special hashtypes: 2-in/2-out ==", flush=True)
    spec_tops = sorted(refresh_utxos(rpc, faucet_addr),
                       key=lambda u: u["amount"], reverse=True)[:2]
    if len(spec_tops) < 2:
        die("main faucet has <2 utxos for the special-hashtype vectors")
    spec_total = sum(u["amount"] for u in spec_tops)
    spec_amt1 = round(spec_total * 0.4, 8)
    spec_amt2 = round(spec_total - spec_amt1 - 0.0001, 8)
    # (file, ParseSighashString name, wire hashtype, recorded input index)
    for fname, ht_name, wire_ht, idx in (
            ("single_2in_2out.json", "SINGLE", 3, 1),
            ("none_2in_2out.json", "NONE", 2, 1),
            ("all_acp_2in_2out.json", "ALL|ANYONECANPAY", 0x81, 0)):
        print("== %s (%s) ==" % (fname, ht_name), flush=True)
        dest1 = rpc.call("getnewaddress")
        dest2 = rpc.call("getnewaddress")
        shell = rpc.call("createrawtransaction",
                         [{"txid": u["txid"], "vout": u["vout"]}
                          for u in spec_tops],
                         {dest1: spec_amt1, dest2: spec_amt2})
        res = rpc.call("signrawtransactionwithkey", shell, [wif], [], ht_name)
        if not res.get("complete"):
            die("%s: signature incomplete: %s"
                % (fname, json.dumps(res.get("errors"))))
        signed = res["hex"]
        p = parse_tx(bytes.fromhex(signed))
        assert len(p["vin"]) == 2 and len(p["vout"]) == 2, \
            "%s: expected 2-in/2-out, got %d-in/%d-out" % (
                fname, len(p["vin"]), len(p["vout"]))
        dh = sighash_preimage(bytes.fromhex(shell), idx, faucet_spk, wire_ht)
        der, sig_ht, pub = split_scriptsig(p["vin"][idx]["script_sig"])
        assert sig_ht == wire_ht and pub == faucet_pubkey, \
            "%s: hashtype/pubkey mismatch (ht=%s)" % (fname, hex(sig_ht))
        rec = common_rec(
            "createrawtransaction (TWO faucet UTXOs → 2 fresh outputs) + "
            "signrawtransactionwithkey(WIF from dumpprivkey, %s) — NOT "
            "broadcast (non-standard sighash); verified offline by the "
            "Rust vector test (regtest node0, raptoreumd develop@%s)"
            % (ht_name, commit),
            wif, faucet_pubkey, p, wire_ht, faucet_spk, dh, der, sig_ht)
        rec["signing_input_index"] = idx
        # both inputs are main-faucet-owned: same scriptPubKey for each
        rec["prev_script_1"] = faucet_spk
        rec["inputs"][1]["prev_script_hex"] = faucet_spk
        rec.update({"unsigned_raw_hex": shell, "signed_raw_hex": signed,
                    "txid": None, "confirmed_in_block": None})
        path = OUT_DIR / fname
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(rec, indent=1) + "\n")
        tmp.replace(path)
        print("wrote %s (sighash=%s…)"
              % (path, rec["expected_sighash"][:16]), flush=True)
        vectors.append(fname)

    for cp in (OUT_DIR / ".ckpt_type0.json", OUT_DIR / ".ckpt_type0_multi.json",
               OUT_DIR / ".ckpt_type7.json", OUT_DIR / ".ckpt_type72.json"):
        if cp.exists():
            cp.unlink()
    print("done: %d vectors" % len(vectors), flush=True)


if __name__ == "__main__":
    main()
