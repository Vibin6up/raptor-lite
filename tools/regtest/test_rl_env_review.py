#!/usr/bin/env python3
"""test_rl_env_review.py — P0-05-R review findings (failing tests).

Encodes the four findings from review card P0-05-R as executable tests.
They are EXPECTED TO FAIL against commit 8fa620b1; they must pass once the
fix card lands. This file is test-only: it does not modify rl_env.py.

Driver (run from the worktree root, one live env covers all tests):

    cargo xtask regtest up \
      && python3 tools/regtest/test_rl_env_review.py; rc=$? \
      && cargo xtask regtest down \
      && exit $rc

Runtime ~5-6 min (the e2e test burns its 120 s IS-wait; create-asset mines
to 830). Secrets (RPC creds) are read from regtest-env.json and never
printed (AGENTS.md rule 8).

Findings encoded (see kanban comment on t_486db781 for full analysis):
  F1  regtest-env.json "sporks_enabled" is INVERTED — it lists sporks whose
      value is nonzero, i.e. the DISABLED ones (Core: CSporkManager::
      IsSporkActive == value < AdjustedTime; 0 = always on). Enabled
      SPORK_2/3/17/19 (value 0) are missing; disabled SPORK_9/21/23/25
      (value 4070908800) are listed.
  F2  `mocktime +SECS` verb: getblockchaininfo in this Core fork has NO
      "time" key, so `.get("time", int(time.time()))` silently falls back to
      wall-clock (2026) instead of the tip's block time (2021) — contradicting
      the code's own comment; and `secs * 1000` passes milliseconds to
      setmocktime (which takes seconds). `mocktime 3600` therefore jumps the
      chain to wall_now + 3,600,000 s (~41.7 days ahead) and stales every
      quorum — the exact failure mode the build's root-cause note documents.
  F3  `e2e` (and `fund`) IS-lock waits poll on WALL clock while the env runs
      under setmocktime for its whole life; quorum IS signing advances on the
      MOCK clock (Core's own wait_for_instantlock bump_mocktime(3)s per poll
      "because relay runs on the mocked clock"). Their waits can therefore
      never observe a lock: fresh tx + 120 s pure-poll => no lock; the same
      tx locks in <1 s once the mock clock advances (positive control).
      `xtask regtest e2e` exits 1 deterministically.
  F4  `create-asset` (and mint/send-asset, same gate) fail after a plain
      `up`: ensure_assets_ready's bare generatetoaddress batch-mine 170->830
      never advances the mock clock, so NO DKG session completes (dkgstatus
      stays empty) and the only quorum (height 150) is stale by height at 830
      (signingActiveQuorumCount=2, dkgInterval=30). Special txs then never
      IS-lock, and IsTxSafeForMining only admits a non-locked special tx after
      WAIT_FOR_ISLOCK_TIMEOUT=600 s of (mocked) adjusted time — unreachable
      without advancing the clock (F2 is broken) and even then no fresh
      quorum would form (F4). Deterministic failure, exit 1.
"""

import base64
import json
import os
import re
import subprocess
import sys
import time
from typing import Any, NoReturn

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ENV_JSON = os.environ.get("RAPTOR_LITE_ENV_JSON") or os.path.join(
    REPO_ROOT, "tools", "regtest", "regtest-env.json"
)
ISLOCK_WAIT_S = 120  # same budget as cmd_e2e


def die(msg: str) -> NoReturn:
    print("FAIL: %s" % msg, flush=True)
    sys.exit(1)


def load_env():
    try:
        with open(ENV_JSON) as f:
            return json.load(f)
    except (OSError, ValueError) as e:
        die("cannot read %s (run `cargo xtask regtest up` first): %s" % (ENV_JSON, e))


def rpc(envj, port, user, pw, method, *params, timeout=60) -> Any:
    body = json.dumps({"jsonrpc": "1.0", "id": 1, "method": method, "params": list(params)}).encode()
    auth = base64.b64encode(("%s:%s" % (user, pw)).encode()).decode()
    import urllib.request
    req = urllib.request.Request(
        "http://127.0.0.1:%d/" % port,
        data=body,
        headers={"Content-Type": "application/json", "Authorization": "Basic " + auth},
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        out = json.loads(r.read().decode())
    if out.get("error"):
        raise RuntimeError("RPC %s: %s" % (method, out["error"]))
    return out.get("result")


def faucet_rpc(envj, method, *params, **kw):
    f = envj["faucet"]
    return rpc(envj, f["rpc_port"], f["rpc_user"], f["rpc_password"], method, *params, **kw)


def xtask(*args, timeout=900):
    st = subprocess.run(
        ["cargo", "xtask"] + list(args), cwd=REPO_ROOT, capture_output=True, text=True, timeout=timeout
    )
    return st.returncode, st.stdout + st.stderr


# ---------------------------------------------------------------- F1

def test_sporks_enabled_not_inverted(envj):
    """Enabled sporks must be listed; disabled ones must not (F1)."""
    sp = faucet_rpc(envj, "spork", "show")
    listed = set(envj.get("sporks_enabled") or [])
    # value 0 => active forever (IsSporkActive: value < AdjustedTime)
    enabled_by_value = {k for k, v in sp.items() if v == 0}
    disabled_by_value = {k for k, v in sp.items() if isinstance(v, int) and v > 4000000000}
    missing_enabled = sorted(enabled_by_value - listed)
    wrongly_listed = sorted(disabled_by_value & listed)
    if missing_enabled or wrongly_listed:
        die(
            "F1: regtest-env.json sporks_enabled is inverted: missing enabled %s; "
            "lists disabled %s (live values: %s)"
            % (missing_enabled, wrongly_listed, {k: sp[k] for k in sorted(enabled_by_value | disabled_by_value)})
        )
    print("ok: sporks_enabled lists enabled sporks only (%d checked)" % len(sp))


# ---------------------------------------------------------------- F2

def test_mocktime_advances_from_tip_seconds(envj):
    """`mocktime 60` must land 60 *seconds* past the tip's block time (F2)."""
    tip = faucet_rpc(envj, "getbestblockhash")
    t_tip = faucet_rpc(envj, "getblock", tip)["time"]
    rc, out = xtask("regtest", "mocktime", "60")
    if rc != 0:
        die("F2: `xtask regtest mocktime 60` exited %d: %s" % (rc, out[-400:]))
    # next block's nTime = max(nTimePrev+1, GetTime()); a correct verb puts
    # GetTime at t_tip+60, so the new tip time must be ~t_tip+60 (not wall+60000)
    rc, out = xtask("regtest", "mine", "1")
    if rc != 0:
        die("F2: `xtask regtest mine 1` exited %d: %s" % (rc, out[-400:]))
    t_new = faucet_rpc(envj, "getblock", faucet_rpc(envj, "getbestblockhash"))["time"]
    lo, hi = t_tip + 58, t_tip + 62
    if not (lo <= t_new <= hi):
        die(
            "F2: after `mocktime 60`, new tip block time is %d; expected %d..%d "
            "(tip time was %d, wall now is ~%d — verb used wall-clock base and/or ms unit)"
            % (t_new, lo, hi, t_tip, int(time.time()))
        )
    print("ok: mocktime 60 landed at tip+60s (new tip time %d)" % t_new)


# ---------------------------------------------------------------- F3

def test_e2e_fresh_tx_is_locks(envj):
    """`xtask regtest e2e` must exit 0: fresh tx IS-locks in a live env (F3)."""
    rc, out = xtask("regtest", "e2e", timeout=600)
    if rc != 0:
        die("F3: `xtask regtest e2e` exited %d — fresh tx did not IS-lock (last lines: %s)" % (rc, out[-400:]))
    print("ok: e2e fresh tx IS-locked (exit 0)")


# ---------------------------------------------------------------- F4

def test_create_asset_pipeline(envj):
    """create->mint->send must work after a plain `up` (F4)."""
    name = "RVWCHECK"
    rc, out = xtask("regtest", "create-asset", name, "--maxmint", "100", timeout=600)
    if rc != 0:
        die("F4: `xtask regtest create-asset %s` exited %d (last lines: %s)" % (name, rc, out[-500:]))
    m = re.search(r"create-asset ok name=%s txid=([a-f0-9]{64})" % name, out)
    if not m:
        die("F4: create-asset exited 0 but printed no txid: %s" % out[-300:])
    cid = m.group(1)
    rc, out = xtask("regtest", "mint-asset", cid, timeout=600)
    if rc != 0:
        die("F4: `xtask regtest mint-asset %s` exited %d (last lines: %s)" % (cid[:16], rc, out[-400:]))
    raddr = faucet_rpc(envj, "getnewaddress")
    rc, out = xtask("regtest", "send-asset", cid, "1", raddr, timeout=600)
    if rc != 0:
        die("F4: `xtask regtest send-asset` exited %d (last lines: %s)" % (rc, out[-400:]))
    la = faucet_rpc(envj, "listassets")
    if not any(str(name) in json.dumps(a) for a in la):
        die("F4: asset %s not in listassets after successful verbs" % name)
    print("ok: create->mint->send pipeline IS-locked and confirmed (%s)" % name)


def main():
    if not os.path.isfile(ENV_JSON):
        die("no %s — start the env first: cargo xtask regtest up" % ENV_JSON)
    envj = load_env()
    if not envj.get("ready"):
        die("env json not ready — restart: cargo xtask regtest down && cargo xtask regtest up")
    t0 = time.monotonic()
    test_sporks_enabled_not_inverted(envj)   # F1
    test_mocktime_advances_from_tip_seconds(envj)  # F2
    test_e2e_fresh_tx_is_locks(envj)         # F3
    test_create_asset_pipeline(envj)         # F4
    print("ALL PASS in %.0fs" % (time.monotonic() - t0))


if __name__ == "__main__":
    main()
