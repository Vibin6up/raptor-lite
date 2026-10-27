#!/usr/bin/env python3
"""P1-B1 vector capture driver — tx types 7/8/9/10 + asset transfer.

Precondition: the P0-05 regtest env is UP (`cargo xtask regtest up`, or
`python3 tools/regtest/rl_env.py up`). The asset verbs first mine the chain
to ASSET_CHAIN_HEIGHT (Round Voting), so the first run takes a few minutes.

Captures into test-vectors/tx/ (format matches the P0-07 corpus — see
type0_normal.json):

  type7_future.json      CFutureTx — `createrawtransaction` per-output
                         future_* fields (rl_env has no futures verb), signed
                         by the faucet wallet and broadcast.
  type8_newasset.json    CNewAssetTx — `rl_env create-asset`
  type9_updateasset.json CUpdateAssetTx — faucet RPC `updateasset`
  type10_mintasset.json  CMintAssetTx — `rl_env mint-asset`
  asset_transfer.json    type-0 tx with a CAssetTransfer script —
                         `rl_env send-asset`

Each file records: source, captured_at, txid, raw_hex, parsed
(+ inputs_hash for type 7 — `CalcTxInputsHash` over the vin list).
The txid is the display-reversed SHA256d of the raw bytes — the exact string
`raptoreumd` reports via RPC (verified live 2026-10-27 against
develop@458a069: node txid == sha256d(raw)[::-1].hex()); this script fails
loudly if the computed value ever diverges from the node's.

Usage:
  p1b1_vectors.py run [--only 7] [--skip-assets]
"""
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "vectors"))
import p2p_capture as cp  # noqa: E402
sys.path.insert(0, str(REPO / "tools" / "regtest"))
import rl_env as rle  # noqa: E402

ENV_JSON = REPO / "tools" / "regtest" / "regtest-env.json"
OUT_DIR = REPO / "test-vectors" / "tx"
ASSET_NAME = "RLVECP1B1"
COMMIT = ""


def die(msg):
    print("FATAL: %s" % msg, file=sys.stderr)
    sys.exit(1)


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def txid_of(raw):
    """Display-reversed digest — raptoreumd's RPC txid string."""
    return sha256d(raw)[::-1].hex()


def inputs_hash_display(parsed):
    """CalcTxInputsHash (spec 04 §3.5): SHA256d over every prevout —
    32-byte txid (wire/storage order) + u32 LE vout — display-reversed."""
    buf = b""
    for v in parsed.get("vin", []):
        buf += bytes.fromhex(v["txid"])[::-1]  # stored -> display-reversed
        buf += v["n"].to_bytes(4, "little")
    return sha256d(buf)[::-1].hex()


class Rpc:
    def __init__(self, host, port, user, pw):
        self.url = "http://%s:%d/" % (host, port)
        self.auth = "Basic " + base64.b64encode(
            ("%s:%s" % (user, pw)).encode()).decode()

    def call(self, method, *params, tries=6, timeout=60):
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
                body = e.read().decode(errors="replace")
                # This fork answers JSON-RPC errors with HTTP 500: parse the
                # body; a JSON-RPC error is semantic (no retry), anything
                # else is a transport hiccup (retry).
                try:
                    j = json.loads(body)
                    if isinstance(j, dict) and j.get("error") is not None:
                        raise RuntimeError(
                            "RPC %s error: %s" % (method, json.dumps(j["error"])))
                except ValueError:
                    pass
                last = "HTTP %s: %s" % (e.code, body[:300])
                print("  retry %d/%d %s: %s" % (t + 1, tries, method, last))
            except Exception as e:  # noqa: BLE001 — surface on final attempt
                last = "%s: %s" % (type(e).__name__, e)
                print("  retry %d/%d %s: %s" % (t + 1, tries, method, last))
            time.sleep(2 + 2 * t)
        raise RuntimeError("RPC %s failed: %s" % (method, last))


def rl_env(*args):
    p = subprocess.run(
        [sys.executable, str(REPO / "tools" / "regtest" / "rl_env.py"), *args],
        cwd=REPO, capture_output=True, text=True,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"})
    if p.returncode != 0:
        die("rl_env %r failed (rc=%d)\nstdout:\n%s\nstderr:\n%s"
            % (list(args), p.returncode, p.stdout, p.stderr))
    return p.stdout


def rl_env_txid(*args):
    out = rl_env(*args)
    # `create-asset ok txid=<64-hex>` / `send-asset ok txid={'txid': '<64-hex>'}`
    # — take the LAST 64-hex token in the output (asset ids appear earlier in
    # the echoed argv line; the txid is always last).
    m = re.findall(r"[0-9a-f]{64}", out)
    if not m:
        die("rl_env %r: no txid in output:\n%s" % (list(args), out))
    return m[-1], out


def main():
    global COMMIT
    if not ENV_JSON.exists():
        die("regtest env not up: run `cargo xtask regtest up` first")
    envj = json.loads(ENV_JSON.read_text())
    COMMIT = envj.get("pinned_commit", "unknown")
    f = envj["faucet"]
    rpc = Rpc(f["host"], f["rpc_port"], f["rpc_user"], f["rpc_password"])

    only = None
    skip_assets = False
    rest = sys.argv[1:]
    if rest and rest[0] == "run":
        rest = rest[1:]
    for i, a in enumerate(rest):
        if a == "--only":
            only = set(rest[i + 1].split(","))
        elif a == "--skip-assets":
            skip_assets = True
    if only is None:
        only = {"7", "8", "9", "10", "asset"}

    if {"8", "9", "10", "asset"} & only:
        # Bootstrap: fresh signing quorum + asset gates. Idempotent; when
        # the chain is below ASSET_CHAIN_HEIGHT it mines to it in DKG-session
        # batches with mock-clock bumps, leaving a quorum that can IS-lock
        # immediately afterwards. Skip it for types 7/8-free captures on a
        # fresh env: the startup quorum is the one that signs.
        # The node can be briefly busy right after a big mining batch
        # (500s on plain RPC) — retry the bootstrap rather than dying.
        for attempt in range(3):
            try:
                rle.ensure_assets_ready(rle.require_env_json())
                break
            except Exception as e:  # noqa: BLE001
                if attempt == 2:
                    raise
                print("  bootstrap retry %d: %s" % (attempt + 1, e), flush=True)
                time.sleep(10)

    def wait_islock(txid, timeout=180):
        # IS relay runs on the mocked clock: advance it each poll, as
        # rl_env.cmd_fund does — via the MONOTONIC mock_bump (the CLI
        # `mocktime` verb re-anchors to the tip block time and can jump
        # the clock backwards, stranding relays outside the quorum's
        # signing session).
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            v = rpc.call("getrawtransaction", txid, True)
            if v.get("instantlock") is True:
                return v
            rle.mock_bump(rle.require_env_json(), 3)
            time.sleep(0.5)
        die("no InstantSend lock within %ds for %s" % (timeout, txid))

    def capture(name, source, txid_node, extra=None):
        v = rpc.call("getrawtransaction", txid_node, True)
        raw = bytes.fromhex(v["hex"])
        txid = txid_of(raw)
        if txid != txid_node:
            die("txid mismatch for %s: computed %s vs node %s"
                % (name, txid, txid_node))
        doc = {
            "source": source,
            "captured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "txid": txid,
            "raw_hex": raw.hex(),
            "parsed": cp.parse_tx(raw),
        }
        if extra:
            doc.update(extra)
        path = OUT_DIR / name
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(doc, indent=1) + "\n")
        tmp.replace(path)
        print("wrote %s (txid=%s)" % (name, txid), flush=True)
        return doc

    # ------------------------------------------------------------------ 7
    if "7" in only:
        # CFutureTx: ftx.fee is set to getFutureFees() by ConstructTransaction
        # (rawtransaction_util.cpp), and checkSpecialTxFee rejects the tx when
        # the real coin fee differs (spork 22 enabled), so the single input
        # must equal future_amount + the spork-22 fee exactly: we fund a
        # dedicated UTXO of 1.000256 RTM first.
        print("== type 7: CFutureTx ==")
        FUT_AMT = 1.0
        FEE = 0.000256  # SPORK_22_SPECIAL_TX_FEE = 25600 base units
        fut_addr = rpc.call("getnewaddress")
        utxos = rpc.call("listunspent")
        u = next((x for x in utxos if abs(x["amount"] - (FUT_AMT + FEE)) < 1e-8), None)
        if u is None:
            fund_txid = rpc.call("sendtoaddress", fut_addr, round(FUT_AMT + FEE, 8))
            wait_islock(fund_txid)
            rl_env("mine", "1")
            utxos = rpc.call("listunspent")
            u = next((x for x in utxos
                      if abs(x["amount"] - (FUT_AMT + FEE)) < 1e-8), None)
            if u is None:
                die("funded UTXO %s not spendable (utxos: %s)" % (fund_txid, utxos))
        shell = rpc.call("createrawtransaction",
                         [{"txid": u["txid"], "vout": u["vout"]}],
                         {fut_addr: {"future_maturity": 10,
                                     "future_locktime": -1,
                                     "future_amount": FUT_AMT}})
        signed = rpc.call("signrawtransactionwithwallet", shell)["hex"]
        txid = rpc.call("sendrawtransaction", signed)
        wait_islock(txid)
        capture(
            "type7_future.json",
            "createrawtransaction (per-output future_* fields) + "
            "signrawtransactionwithwallet + sendrawtransaction (faucet wallet, node0); "
            "getrawtransaction %s on regtest node0 (raptoreumd develop@%s)"
            % (txid, COMMIT),
            txid,
            extra={"inputs_hash": inputs_hash_display(cp.parse_tx(bytes.fromhex(signed)))},
        )

    # ------------------------------------------------------------------ 8
    if skip_assets or not ({"8", "9", "10", "asset"} & only):
        pass
    else:
        # ---------------------------------------------------------- 8
        if "8" in only:
            print("== type 8: CNewAssetTx (mines to ASSET_CHAIN_HEIGHT first) ==")
            txid, out = rl_env_txid(
                "create-asset", ASSET_NAME, "--maxmint", "1000", "--decimals", "2")
            wait_islock(txid)
            capture(
                "type8_newasset.json",
                "rl_env create-asset %s --maxmint 1000 --decimals 2 (faucet wallet, node0); "
                "getrawtransaction %s on regtest node0 (raptoreumd develop@%s)"
                % (ASSET_NAME, txid, COMMIT),
                txid,
            )
        # ---------------------------------------------------------- 9
        if "9" in only:
            print("== type 9: CUpdateAssetTx ==")
            res = rpc.call("updateasset", {"name": ASSET_NAME, "maxMintCount": 500})
            txid = res.get("txid") if isinstance(res, dict) else res
            wait_islock(txid)
            capture(
                "type9_updateasset.json",
                "updateasset {'name': '%s', 'maxMintCount': 500} (faucet wallet, node0); "
                "getrawtransaction %s on regtest node0 (raptoreumd develop@%s)"
                % (ASSET_NAME, txid, COMMIT),
                txid,
            )
            # Confirm the update tx: while an asset update/mint tx sits in
            # the mempool, further asset mutations are rejected
            # ("Asset mint or update tx exist on mempool").
            rl_env("mine", "1")
        # --------------------------------------------------------- 10
        if "10" in only:
            print("== type 10: CMintAssetTx ==")
            la = rpc.call("listassets")  # {name: {"Asset_Id": "<64-hex>"}}
            entry = la.get(ASSET_NAME) if isinstance(la, dict) else None
            if not entry:
                die("asset %s not found in listassets: %s" % (ASSET_NAME, la))
            asset_id = entry.get("Asset_Id") or next(
                (v for v in entry.values() if isinstance(v, str) and len(v) == 64), None)
            if not asset_id:
                die("no 64-hex asset id in %s" % entry)
            txid, _ = rl_env_txid("mint-asset", asset_id)
            wait_islock(txid)
            capture(
                "type10_mintasset.json",
                "rl_env mint-asset %s (faucet wallet, node0); getrawtransaction %s on "
                "regtest node0 (raptoreumd develop@%s)" % (asset_id, txid, COMMIT),
                txid,
            )
        # ----------------------------------------------------- asset
        if "asset" in only:
            print("== asset transfer (type 0 + CAssetTransfer script) ==")
            la = rpc.call("listassets")  # {name: {"Asset_Id": "<64-hex>"}}
            entry = la.get(ASSET_NAME) if isinstance(la, dict) else None
            if not entry:
                die("asset %s not found in listassets: %s" % (ASSET_NAME, la))
            asset_id = entry.get("Asset_Id") or next(
                (v for v in entry.values() if isinstance(v, str) and len(v) == 64), None)
            if not asset_id:
                die("no 64-hex asset id in %s" % entry)
            dest = rpc.call("getnewaddress")
            txid, _ = rl_env_txid("send-asset", asset_id, "1.5", dest)
            wait_islock(txid)
            capture(
                "asset_transfer.json",
                "rl_env send-asset %s 1.5 %s (faucet wallet, node0); getrawtransaction %s "
                "on regtest node0 (raptoreumd develop@%s)" % (asset_id, dest, txid, COMMIT),
                txid,
            )

    print("done.")


if __name__ == "__main__":
    main()
