#!/usr/bin/env python3
"""P4-B1-1V vector capture driver — a type-7 future with a real futures fee.

Precondition: this tree's regtest env is UP (`cargo xtask regtest up`). The
env json (``tools/regtest/regtest-env.json``) is never committed; this driver
reads it directly.

What it does:
  1. Sets ``SPORK_22_SPECIAL_TX_FEE = 25700`` on node0 (which holds the
     regtest spork key and signs the update) and waits for every node to
     agree. 25700 = 0x6464, so Core's ``getFutureFees()``
     (``src/future/fee.cpp:14-20``, ``sporkValue & 0xff``) yields the low
     byte 0x64 = **100 whole RTM** — a non-zero futures fee (the harness
     default is 25600 = 0x6400, whose low byte is 0).
  2. Sends 1 RTM from the faucet wallet via
     ``sendtoaddress <addr> 1 {"future_maturity":10,"future_locktime":-1}``,
     which the wallet builds as a type-7 (``rpcwallet.cpp:409``) and folds
     the special fee into the coin-selection target (``wallet.cpp:4268``).
  3. Waits for the InstantSend lock (a special tx only mines once IS-locked)
     and for node1 to see the tx in its mempool, then mines one block.
  4. Records the confirmed tx into
     ``test-vectors/futures/type7_future_fee.json`` as
     ``{source, captured_at, txid, raw_hex,
        prevouts: [{txid, vout, value, script_pubkey}],
        future: <decoded CFutureTx>,
        fee_split: {special, miner}}``
     where ``special = fee × COIN`` (the spork-22 futures fee) and
     ``miner = inputs − outputs − special`` (``checkSpecialTxFee`` requires
     the remainder be ≥ 0; ``src/consensus/tx_verify.cpp:44-70``).

Usage:
  futures_vector.py run
"""
import base64
import hashlib
import json
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from decimal import Decimal
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "regtest"))
import rl_env as rle  # noqa: E402

ENV_JSON = REPO / "tools" / "regtest" / "regtest-env.json"
OUT_DIR = REPO / "test-vectors" / "futures"
SPORK22 = 25700  # low byte 0x64 = 100 -> futures fee 100 RTM
COIN = 100_000_000
MATURE = 10
LOCKTIME = -1
PAY_AMT = 1.0


def die(msg):
    print("FATAL: %s" % msg, file=sys.stderr)
    sys.exit(1)


def sha256d(b):
    return hashlib.sha256(hashlib.sha256(b).digest()).digest()


def txid_of(raw):
    """Display-reversed digest — raptoreumd's RPC txid string."""
    return sha256d(raw)[::-1].hex()


class Rpc:
    def __init__(self, host, port, user, pw):
        self.url = "http://%s:%d/" % (host, port)
        self.auth = "Basic " + base64.b64encode(
            ("%s:%s" % (user, pw)).encode()).decode()

    def call(self, method, *params, timeout=60):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method,
                           "params": list(params)}).encode()
        req = urllib.request.Request(
            self.url, data=body, headers={
                "Authorization": self.auth,
                "Content-Type": "application/json"})
        try:
            out = json.load(urllib.request.urlopen(req, timeout=timeout))
        except urllib.error.HTTPError as e:
            b = e.read().decode(errors="replace")
            try:
                j = json.loads(b)
                if isinstance(j, dict) and j.get("error") is not None:
                    raise RuntimeError(
                        "RPC %s error: %s" % (method, json.dumps(j["error"])))
            except ValueError:
                pass
            raise RuntimeError("RPC %s HTTP %s: %s" % (method, e.code, b[:300]))
        if out.get("error") is not None:
            raise RuntimeError("RPC %s error: %s" % (method, json.dumps(out["error"])))
        return out["result"]


def parse_special_tx(raw):
    """Decode a version-3 special tx: ``n32bitVersion`` (version | type<<16),
    ``vin``, ``vout``, ``nLockTime``, then ``vExtraPayload`` (var-bytes) — the
    layout ``rl-primitives::tx::RawTx`` uses (payload last)."""
    i = 0

    def rd(n):
        nonlocal i
        b = raw[i:i + n]
        i += n
        return b

    n32 = int.from_bytes(rd(4), "little")
    version = n32 & 0xFFFF
    tx_type = (n32 >> 16) & 0xFFFF
    vins = []
    for _ in range(rd(1)[0]):
        t = rd(32)
        vo = int.from_bytes(rd(4), "little")
        sl = rd(1)[0]
        ss = rd(sl)
        sq = int.from_bytes(rd(4), "little")
        vins.append({"txid": t[::-1].hex(), "vout": vo,
                     "script_sig": ss.hex(), "sequence": sq})
    vouts = []
    for _ in range(rd(1)[0]):
        val = int.from_bytes(rd(8), "little")
        sl = rd(1)[0]
        spk = rd(sl)
        vouts.append({"value_sat": val, "script_pub_key": spk.hex()})
    lock_time = int.from_bytes(rd(4), "little")
    payload = b""
    if version == 3 and tx_type != 0:
        pl = rd(1)[0]
        payload = rd(pl)
    if i != len(raw):
        die("special tx parse: consumed %d of %d bytes" % (i, len(raw)))
    return {"version": version, "type": tx_type, "vin": vins, "vout": vouts,
            "lock_time": lock_time, "extra_payload": payload.hex()}


def parse_future_payload(payload_hex):
    """Decode the 84-byte ``CFutureTx`` payload (spec 05 §3.5 order)."""
    p = bytes.fromhex(payload_hex)
    i = 0

    def rd(n):
        nonlocal i
        b = p[i:i + n]
        i += n
        return b

    version = int.from_bytes(rd(2), "little")
    maturity = int.from_bytes(rd(4), "little", signed=True)
    lock_time = int.from_bytes(rd(4), "little", signed=True)
    lock_output_index = int.from_bytes(rd(2), "little")
    fee = int.from_bytes(rd(2), "little")  # whole RTM
    updatable = rd(1)[0] != 0
    ex_chain_type = int.from_bytes(rd(2), "little")
    ext_script = rd(rd(1)[0])
    ext_txid = rd(32)
    ext_conf = int.from_bytes(rd(2), "little")
    inputs_hash = rd(32)
    if i != len(p):
        die("future payload parse: consumed %d of %d" % (i, len(p)))
    return {"version": version, "maturity": maturity, "lock_time": lock_time,
            "lock_output_index": lock_output_index, "fee": fee,
            "updatable_by_destination": updatable, "ex_chain_type": ex_chain_type,
            "external_payout_script": ext_script.hex(),
            "external_txid": ext_txid[::-1].hex(),
            "external_confirmations": ext_conf,
            "inputs_hash": inputs_hash[::-1].hex()}


def set_spork22(envj):
    # A spork message is accepted by peers only if its nTimeSigned is STRICTLY
    # newer than the stored one for the same id+signer; the env clock is frozen
    # after `up`, so advance it first (mirrors rl_env.cmd_spork).
    rle.mock_bump(envj, 1)
    rle.faucet_rpc(envj, "spork", "SPORK_22_SPECIAL_TX_FEE", SPORK22)
    rle.all_nodes_agree(envj, "spork", ("show",), label="spork 22")
    for n in envj["nodes"]:
        show = rle.rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"],
                       "spork", "show", timeout=20)
        got = show.get("SPORK_22_SPECIAL_TX_FEE")
        if got != SPORK22:
            die("node %s reports SPORK_22=%r (want %d)"
                % (n.get("idx"), got, SPORK22))
    print("spork 22 = %d agreed on all %d nodes"
          % (SPORK22, len(envj["nodes"])), flush=True)


def wait_islock(rpc0, envj, txid, timeout=180):
    # IS relay runs on the mocked clock: advance it each poll (rl_env.mine_until_confirmed).
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if rpc0.call("getrawtransaction", txid, True).get("instantlock") is True:
                return
        except Exception:  # noqa: BLE001 — not yet known to the node: keep polling
            pass
        rle.mock_bump(envj, 3)
        time.sleep(0.5)
    die("no InstantSend lock within %ds for %s" % (timeout, txid))


def main():
    if not ENV_JSON.exists():
        die("regtest env not up: run `cargo xtask regtest up` first")
    envj = json.loads(ENV_JSON.read_text())
    commit = envj.get("pinned_commit", "unknown")
    nodes = envj["nodes"]
    f = envj["faucet"]
    rpc0 = Rpc(f["host"], f["rpc_port"], f["rpc_user"], f["rpc_password"])

    # 1. Futures fee active: spork 22 = 25700 (low byte 100 -> 100 RTM).
    set_spork22(envj)

    # 2. Balance headroom (node0 mines 4 RTM/block): a 1 RTM payment + 100 RTM
    #    special fee needs >= 101 RTM; target 105 for the miner fee + margin.
    bal = float(rpc0.call("getbalance"))
    need = 105.0
    if bal < need:
        blocks = int((need - bal) / 4) + 2
        print("balance %.8f < %.1f; mining %d block(s)" % (bal, need, blocks), flush=True)
        rle.cmd_mine([str(blocks)])
        bal = float(rpc0.call("getbalance"))
        if bal < need:
            die("balance %.8f still below %.1f after mining" % (bal, need))
    print("faucet balance %.8f RTM" % bal, flush=True)

    # 3. Send the 1 RTM future (maturity 10, locktime -1). The wallet builds a
    #    type-7 and adds the special fee to the selection target.
    fut_addr = rpc0.call("getnewaddress")
    txid = rpc0.call("sendtoaddress", fut_addr, PAY_AMT,
                     {"future_maturity": MATURE, "future_locktime": LOCKTIME})
    print("future txid=%s" % txid, flush=True)

    # 4. IS lock (required before a special tx may be mined), then confirm
    #    node1 saw the tx in its mempool.
    wait_islock(rpc0, envj, txid)
    n1 = nodes[1]
    # Node entries carry no "host" key (all local); the faucet entry does.
    rpc1 = Rpc(n1.get("host", "127.0.0.1"), n1["rpc_port"],
               n1["rpc_user"], n1["rpc_password"])
    deadline = time.monotonic() + 60
    in_mempool = False
    while time.monotonic() < deadline:
        if txid in rpc1.call("getrawmempool"):
            in_mempool = True
            break
        rle.mock_bump(envj, 3)
        time.sleep(0.5)
    if not in_mempool:
        die("tx %s not in node1's mempool within 60s" % txid)
    print("node1 mempool has %s" % txid, flush=True)

    # 5. Mine one block; the IS-locked future lands in it.
    rle.cmd_mine(["1"])

    # 6. Read the confirmed tx and check the txid round-trips.
    v = rpc0.call("getrawtransaction", txid, True)
    if int(v.get("confirmations", 0)) < 1:
        die("tx %s not confirmed after mining (confirmations=%r)"
            % (txid, v.get("confirmations")))
    raw = bytes.fromhex(v["hex"])
    if txid_of(raw) != txid:
        die("txid mismatch: computed %s vs node %s" % (txid_of(raw), txid))

    parsed = parse_special_tx(raw)
    if (parsed["version"], parsed["type"]) != (3, 7):
        die("unexpected version/type: %d/%d" % (parsed["version"], parsed["type"]))
    fut = parse_future_payload(parsed["extra_payload"])

    # 7. Prevouts: each spent UTXO's value + scriptPubKey (from the creating tx).
    prevouts = []
    total_in = 0
    for vin in parsed["vin"]:
        pv = rpc0.call("getrawtransaction", vin["txid"], True)
        out = pv["vout"][vin["vout"]]
        val = int(Decimal(str(out["value"])) * COIN)
        total_in += val
        prevouts.append({"txid": vin["txid"], "vout": vin["vout"],
                         "value": val,
                         "script_pubkey": out["scriptPubKey"]["hex"]})

    total_out = sum(o["value_sat"] for o in parsed["vout"])
    special = fut["fee"] * COIN
    miner = total_in - total_out - special
    if miner < 0:
        die("miner fee negative: in=%d out=%d special=%d"
            % (total_in, total_out, special))

    doc = {
        "source": ("sendtoaddress %s %s {\"future_maturity\":%d,\"future_locktime\":%d} "
                   "(faucet wallet, node0) with SPORK_22_SPECIAL_TX_FEE=%d; "
                   "getrawtransaction %s on regtest node0 "
                   "(raptoreumd develop@%s)")
                 % (fut_addr, PAY_AMT, MATURE, LOCKTIME, SPORK22, txid, commit),
        "captured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "txid": txid,
        "raw_hex": raw.hex(),
        "prevouts": prevouts,
        "future": fut,
        "fee_split": {"special": special, "miner": miner},
    }
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    path = OUT_DIR / "type7_future_fee.json"
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(doc, indent=1) + "\n")
    tmp.replace(path)
    print("wrote %s (txid=%s special=%d sat miner=%d sat %d inputs, %d bytes)"
          % (path, txid, special, miner, len(prevouts), len(raw)), flush=True)
    return 0


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] != "run":
        die("usage: futures_vector.py run")
    sys.exit(main())
