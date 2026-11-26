#!/usr/bin/env python3
"""test_rl_env_review.py — review findings as executable tests (rl_env.py).

Two suites:
- LIVE (default; P0-05-R findings F1..F4 + P0-05-F2 e2e): needs the running
  env (`cargo xtask regtest up`), re-runs the original regressions.
- `--parse` (P3-T1; no node needed; run by the G0 gate via .cards/P3-T1.accept):
  argument parsing and `rpc` refusals for the spork/mode/invalidate/reconsider/
  rpc verbs, against a fake env json (rl_env.die patched to raise _Die).

Driver (run from the worktree root, one live env covers all live tests):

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
import shutil
import subprocess
import sys
import tempfile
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
    if "--parse" in sys.argv[1:]:
        run_parse_suite()
        return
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


# ---------------------------------------------------------------- P3-T1: parser/refusal suite (no node needed)
#
# The G0 gate runs `--parse` (see .cards/P3-T1.accept): it exercises argument
# parsing, the `rpc` refusals, and the exact node-RPC call sequence of
# rl_env.py WITHOUT a live env. rl_env.die() is patched to raise _Die and
# rl_env.rpc() is stubbed with a recorder: verbs that finish parsing must
# issue the expected RPC calls (method + params) and their convergence poll
# against the stubbed responses, all in-process — this host's loopback drops
# connects to closed ports instead of refusing them, so the suite never
# touches the network.

class _Die(Exception):
    """Sentinel standing in for rl_env.die() while parsing is tested."""


class _RpcRecorder:
    """Stands in for rl_env.rpc: records calls, answers every method with {}.

    `getblock` gets a block-time answer so mock_bump (which reads
    tip["time"]) runs deterministically: its base is older than the fake env
    json's stored mocktime, so every bump is exactly stored+1.
    `generatetoaddress` gets a hash list so cmd_mine's tip read runs.
    """

    def __init__(self):
        self.calls = []  # (port, method, params)
        self.timeouts = []  # (method, timeout keyword or None), P6-X42

    def __call__(self, port, user, pw, method, *params, **kw):
        self.calls.append((port, method, list(params)))
        self.timeouts.append((method, kw.get("timeout")))
        if method == "getblock":
            return {"time": 1699999990}
        if method == "generatetoaddress":
            return ["ab" * 32] * int(params[0])
        return {}


def _expect_die(fn, fragment="") -> str:
    try:
        fn()
    except _Die as e:
        msg = str(e)
        if fragment and fragment not in msg:
            raise AssertionError("die message %r lacks %r" % (msg, fragment))
        return msg
    raise AssertionError("expected rl_env.die from %s" % getattr(fn, "__name__", repr(fn)))


def run_parse_suite():
    tmp = tempfile.mkdtemp(prefix="p3t1-parse-")
    env_json = os.path.join(tmp, "regtest-env.json")
    # Point rl_env (imported below, AFTER this) at the fake env json.
    os.environ["RAPTOR_LITE_ENV_JSON"] = env_json
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import rl_env

    fake = {
        "version": 1,
        "ready": True,
        "mocktime": 1700000000,
        "runner_pid": 1,
        "faucet": {"idx": 0, "rpc_port": 1, "rpc_user": "u", "rpc_password": "p"},
        "nodes": [
            {"idx": 0, "role": "controller", "rpc_port": 1, "rpc_user": "u", "rpc_password": "p"},
            {"idx": 1, "role": "smartnode", "rpc_port": 2, "rpc_user": "u", "rpc_password": "p"},
        ],
    }
    with open(env_json, "w") as f:
        json.dump(fake, f)

    original_die, original_rpc = rl_env.die, rl_env.rpc
    rec = _RpcRecorder()

    def patched_die(msg, code=1) -> NoReturn:
        raise _Die(msg)

    rl_env.die = patched_die
    rl_env.rpc = rec
    try:
        _run_parse_tests(rl_env, rec, env_json, fake)
    finally:
        rl_env.die, rl_env.rpc = original_die, original_rpc
        shutil.rmtree(tmp, ignore_errors=True)


def _run_parse_tests(rl_env, rec, env_json, fake):
    def fresh_env():
        """Reset the fake env json (stored clock back to baseline) + recorder."""
        with open(env_json, "w") as f:
            json.dump(fake, f)
        rec.calls.clear()
        rec.timeouts.clear()

    def t_resolve_spork():
        assert rl_env.resolve_spork("SPORK_2_INSTANTSEND_ENABLED") == "SPORK_2_INSTANTSEND_ENABLED"
        assert rl_env.resolve_spork("SPORK_19_CHAINLOCKS_ENABLED") == "SPORK_19_CHAINLOCKS_ENABLED"
        assert rl_env.resolve_spork("10001") == "SPORK_2_INSTANTSEND_ENABLED"
        assert rl_env.resolve_spork("10018") == "SPORK_19_CHAINLOCKS_ENABLED"
        for bad in ("SPORK_17_QUORUM_DKG_ENABLED", "10016", "10002", "0", "banana"):
            _expect_die(lambda b=bad: rl_env.resolve_spork(b), "unsupported spork")

    def t_spork_target_value():
        assert rl_env.spork_target_value("on") == 0
        assert rl_env.spork_target_value("off") == 4070908800
        _expect_die(lambda: rl_env.spork_target_value("enabled"), "on' or 'off")

    def t_parse_rpc_json_args():
        assert rl_env.parse_rpc_json_args(["1", '"abc"', "[1, 2]", "true", "null"]) == [1, "abc", [1, 2], True, None]
        assert rl_env.parse_rpc_json_args([]) == []

    def t_cmd_spork():
        _expect_die(lambda: rl_env.cmd_spork([]), "usage: spork")
        _expect_die(lambda: rl_env.cmd_spork(["10001"]), "usage: spork")
        _expect_die(lambda: rl_env.cmd_spork(["10001", "on", "extra"]), "usage: spork")
        _expect_die(lambda: rl_env.cmd_spork(["nope", "on"]), "unsupported spork")
        _expect_die(lambda: rl_env.cmd_spork(["10001", "maybe"]), "on' or 'off")
        # name form: first advances the mocked clock (+1 s, stored 1700000000
        # dominates the older fake tip time -> target 1700000001) so the
        # re-signed spork is strictly newer on every peer, then sets 0 on
        # node0 (port 1) and polls `spork show` on both nodes until they
        # agree (one round: the stub always agrees)
        fresh_env()
        assert rl_env.cmd_spork(["SPORK_2_INSTANTSEND_ENABLED", "on"]) == 0
        assert rec.calls == [
            (1, "getbestblockhash", []),
            (1, "getblock", [{}]),
            (1, "setmocktime", [1700000001]),
            (2, "setmocktime", [1700000001]),
            (1, "spork", ["SPORK_2_INSTANTSEND_ENABLED", 0]),
            (1, "spork", ["show"]),
            (2, "spork", ["show"]),
            (1, "spork", ["show"]),  # env-json refresh after convergence
        ]
        # id form: 10018 off -> SPORK_19_CHAINLOCKS_ENABLED, value 4070908800
        fresh_env()
        assert rl_env.cmd_spork(["10018", "off"]) == 0
        assert rec.calls[4] == (1, "spork", ["SPORK_19_CHAINLOCKS_ENABLED", 4070908800])

    def t_cmd_mode():
        _expect_die(lambda: rl_env.cmd_mode([]), "usage: mode")
        _expect_die(lambda: rl_env.cmd_mode(["weird"]), "must be 'mainnet' or 'full'")
        _expect_die(lambda: rl_env.cmd_mode(["mainnet", "extra"]), "usage: mode")
        fresh_env()
        assert rl_env.cmd_mode(["mainnet"]) == 0
        assert [c for c in rec.calls if c[1] == "spork" and len(c[2]) == 2] == [
            (1, "spork", ["SPORK_2_INSTANTSEND_ENABLED", 4070908800]),
            (1, "spork", ["SPORK_19_CHAINLOCKS_ENABLED", 4070908800]),
        ]
        # each toggle bumps the clock again (second bump target +1 more)
        setm = [c for c in rec.calls if c[1] == "setmocktime"]
        assert setm == [(1, "setmocktime", [1700000001]), (2, "setmocktime", [1700000001]),
                        (1, "setmocktime", [1700000002]), (2, "setmocktime", [1700000002])]
        fresh_env()
        assert rl_env.cmd_mode(["full"]) == 0
        assert [c for c in rec.calls if c[1] == "spork" and len(c[2]) == 2] == [
            (1, "spork", ["SPORK_2_INSTANTSEND_ENABLED", 0]),
            (1, "spork", ["SPORK_19_CHAINLOCKS_ENABLED", 0]),
        ]

    def t_cmd_invalidate():
        _expect_die(lambda: rl_env.cmd_invalidate([]), "usage: invalidate")
        _expect_die(lambda: rl_env.cmd_invalidate(["deadbeef"]), "64 hex chars")
        _expect_die(lambda: rl_env.cmd_invalidate(["ab" * 31 + "zz"]), "64 hex chars")
        rec.calls.clear()
        assert rl_env.cmd_invalidate(["ab" * 32]) == 0
        assert rec.calls == [
            (1, "invalidateblock", ["ab" * 32]),
            (2, "invalidateblock", ["ab" * 32]),
            (1, "getbestblockhash", []),
            (2, "getbestblockhash", []),
        ]

    def t_cmd_reconsider():
        _expect_die(lambda: rl_env.cmd_reconsider([]), "usage: reconsider")
        _expect_die(lambda: rl_env.cmd_reconsider(["zz"]), "64 hex chars")
        rec.calls.clear()
        assert rl_env.cmd_reconsider(["cd" * 32]) == 0
        assert rec.calls[0] == (1, "reconsiderblock", ["cd" * 32])
        assert [c for c in rec.calls if c[1] == "getbestblockhash"] == [(1, "getbestblockhash", []), (2, "getbestblockhash", [])]

    def t_cmd_mine():
        # generatetoaddress returns when node0 has the block; callers must not
        # race the mesh relay, so cmd_mine waits for whole-mesh convergence on
        # the tip before returning (P3-B4-10).
        _expect_die(lambda: rl_env.cmd_mine([]), "usage: mine")
        _expect_die(lambda: rl_env.cmd_mine(["0"]), "N must be >= 1")
        fresh_env()
        assert rl_env.cmd_mine(["2"]) == 0
        assert rec.calls == [
            (1, "getnewaddress", []),
            (1, "generatetoaddress", [2, {}]),
            (1, "getbestblockhash", []),
            (2, "getbestblockhash", []),
        ]
        # P6-X42: the mining RPC timeout grows with the block count and reaches the call
        assert [t for m, t in rec.timeouts if m == "generatetoaddress"] == [60]
        fresh_env()
        assert rl_env.cmd_mine(["50"]) == 0
        assert [t for m, t in rec.timeouts if m == "generatetoaddress"] == [500]

    def t_mine_timeout():
        # P6-X42: max(60, 10 s per block)
        assert [rl_env.mine_timeout(n) for n in (1, 5, 6, 7, 30)] == [60, 60, 60, 70, 300]

    def t_cmd_rpc_refusals():
        for m in ("stop", "spork", "invalidateblock", "reconsiderblock", "STOP", "Spork", "InvalidateBlock"):
            _expect_die(lambda m=m: rl_env.cmd_rpc(["0", m]), "refusing")
        # refusals fire even with garbage extra args (checked before env/RPC)
        _expect_die(lambda: rl_env.cmd_rpc(["0", "stop", "now"]), "refusing")
        rec.calls.clear()

    def t_cmd_rpc_index_validation():
        _expect_die(lambda: rl_env.cmd_rpc([]), "usage: rpc")
        _expect_die(lambda: rl_env.cmd_rpc(["getblockcount"]), "usage: rpc")
        _expect_die(lambda: rl_env.cmd_rpc(["x", "getblockcount"]), "integer")
        _expect_die(lambda: rl_env.cmd_rpc(["7", "getblockcount"]), "not in")

    def t_cmd_rpc_read_passthrough():
        # reads pass parsing/refusal and hit the named node (idx 1 = port 2);
        # JSON-typed args are parsed, plain strings stay strings
        rec.calls.clear()
        assert rl_env.cmd_rpc(["1", "getblockcount"]) == 0
        assert rec.calls == [(2, "getblockcount", [])]
        assert rl_env.cmd_rpc(["0", "getbestchainlock"]) == 0
        assert rec.calls[1] == (1, "getbestchainlock", [])
        assert rl_env.cmd_rpc(["0", "getblock", "ab" * 32, "2"]) == 0
        assert rec.calls[2] == (1, "getblock", ["ab" * 32, 2])

    tests = [
        t_resolve_spork,
        t_spork_target_value,
        t_parse_rpc_json_args,
        t_cmd_spork,
        t_cmd_mode,
        t_cmd_invalidate,
        t_cmd_reconsider,
        t_cmd_mine,
        t_mine_timeout,
        t_cmd_rpc_refusals,
        t_cmd_rpc_index_validation,
        t_cmd_rpc_read_passthrough,
    ]
    failures = 0
    for t in tests:
        try:
            t()
            print("ok: %s" % t.__name__)
        except Exception as e:
            failures += 1
            print("FAIL: %s: %s" % (t.__name__, e), flush=True)
    if failures:
        print("PARSE SUITE: %d/%d failed" % (failures, len(tests)), flush=True)
        sys.exit(1)
    print("PARSE SUITE: all %d pass (no node needed)" % len(tests))


if __name__ == "__main__":
    main()
