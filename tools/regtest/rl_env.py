#!/usr/bin/env python3
"""rl_env.py — P0-05: live Raptoreum regtest environment (PLAN §9.3).

Stands up a deterministic regtest network for every later E2E suite:
  - 1 controller (faucet) + 4 smartnodes (Raptoreum's renamed masternodes)
  - DIP3 active, one LLMQ_5_60 quorum mined (regtest CL+IS quorum type, 100)
  - sporks enabled: SPORK_2/3 (InstantSend), SPORK_17 (quorum DKG),
    SPORK_19 (ChainLocks), SPORK_22 (special tx fee)
  - reaches a ChainLocked block AND an InstantSend-locked tx, then writes
    tools/regtest/regtest-env.json (P2P/RPC ports, faucet RPC creds) and
    stays running until `down` kills it.

Verbs (dispatched by `cargo xtask regtest <verb>` — xtask/src/regtest.rs):
  up [--electrum]     start env; block until CL block + IS-locked tx (watchdog
                      READY_TIMEOUT_S); the runner then stays detached.
                      --electrum also starts the regtest Electrum server (below)
  electrum            P6-X85: start (or reuse) the regtest Electrum server
                      (tools/regtest/rl_electrum.py, stdlib only) on two plain-TCP
                      127.0.0.1 ports backed by node0; prints
                      ELECTRUM_ENDPOINTS=127.0.0.1:A,127.0.0.1:B and
                      ELECTRUM_LOG=<request log>
  down                stop the Electrum server, runner + all raptoreumd nodes;
                      remove env json
  status              liveness + tip chainlock + quorums + sporks + electrum
                      (exit 3 if down)
  mine N              mine N blocks on the faucet
  mine-tx TXID [...]  wait for node0's active IS lock on each tx (up to 20 s,
                      advancing the mocked clock each poll), mine 1 block and
                      check every tx landed; leftovers get the 3 s bump path
                      then a 601 s age bump (P4-T5-F1: IsTxSafeForMining drops
                      unlocked txs younger than WAIT_FOR_ISLOCK_TIMEOUT=600 s)
  settle              bring the ChainLock up to the tip (advance clock + mine a
                      batch until getbestchainlock == getblockcount; a no-op when
                      the tip is already chainlocked — completes the pending
                      quorum/DKG a per-block-mine run may have left un-covered)
  fund ADDR AMT       faucet sends AMT RTM to ADDR (reports IS lock if it gets one)
  mocktime SECS       advance chain time by SECS from the tip on all nodes (0 = real time)
  spork NAME|ID on|off
                      toggle a supported spork on node0 (which holds the
                      regtest spork key): SPORK_2_INSTANTSEND_ENABLED (10001)
                      or SPORK_19_CHAINLOCKS_ENABLED (10018); on=0,
                      off=4070908800; wait until every node's `spork show`
                      agrees (fail after 60 s)
  mode mainnet|full   mainnet = sporks 2+19 off (mainnet today); full = both
                      on (the default)
  invalidate HASH     invalidateblock on EVERY node, then wait until every
                      node agrees on the tip (fail after 60 s)
  reconsider HASH     reconsiderblock on EVERY node, then wait until every
                      node agrees on the tip (fail after 60 s)
  rpc IDX METHOD [JSON...]
                      print the JSON result of a (read-mostly) RPC on node
                      IDX; stop/spork/invalidateblock/reconsiderblock are
                      refused here (use the dedicated verbs)
  create-asset NAME   create a root asset owned by the faucet (opts below)
  mint-asset ASSETID  mint the asset's `amount` to its target — the
                      prerequisite for send-asset (create only writes metadata)
  send-asset ID AMT ADDR [change [asset_change]]
  e2e                 G1 smoke: env up, tip chainlocked, fresh tx IS-locked
  _serve              INTERNAL: the detached runner (framework + idle loop)

The runner imports Raptoreum Core's own MIT-licensed test framework
(RaptoreumTestFramework, <src>/test/functional/test_framework) from the pinned
source checkout that tools/regtest/build-raptoreumd.sh (P0-03) fetches into
$RAPTOR_LITE_CACHE/raptoreum-src (default ~/.cache/raptor-lite/raptoreum-src).
It never modifies that checkout.

The framework's mininode.py imports `asyncore`, removed in Python 3.12, so
this script re-execs itself under the first interpreter that still provides
it (RAPTOR_LITE_PYTHON overrides the choice).
"""

import base64
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from typing import NoReturn

PINNED_COMMIT = "458a069327298fa10e4d5058369f935624e9ff6f"  # develop @ 458a069 (protocol 70220)
COMMIT_SHORT = PINNED_COMMIT[:7]
CACHE_DIR = os.environ.get("RAPTOR_LITE_CACHE") or os.path.expanduser("~/.cache/raptor-lite")
SRC_DIR = os.path.join(CACHE_DIR, "raptoreum-src")
FRAMEWORK_DIR = os.path.join(SRC_DIR, "test", "functional")
BIN_DIR = os.path.join(CACHE_DIR, "raptoreumd", COMMIT_SHORT)
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ENV_JSON = os.environ.get("RAPTOR_LITE_ENV_JSON") or os.path.join(
    REPO_ROOT, "tools", "regtest", "regtest-env.json"
)
# One run root per worktree: worktrees share nothing at runtime. cmd_up's
# kill_stray_nodes_probe matches raptoreumd cmdlines containing RUN_ROOT, so a
# shared root made one tree's `regtest up` tear down another tree's nodes.
RUN_ROOT = os.path.join(CACHE_DIR, "regtest-run", os.path.basename(REPO_ROOT))
LOG_FILE = os.path.join(RUN_ROOT, "rl_env.log")
# P6-X85: the regtest Electrum server's files live in RUN_ROOT, never in the
# tree (the gate's owned-files check counts new ignored files too).
ELECTRUM_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "rl_electrum.py")
ELECTRUM_STATE = os.path.join(RUN_ROOT, "electrum.json")
ELECTRUM_LOG = os.path.join(RUN_ROOT, "electrum.log")
ELECTRUM_LOCK = os.path.join(RUN_ROOT, "electrum.lock")
ELECTRUM_SERVERS = 2           # two ports, one index: the product's cross-check has a second server
ELECTRUM_READY_TIMEOUT_S = 180  # first index of the ~830-block asset chain

NUM_NODES = 5   # 1 controller + 4 smartnodes
MN_COUNT = 4
READY_TIMEOUT_S = 600  # acceptance: CL block + IS lock within 10 minutes
# SPORK_22_SPECIAL_TX_FEE carries the asset special-tx fee: 0 = maintenance,
# nonzero = active (feature_assets.py uses 25600).
SPORK22_FEE = 25600
# Round Voting (the asset gate, Updates().IsAssetsActive) is active by here —
# feature_assets.py mines to 830 and checks rip1_softforks["Round Voting"].
ASSET_CHAIN_HEIGHT = 830
# llmq_test (LLMQ_5_60) dkgInterval (quorums_parameters.h). This fork's DKG
# sessions are height-aligned (nHeight % dkgInterval), each session window is
# dkgInterval blocks, and the quorum commitment is mined inside the window
# (dkgMiningWindowStart/End = stages 10..18).
LLMQ_TEST_DKG_INTERVAL = 30
# generatetoaddress returns only after every block is mined, and on a loaded build box a block can take
# 2+ s (P6-X42: the 30-block asset-activation batches hit the 60 s RPC default while other gates ran), so
# mining RPCs get a timeout that grows with the block count (mine_timeout).
MINE_RPC_SECS_PER_BLOCK = 10
# `spork` verb: the two sporks the harness may toggle, by name and by SporkId
# (src/spork.h). Node0 (the controller) holds the regtest spork key, so only
# it can sign spork updates (CSporkManager::UpdateSpork signs + relays).
SPORK_OFF_TS = 4070908800  # "off" = year 2100: IsSporkActive is value < AdjustedTime
SUPPORTED_SPORKS = {
    "SPORK_2_INSTANTSEND_ENABLED": 10001,
    "SPORK_19_CHAINLOCKS_ENABLED": 10018,
}
# `rpc` verb is a read-mostly passthrough; env-mutating methods stay on their
# dedicated verbs, which own the convergence waits (and `stop` on `down`).
REFUSED_RPC_METHODS = {
    "stop": "use `xtask regtest down`",
    "spork": "use the `spork`/`mode` verbs",
    "invalidateblock": "use the `invalidate` verb",
    "reconsiderblock": "use the `reconsider` verb",
}
CONVERGE_TIMEOUT_S = 60

# How many (advance-clock + mine-batch) cycles `settle` will run before
# giving up. A pending DKG completes within a couple of cycles in regtest
# (probe: an un-covered tip re-locks after 1-2 cycles), so this cap is far
# above what a healthy mesh needs; hitting it means a quorum genuinely will
# not form (dead node / CL spork off) and the caller should surface that.
SETTLE_MAX_CYCLES = 40
SETTLE_MINE_PER_CYCLE = 5
SETTLE_CLOCK_PER_CYCLE = 30
# The mocked-clock age at which IsTxSafeForMining (quorums_chainlocks.cpp)
# admits a special tx into a block WITHOUT an IS lock (Core's
# WAIT_FOR_ISLOCK_TIMEOUT is 600 s). The no-lock recovery bump overshoots it
# so an aged tx is unambiguously mineable even when no quorum can sign.
ISLOCK_AGE_RECOVERY_SECS = 660
# mine-tx: how long to wait for an active IS lock per tx before mining anyway
# (the 3 s / 601 s fallback paths below then carry the tx).
MINETX_LOCK_WAIT_S = 20.0

SHUTDOWN = [False]


# ------------------------------------------------------------------ helpers

def log(msg):
    print("[%s] %s" % (time.strftime("%H:%M:%S"), msg), flush=True)


def die(msg, code=1) -> NoReturn:
    log("ERROR: " + msg)
    sys.exit(code)


def pid_alive(pid):
    if not pid or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except (ProcessLookupError, PermissionError):
        return False
    except OSError:
        return False


def load_env_json():
    if not os.path.isfile(ENV_JSON):
        return None
    try:
        with open(ENV_JSON) as f:
            return json.load(f)
    except (ValueError, OSError):
        return None


def atomic_write_json(path, data):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(data, f, indent=2, default=str)
        f.write("\n")
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def port_free(port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", port))
        return True
    except OSError:
        return False
    finally:
        s.close()


def tail_text(path, n=40):
    try:
        with open(path, "r", errors="replace") as f:
            return "".join(f.readlines()[-n:])
    except OSError:
        return ""


def read_new_lines(path, state):
    """Return log lines appended since state['offset'] (dict, mutated in place)."""
    if not os.path.isfile(path):
        return ""
    try:
        size = os.path.getsize(path)
    except OSError:
        return ""
    if size < state["offset"]:
        state["offset"] = 0  # truncated/rotated
    if size == state["offset"]:
        return ""
    with open(path, "r", errors="replace") as f:
        f.seek(state["offset"])
        chunk = f.read()
        state["offset"] = f.tell()
    return chunk


def rpc(port, user, pw, method, *params, timeout=60):
    body = json.dumps(
        {"jsonrpc": "1.0", "id": 1, "method": method, "params": list(params)}
    ).encode()
    auth = base64.b64encode(("%s:%s" % (user, pw)).encode()).decode()
    req = urllib.request.Request(
        "http://127.0.0.1:%d/" % port,
        data=body,
        headers={"Content-Type": "application/json", "Authorization": "Basic " + auth},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            out = json.loads(r.read().decode())
    except urllib.error.HTTPError as e:
        # Core answers some failures (e.g. an HTTP 500 from sendasset)
        # with a JSON error body — read it before surfacing, or the
        # reason is lost (P4F-I: on those the out.get("error") branch
        # below never ran, so e2e_assets_flow reds came unexplained).
        body = e.read().decode("utf-8", "replace")
        try:
            error = json.loads(body).get("error")
        except ValueError:
            error = None
        raise RuntimeError(
            "RPC %s failed: %s" % (method, error if error is not None else body)
        )
    if out.get("error"):
        raise RuntimeError("RPC %s failed: %s" % (method, out["error"]))
    return out.get("result")


def faucet_rpc(envj, method, *params, **kw):
    f = envj["faucet"]
    return rpc(f["rpc_port"], f["rpc_user"], f["rpc_password"], method, *params, **kw)


def mine_timeout(n):
    """RPC timeout in seconds for mining n blocks in one generatetoaddress call."""
    return max(60, MINE_RPC_SECS_PER_BLOCK * n)


def kill_pid_tree(pid, sig=signal.SIGTERM, timeout=15):
    if not pid_alive(pid):
        return
    try:
        os.kill(pid, sig)
    except OSError:
        return
    t0 = time.monotonic()
    while pid_alive(pid) and time.monotonic() - t0 < timeout:
        time.sleep(0.2)
    if pid_alive(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def kill_stray_nodes():
    """Kill raptoreumd processes whose cmdline references this env's RUN_ROOT."""
    killed = 0
    victims = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            with open("/proc/%s/cmdline" % entry, "rb") as f:
                cmd = f.read().replace(b"\x00", b" ").decode(errors="replace")
        except OSError:
            continue
        if "raptoreumd" in cmd and RUN_ROOT in cmd:
            victims.append(int(entry))
    for pid in victims:
        kill_pid_tree(pid, signal.SIGKILL, timeout=5)
        killed += 1
    return killed


def require_env_json():
    envj = load_env_json()
    if envj is None:
        die("no %s — run `xtask regtest up` first" % ENV_JSON)
    return envj


def mock_bump(envj, secs):
    """Advance the env's mocked clock by secs on every node.

    Raw-RPC port of the framework's bump_mocktime(): setmocktime takes
    SECONDS (util/time.cpp stores the value as-is), and this fork's
    getblockchaininfo has no "time" key, so the new clock is the tip's block
    time plus secs. Quorum IS signing and ChainLock relay run on the mocked
    clock (see the framework's wait_for_instantlock / wait_for_chainlocked_block),
    so every wait for a lock must move the clock each poll — and DKG sessions
    only run while the clock tracks the tip (see ensure_assets_ready).
    Like the framework's `self.mocktime += secs`, the bump is monotonic: a
    prior verb may have left the clock ahead of the tip (e.g. `mocktime 3600`
    without a following mine), and a backward jump would strand relays that
    started ahead of the new clock. The last clock is tracked in the env json.
    """
    tip = faucet_rpc(envj, "getbestblockhash", timeout=30)
    base = faucet_rpc(envj, "getblock", tip, timeout=30)["time"]
    stored = load_env_json()
    last = int((stored or {}).get("mocktime") or 0)
    target = int(max(base, last) + secs)
    for n in envj["nodes"]:
        rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"], "setmocktime", target)
    fresh = dict(stored or envj or {})
    fresh["mocktime"] = target
    atomic_write_json(ENV_JSON, fresh)
    return target


def _tx_mined(envj, txid):
    """True when the faucet wallet reports `txid` in a block.

    Absence from the mempool does NOT prove a tx was mined: on a long-lived
    env a special tx can leave the mempool without landing (a reorg rolls its
    block back, or the node drops it), and a confirm built on that absence
    reports success while the node's asset-metadata index never saw the
    NewAsset payload — the next `mintasset` then dies with "Asset metadata
    not found" (P6-F002-F1 / P6-FSHOTS). `gettransaction` carries a
    blockhash only when the wallet actually saw the tx in a block.
    """
    try:
        info = faucet_rpc(envj, "gettransaction", txid)
    except RuntimeError as e:
        # Unknown to the faucet wallet (a relayed non-wallet tx, as in
        # `mine-tx`): the legacy mempool-absence signal is all that class has.
        log("confirm: %s unknown to the faucet wallet (%s)"
            % (txid, str(e).strip()[:160]))
        return txid not in faucet_rpc(envj, "getrawmempool")
    return bool(info.get("blockhash"))


def mine_until_confirmed(envj, txid, tries=12, pause=2.0):
    """Confirm a special tx by waiting for its InstantSend lock, then mining.

    A special (asset) tx only enters a block once the active quorum has
    IS-locked it (BlockAssembler::TestPackageTransactions -> IsTxSafeForMining
    rejects anything not locked and younger than WAIT_FOR_ISLOCK_TIMEOUT=600s).
    The lock arrives on the mocked clock, so advance it before each block and
    mine until the wallet reports the tx in a block (see _tx_mined: mempool
    absence is NOT a confirmation). Returns True when confirmed.

    When no lock arrives within `tries` — a long-lived env may hold no signing
    quorum covering the tip, so the lock can never come — age the tx past
    WAIT_FOR_ISLOCK_TIMEOUT on the mocked clock so IsTxSafeForMining admits it
    unlocked, then mine again before giving up.
    """
    addr = faucet_rpc(envj, "getnewaddress")
    for _ in range(tries):
        mock_bump(envj, 3)
        time.sleep(pause)
        faucet_rpc(envj, "generatetoaddress", 1, addr)
        if _tx_mined(envj, txid):
            return True
    log("confirm: %s unmined after %d IS-locked tries — aging %ds past the "
        "IS-lock timeout (no signing quorum?) and mining it unlocked"
        % (txid, tries, ISLOCK_AGE_RECOVERY_SECS))
    mock_bump(envj, ISLOCK_AGE_RECOVERY_SECS)
    time.sleep(pause)
    for _ in range(4):
        faucet_rpc(envj, "generatetoaddress", 1, addr)
        if _tx_mined(envj, txid):
            return True
        mock_bump(envj, 10)
        time.sleep(pause)
    return False


# ------------------------------------------------------------------ python 3.12+ shim

def find_framework_python():
    """Framework needs `asyncore` (removed in 3.12); pick an interpreter that has it."""
    if os.environ.get("RAPTOR_LITE_PYTHON"):
        return os.environ["RAPTOR_LITE_PYTHON"]

    def has_asyncore(cand):
        try:
            st = subprocess.run(
                [cand, "-c", "import asyncore, sys; sys.exit(0 if sys.version_info >= (3, 8) else 1)"],
                capture_output=True, timeout=15,
            )
            return st.returncode == 0
        except (OSError, subprocess.SubprocessError):
            return False

    for cand in ["python3.11", "python3.10", "python3.9", "python3"]:
        path = shutil.which(cand)
        if path and has_asyncore(path):
            return path
    return None


# ------------------------------------------------------------ prerequisite checks

def run_build_script(reason):
    """P0-03's script fetches the source checkout AND builds the cached binary."""
    script = os.path.join(REPO_ROOT, "tools", "regtest", "build-raptoreumd.sh")
    if not os.path.isfile(script):
        die(
            "%s, but %s is missing (P0-03 deliverable) — cannot obtain raptoreumd/source"
            % (reason, script)
        )
    log("%s — running %s (can take a while)" % (reason, os.path.basename(script)))
    st = subprocess.run(["bash", script], cwd=REPO_ROOT, capture_output=True, text=True)
    if st.returncode != 0:
        die("build-raptoreumd.sh failed:\n" + (st.stderr or st.stdout or "")[-4000:])
    lines = [l for l in st.stdout.splitlines() if l.strip()]
    return lines[-1].strip() if lines else ""


def find_raptoreumd():
    bin_path = os.path.join(BIN_DIR, "raptoreumd")
    if os.path.isfile(bin_path) and os.access(bin_path, os.X_OK):
        return bin_path
    src_bin = os.path.join(SRC_DIR, "src", "raptoreumd")
    if os.path.isfile(src_bin) and os.access(src_bin, os.X_OK):
        log("using in-tree build at %s (no cache hit)" % src_bin)
        return src_bin
    printed = run_build_script("raptoreumd not cached at %s" % bin_path)
    if printed and os.path.isfile(printed) and os.access(printed, os.X_OK):
        return printed
    die("build-raptoreumd.sh ran but produced no usable binary (printed: %r)" % printed)


def check_source_checkout():
    if not os.path.isdir(FRAMEWORK_DIR):
        run_build_script("test framework source missing at %s" % FRAMEWORK_DIR)
    if not os.path.isdir(FRAMEWORK_DIR):
        die("test framework still missing at %s after build script" % FRAMEWORK_DIR)
    st = subprocess.run(
        ["git", "-C", SRC_DIR, "rev-parse", "HEAD"], capture_output=True, text=True
    )
    head = st.stdout.strip()
    if st.returncode != 0 or head != PINNED_COMMIT:
        die(
            "source checkout %s is not the pinned commit %s (got %s) — re-run "
            "tools/regtest/build-raptoreumd.sh" % (SRC_DIR, PINNED_COMMIT, head or "?")
        )


def pyext_dir():
    v = sys.version_info
    return os.path.join(CACHE_DIR, "pyext-%d.%d" % (v.major, v.minor))


def ensure_raptoreum_hash():
    """Build (once) the GhostRider C extension the framework's messages.py needs.

    contrib/ghostrider-py compiles Core's own hash sources, so the module can't
    drift from consensus. Output goes to $CACHE/pyext-<ver> (per interpreter),
    never into the Core checkout; the temp objects go to RUN_ROOT.
    """
    out = pyext_dir()
    if any(f.startswith("raptoreum_hash") and f.endswith(".so") for f in os.listdir(out)):
        return out
    contrib = os.path.join(SRC_DIR, "contrib", "ghostrider-py")
    if not os.path.isfile(os.path.join(contrib, "setup.py")):
        die("contrib/ghostrider-py missing in %s (incomplete source checkout)" % SRC_DIR)
    os.makedirs(out, exist_ok=True)
    os.makedirs(RUN_ROOT, exist_ok=True)
    log("building raptoreum_hash extension into %s (~30s)" % out)
    st = subprocess.run(
        [
            sys.executable,
            os.path.join(contrib, "setup.py"),
            "build_ext",
            "--build-lib", out,
            "--build-temp", os.path.join(RUN_ROOT, "pyext-build"),
        ],
        capture_output=True,
        text=True,
    )
    if st.returncode != 0:
        die("raptoreum_hash build failed:\n" + (st.stderr or "")[-4000:])
    if not any(f.startswith("raptoreum_hash") and f.endswith(".so") for f in os.listdir(out)):
        die("raptoreum_hash build produced no .so in %s" % out)
    return out


# ------------------------------------------------------------- the live env (_serve)

def pick_portseed():
    sys.path.insert(0, FRAMEWORK_DIR)
    from test_framework.util import PortSeed, p2p_port, rpc_port

    seed0 = os.getpid() % 1000000
    for attempt in range(400):
        seed = (seed0 + attempt) % 1000000
        PortSeed.n = seed
        ports = [p2p_port(i) for i in range(NUM_NODES)] + [
            rpc_port(i) for i in range(NUM_NODES)
        ]
        if all(port_free(p) for p in ports):
            return seed
    die("could not find a free port range for %d nodes" % NUM_NODES)


def write_env_json(env, p2p_ports, rpc_ports, is_txid, is_tx, cl_hash, cl_height, t_start):
    nodes = []
    for i, node in enumerate(env.nodes):
        dd = os.path.join(env.options.tmpdir, "node%d" % i)
        user, pw = None, None
        cookie = os.path.join(dd, "regtest", ".cookie")
        if os.path.isfile(cookie):
            with open(cookie) as f:
                user, pw = f.read().strip().split(":")
        nodes.append(
            {
                "idx": i,
                "role": "controller" if i == 0 else "smartnode",
                "pid": node.process.pid if node.process else None,
                "p2p_port": p2p_ports[i],
                "rpc_port": rpc_ports[i],
                "datadir": dd,
                "rpc_user": user,
                "rpc_password": pw,
            }
        )
    sporks = env.nodes[0].spork("show")
    qlist = env.nodes[0].quorum("list")
    # Core: IsSporkActive iff value < GetAdjustedTime() (spork.cpp) — 0 means
    # always on, large future values (e.g. 4070908800) mean off. Under
    # mocktime the adjusted time IS the mocked clock, so compare against it.
    adj_time = int(env.mocktime) if env.mocktime else int(time.time())
    # `quorum list` -> { "<type name>": [quorumHash, ...] }, newest first.
    current = qlist.get("llmq_test") or []
    data = {
        "version": 1,
        "ready": True,
        "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "pinned_commit": PINNED_COMMIT,
        "binary": os.environ.get("BITCOIND"),
        "runner_pid": os.getpid(),
        "tmpdir": env.options.tmpdir,
        "log_file": LOG_FILE,
        "duration_seconds": round(time.monotonic() - t_start, 1),
        "nodes": nodes,
        "faucet": {
            "idx": 0,
            "host": "127.0.0.1",
            "rpc_port": rpc_ports[0],
            "rpc_user": nodes[0]["rpc_user"],
            "rpc_password": nodes[0]["rpc_password"],
            "balance": float(env.nodes[0].getbalance()),
        },
        "sporks_enabled": sorted(k for k, v in sporks.items() if v < adj_time),
        "quorum": {"type": 100, "name": "llmq_test", "hash": current[0] if current else None},
        "mocktime": int(env.mocktime),
        "chain_time": (env.nodes[0].getblock(cl_hash) or {}).get("time"),
        "chainlock": {"block_hash": cl_hash, "height": cl_height},
        "islock": {"txid": is_txid, "instantlock": is_tx.get("instantlock")},
    }
    atomic_write_json(ENV_JSON, data)
    return data


def run_env_test(env, p2p_ports, rpc_ports):
    t_start = time.monotonic()
    env.log.info(
        "=== rl_env: controller + %d smartnodes; DIP3; LLMQ_5_60 quorum; IS+CL+spork22 ==="
        % MN_COUNT
    )

    # main() already ran setup_network(): controller + smartnodes up, DIP3
    # active (unconditional in regtest), sporks SPORK_2/SPORK_3 (InstantSend)
    # + SPORK_19 (ChainLocks) enabled, mnsync forced. Do NOT call it again.

    # Full mesh so txs/blocks propagate between every pair — otherwise only
    # node0-initiated connections exist (see feature_llmq_chainlocks.py).
    from test_framework.util import connect_nodes

    for i in range(len(env.nodes)):
        for j in range(i + 1, len(env.nodes)):
            connect_nodes(env.nodes[i], j)

    # DKG + special-tx-fee sporks (IS/CL were enabled by setup_network).
    # SPORK_22 is a FEE spork: 0 means asset txs are in maintenance; a nonzero
    # fee enables them (feature_assets.py uses 25600).
    env.nodes[0].spork("SPORK_17_QUORUM_DKG_ENABLED", 0)
    env.nodes[0].spork("SPORK_22_SPECIAL_TX_FEE", SPORK22_FEE)
    env.wait_for_sporks_same(timeout=60)

    env.log.info("Mining one LLMQ_5_60 quorum")
    env.mine_quorum()

    env.bump_mocktime(1)
    env.nodes[0].generate(1)
    tip = env.nodes[0].getbestblockhash()
    env.log.info("Waiting for ChainLock on %s" % tip)
    env.wait_for_chainlocked_block_all_nodes(tip, timeout=120)
    cl_height = env.nodes[0].getblockcount()
    env.log.info("ChainLock reached: height=%d hash=%s" % (cl_height, tip))

    # InstantSend lock on a real tx (faucet self-send keeps the relay path
    # inside the quorum; the wallet E2E suites drive their own txs)
    addr = env.nodes[0].getnewaddress()
    txid = env.nodes[0].sendtoaddress(addr, 1)
    env.log.info("Waiting for InstantSend lock on %s" % txid)
    env.wait_for_instantlock(txid, node=env.nodes[0], expected=True, timeout=120)
    tx = env.nodes[0].getrawtransaction(txid, True)
    env.log.info("IS lock reached: txid=%s instantlock=%s" % (txid, tx.get("instantlock")))

    # KEEP mocktime ON for the env's whole life (do NOT disable_mocktime()).
    # Quorums expire with block time: jumping to wall-clock here would leave
    # every quorum years stale, so none could InstantSend-lock new txs -- and
    # a special (asset) tx only enters a block once IS-locked (BlockAssembler
    # ::TestPackageTransactions -> IsTxSafeForMining rejects anything not
    # locked and younger than WAIT_FOR_ISLOCK_TIMEOUT=600s). With mocktime on,
    # block time creeps +1s/block (nTimePrev+1), the quorums stay valid, and
    # mine_until_confirmed() waits for the IS lock before mining each tx.
    env.sync_all()

    write_env_json(env, p2p_ports, rpc_ports, txid, tx, tip, cl_height, t_start)
    duration = time.monotonic() - t_start
    env.log.info("RL_ENV READY duration=%.1fs env_json=%s" % (duration, ENV_JSON))
    print("RL_ENV READY duration=%.1fs" % duration, flush=True)

    # Stay running until killed (SIGTERM/SIGINT set SHUTDOWN via handler).
    hb = 0
    while not SHUTDOWN[0]:
        time.sleep(1)
        hb += 1
        if hb % 30 == 0:
            env.log.info("RL_ENV alive: tip=%s" % env.nodes[0].getblockcount())


def cmd_serve():
    # A stale ready-marker from a previous run would fool the `up` parent.
    if os.path.isfile(ENV_JSON):
        os.remove(ENV_JSON)

    bin_path = find_raptoreumd()
    check_source_checkout()
    ext_dir = ensure_raptoreum_hash()
    os.makedirs(RUN_ROOT, exist_ok=True)
    seed = pick_portseed()
    tmpdir = os.path.join(RUN_ROOT, "run-%d" % int(time.time()))
    if os.path.exists(tmpdir):
        shutil.rmtree(tmpdir, ignore_errors=True)

    # Framework resolves binaries from config.ini's BUILDDIR; the env vars win.
    os.environ["BITCOIND"] = bin_path
    cli = os.path.join(SRC_DIR, "src", "raptoreum-cli")
    if os.path.isfile(cli):
        os.environ["BITCOINCLI"] = cli

    sys.path.insert(0, FRAMEWORK_DIR)
    sys.path.insert(0, ext_dir)  # raptoreum_hash extension
    from test_framework.test_framework import RaptoreumTestFramework
    from test_framework.util import p2p_port, rpc_port, PortSeed

    PortSeed.n = seed
    p2p_ports = [p2p_port(i) for i in range(NUM_NODES)]
    rpc_ports = [rpc_port(i) for i in range(NUM_NODES)]

    class RLEnv(RaptoreumTestFramework):
        def set_test_params(self):
            # P4-T2 decision 1: enforce Core's mainnet relay policy on every
            # harness node. Regtest defaults to accepting non-standard txs
            # (CRegTestParams fRequireStandard=false ⇒ -acceptnonstdtxn=1),
            # which hid policy bugs until mainnet (P3-G-F2). init.cpp
            # rejects -acceptnonstdtxn=0 only on RequireStandard (mainnet)
            # chains, so this tightens regtest without breaking it.
            self.set_raptoreum_test_params(
                NUM_NODES,
                MN_COUNT,
                extra_args=[["-acceptnonstdtxn=0"] for _ in range(NUM_NODES)],
                fast_dip3_enforcement=True,
            )

        def run_test(self):
            run_env_test(self, p2p_ports, rpc_ports)

    def handle_signal(signum, _frame):
        log("runner got signal %d — shutting down" % signum)
        SHUTDOWN[0] = True

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    env = RLEnv()
    sys.argv = [
        "rl_env.py",
        "--tmpdir", tmpdir,
        "--nocleanup",
        "--portseed", str(seed),
        "--loglevel", "INFO",
    ]
    log("framework starting (tmpdir=%s, portseed=%d, binary=%s)" % (tmpdir, seed, bin_path))
    env.main()  # runs setup/run_test/idle, stops nodes, sys.exit(0/1)


# ------------------------------------------------------------------ up / down

def electrum_pids():
    """pids of rl_electrum.py servers started for this RUN_ROOT (by cmdline)."""
    pids = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit() or int(entry) == os.getpid():
            continue
        try:
            with open("/proc/%s/cmdline" % entry, "rb") as f:
                cmd = f.read().replace(b"\x00", b" ").decode(errors="replace")
        except OSError:
            continue
        if "rl_electrum.py" in cmd and ELECTRUM_STATE in cmd:
            pids.append(int(entry))
    return pids


def load_electrum_state():
    try:
        with open(ELECTRUM_STATE) as f:
            st = json.load(f)
        return st if isinstance(st, dict) else None
    except (OSError, ValueError):
        return None


def stop_electrum():
    """Stop this RUN_ROOT's Electrum server(s); returns how many were running."""
    pids = electrum_pids()
    for pid in pids:
        kill_pid_tree(pid, signal.SIGTERM, timeout=10)
    for p in (ELECTRUM_STATE, ELECTRUM_STATE + ".tmp"):
        if os.path.isfile(p):
            os.remove(p)
    return len(pids)


def electrum_live(envj):
    """The running server's state when it serves THIS harness and answers on
    every port; None otherwise."""
    st = load_electrum_state()
    if not st or not st.get("ready"):
        return None
    pid = st.get("pid") or 0
    if not pid_alive(pid) or pid not in electrum_pids():
        return None
    if st.get("runner_pid") != envj.get("runner_pid"):
        return None
    for port in st.get("ports") or []:
        try:
            socket.create_connection(("127.0.0.1", int(port)), timeout=2).close()
        except OSError:
            return None
    return st


def cmd_electrum(args):
    """P6-X85: start (or reuse) the regtest Electrum server for this harness."""
    if args:
        die("usage: electrum")
    envj = require_env_json()
    os.makedirs(RUN_ROOT, exist_ok=True)
    import fcntl
    with open(ELECTRUM_LOCK, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)  # two callers never start two servers
        st = electrum_live(envj)
        if st is not None:
            log("electrum server already running (pid %d)" % st["pid"])
        else:
            stop_electrum()
            with open(ELECTRUM_LOG, "ab") as logf:
                child = subprocess.Popen(
                    [sys.executable, "-B", ELECTRUM_SCRIPT, "--env", ENV_JSON,
                     "--state", ELECTRUM_STATE, "--servers", str(ELECTRUM_SERVERS)],
                    stdout=logf,
                    stderr=subprocess.STDOUT,
                    stdin=subprocess.DEVNULL,
                    start_new_session=True,
                    env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
                )
            deadline = time.monotonic() + ELECTRUM_READY_TIMEOUT_S
            while True:
                st = load_electrum_state()
                if st and st.get("ready") and st.get("pid") == child.pid:
                    break
                if child.poll() is not None:
                    die("electrum server exited early (code %s) — log tail:\n%s"
                        % (child.returncode, tail_text(ELECTRUM_LOG)))
                if time.monotonic() > deadline:
                    kill_pid_tree(child.pid, signal.SIGKILL, timeout=5)
                    die("electrum server not ready after %ds — log tail:\n%s"
                        % (ELECTRUM_READY_TIMEOUT_S, tail_text(ELECTRUM_LOG)))
                time.sleep(0.5)
            log("electrum server started (pid %d) on %s" % (child.pid, ", ".join(st["endpoints"])))
    print("ELECTRUM_ENDPOINTS=%s" % ",".join(st["endpoints"]), flush=True)
    print("ELECTRUM_LOG=%s" % ELECTRUM_LOG, flush=True)
    return 0


def cmd_down(verbose=True):
    stopped = stop_electrum()
    if stopped and verbose:
        log("stopped %d electrum server(s)" % stopped)
    envj = load_env_json()
    if envj is None:
        killed = kill_stray_nodes()
        if verbose:
            log("no %s; killed %d stray node(s)" % (ENV_JSON, killed))
        return 0

    runner = envj.get("runner_pid", 0)
    if pid_alive(runner):
        if verbose:
            log("stopping runner pid %d" % runner)
        kill_pid_tree(runner, signal.SIGTERM, timeout=30)
    for n in envj.get("nodes", []):
        if pid_alive(n.get("pid") or 0):
            kill_pid_tree(n["pid"], signal.SIGTERM, timeout=10)
    killed = kill_stray_nodes()

    tmpdir = envj.get("tmpdir")
    if tmpdir and os.path.isdir(tmpdir):
        shutil.rmtree(tmpdir, ignore_errors=True)
    if os.path.isfile(ENV_JSON):
        os.remove(ENV_JSON)
    if verbose:
        cl = envj.get("chainlock") or {}
        log(
            "regtest env DOWN (last CL block %s @ %s; %d stray node(s) killed)"
            % (cl.get("block_hash"), cl.get("height"), killed)
        )
    return 0


def cmd_up(args=()):
    with_electrum = False
    for a in args:
        if a == "--electrum":
            with_electrum = True
        else:
            die("usage: up [--electrum]")
    t0 = time.monotonic()
    if load_env_json() is not None or kill_stray_nodes_probe():
        log("existing env found — tearing down before a fresh start")
        cmd_down(verbose=False)

    os.makedirs(RUN_ROOT, exist_ok=True)
    logf = open(LOG_FILE, "ab")
    child = subprocess.Popen(
        [sys.executable, os.path.abspath(__file__), "_serve"],
        stdout=logf,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    log("runner started (pid %d); waiting for CL block + IS lock (watchdog %ds)"
        % (child.pid, READY_TIMEOUT_S))

    state = {"offset": 0}
    deadline = t0 + READY_TIMEOUT_S
    while time.monotonic() < deadline:
        envj = load_env_json()
        if envj is not None and envj.get("ready"):
            duration = time.monotonic() - t0
            if duration > READY_TIMEOUT_S:
                die("env ready but took %.0fs (> %ds limit)" % (duration, READY_TIMEOUT_S))
            cl = envj["chainlock"]
            isl = envj["islock"]
            q = envj["quorum"]
            log(
                "regtest env UP in %.1fs — CL block %s @ %s, quorum %s, IS-locked tx %s (instantlock=%s)"
                % (
                    duration,
                    cl.get("block_hash"),
                    cl.get("height"),
                    (q.get("hash") or "?")[:16],
                    isl.get("txid"),
                    isl.get("instantlock"),
                )
            )
            log("ports: " + ", ".join(
                "node%d p2p=%d rpc=%d" % (n["idx"], n["p2p_port"], n["rpc_port"])
                for n in envj["nodes"]
            ))
            log("env json: %s (runner pid %d — `xtask regtest down` stops it)" % (ENV_JSON, envj.get("runner_pid")))
            print(
                "regtest UP duration=%.1fs chainlock=%s@%s islock=%s"
                % (duration, cl.get("block_hash"), cl.get("height"), isl.get("txid")),
                flush=True,
            )
            return cmd_electrum([]) if with_electrum else 0
        if child.poll() is not None:
            log("runner exited early (code %s) — log tail:\n%s" % (child.returncode, tail_text(LOG_FILE)))
            return 1
        chunk = read_new_lines(LOG_FILE, state)
        if chunk:
            sys.stdout.write(chunk)
            sys.stdout.flush()
        time.sleep(1)

    log("watchdog: env not ready after %ds — killing runner" % READY_TIMEOUT_S)
    kill_pid_tree(child.pid, signal.SIGKILL, timeout=5)
    kill_stray_nodes()
    if os.path.isfile(ENV_JSON):
        os.remove(ENV_JSON)
    log("log tail:\n" + tail_text(LOG_FILE))
    return 1


def kill_stray_nodes_probe():
    """True if any raptoreumd from this RUN_ROOT is still around."""
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            with open("/proc/%s/cmdline" % entry, "rb") as f:
                cmd = f.read().replace(b"\x00", b" ").decode(errors="replace")
        except OSError:
            continue
        if "raptoreumd" in cmd and RUN_ROOT in cmd:
            return True
    return False


# ----------------------------------------------------------------- operational verbs

def cmd_status():
    envj = load_env_json()
    if envj is None:
        print(json.dumps({"up": False}))
        return 3
    f = envj["faucet"]
    up = bool(pid_alive(envj.get("runner_pid", 0)))
    info = {"up": up, "runner_pid": envj.get("runner_pid")}
    if up:
        try:
            height = faucet_rpc(envj, "getblockcount", timeout=10)
            tip = faucet_rpc(envj, "getbestblockhash", timeout=10)
            blk = faucet_rpc(envj, "getblock", tip, timeout=10)
            qlist = faucet_rpc(envj, "quorum", "list", timeout=10)
            # Live spork state, not the `up`-time snapshot: the spork/mode
            # verbs change values after the env json is written. Same active
            # rule as write_env_json (IsSporkActive: value < AdjustedTime;
            # under mocktime that is the mocked clock stored in the json).
            sp = faucet_rpc(envj, "spork", "show", timeout=10)
            mt = envj.get("mocktime")
            adj = int(mt) if mt else int(time.time())
            info.update(
                {
                    "height": height,
                    "tip": tip,
                    "tip_chainlock": bool(blk.get("chainlock")),
                    "quorums_llmq_test": qlist.get("llmq_test"),
                    "faucet_balance": f.get("balance"),
                    "sporks_enabled": sorted(k for k, v in sp.items() if v < adj),
                }
            )
        except Exception as e:  # node answering slowly / RPC hiccup
            info["error"] = str(e)
            up = False
    # P6-X85: the Electrum server is optional; report it either way.
    est = electrum_live(envj) if up else None
    info["electrum"] = est["endpoints"] if est else None
    print(json.dumps(info, indent=2))
    return 0 if up else 3


def cmd_mine(args):
    if len(args) != 1:
        die("usage: mine N")
    n = int(args[0])
    if n < 1:
        die("N must be >= 1")
    envj = require_env_json()
    addr = faucet_rpc(envj, "getnewaddress")
    hashes = faucet_rpc(envj, "generatetoaddress", n, addr, timeout=mine_timeout(n))
    # generatetoaddress returns when node0 has the block; the rest of the mesh
    # takes a couple of seconds to relay it, and a wallet sync racing that
    # window stops at the old tip (P3-B4-10). Wait for whole-mesh convergence,
    # as _reorg_verb does.
    all_nodes_agree(envj, "getbestblockhash", label="mine %d" % n)
    log("mined %d block(s); tip=%s" % (n, hashes[-1]))
    print("mined %d blocks; tip=%s" % (n, hashes[-1]), flush=True)
    return 0


def _wait_islock_internal(envj, txid, budget_s):
    """Wait up to `budget_s` wall seconds for an ACTIVE InstantSend lock on
    node0: `getrawtransaction TXID 1` must report `instantlock_internal: true`
    (quorums_instantsend.cpp CInstantSendManager::IsLocked — the verified lock
    in the quorum DB). That is exactly the gate the miner's
    BlockAssembler::TestPackageTransactions uses (quorums_chainlocks.cpp
    IsTxSafeForMining: locked, or age >= WAIT_FOR_ISLOCK_TIMEOUT=600 s), so a
    mined block cannot drop the tx once this returns. A lock that arrived but
    is still in pendingInstantSendLocks does NOT count (P4-B5-F1).

    IS quorum signing and lock verification run on the mocked clock (as in the
    `fund` verb and the framework's wait_for_instantlock), so each poll first
    advances the clock 3 s. An RPC error (the broadcast has not reached node0
    yet) is treated as "not locked" and polled on.
    Returns (locked, elapsed_s, reason).
    """
    t0 = time.monotonic()
    seen = False
    while True:
        try:
            r = faucet_rpc(envj, "getrawtransaction", txid, True, timeout=10)
            seen = True
            if r.get("instantlock_internal"):
                return True, time.monotonic() - t0, ""
        except Exception:
            pass  # not on node0 yet (propagation) — keep polling
        left = budget_s - (time.monotonic() - t0)
        if left <= 0:
            break
        mock_bump(envj, 3)
        time.sleep(min(0.5, left))
    reason = "never seen by node0" if not seen else "no active lock within %.0f s" % budget_s
    return False, time.monotonic() - t0, reason


def cmd_mine_tx(args):
    """Mine the given txs, each only once node0 holds its IS lock (P4-T5-F1)."""
    if not args:
        die("usage: mine-tx TXID [TXID...]")
    txids = args
    envj = require_env_json()

    paths = {}
    lock_wait_used = 0
    for t in txids:
        locked, el, why = _wait_islock_internal(envj, t, MINETX_LOCK_WAIT_S)
        if locked:
            lock_wait_used += 1
            paths[t] = "IS lock held before the mine (%.1fs)" % el
        else:
            paths[t] = "no IS lock (%s) — mining anyway" % why

    addr = faucet_rpc(envj, "getnewaddress")
    faucet_rpc(envj, "generatetoaddress", 1, addr)
    mempool = set(faucet_rpc(envj, "getrawmempool"))
    for t in txids:
        if t not in mempool:
            paths[t] += "; in the first block"

    path3 = path601 = 0
    for t in txids:
        if t not in mempool:
            continue
        # Left out of the first block (unlocked and younger than 600 s): the
        # harness's 3 s bump path — advance the mocked clock a little and mine
        # until the lock lets it through.
        if mine_until_confirmed(envj, t):
            path3 += 1
            paths[t] += "; 3 s bump path"
            continue
        # Still stuck: age it past WAIT_FOR_ISLOCK_TIMEOUT (601 s > 600 s) and
        # mine once more (the P4-B5-F1 decisive check).
        mock_bump(envj, 601)
        faucet_rpc(envj, "generatetoaddress", 1, addr)
        if t in faucet_rpc(envj, "getrawmempool"):
            paths[t] += "; STILL MISSING after the 601 s age bump"
            continue
        path601 += 1
        paths[t] += "; 601 s age bump path"

    # Same whole-mesh convergence wait as `mine` (P3-B4-10).
    all_nodes_agree(envj, "getbestblockhash", label="mine-tx")
    still = [t for t in txids if t in faucet_rpc(envj, "getrawmempool")]
    tip = faucet_rpc(envj, "getbestblockhash")
    # The verb's stdout is swallowed by cargo test on success, so the path
    # decisions also go to a persistent log — the card's commit body needs
    # per-run counts of which path each tx took (lock wait / 3 s / 601 s).
    lines = ["%s mine-tx %s: %s" % (time.strftime("%F %T"), t[:12], paths[t]) for t in txids]
    lines.append(
        "%s mine-tx done: %d tx(s), lock_wait=%d 3s_path=%d 601s_path=%d missing=%d; tip=%s"
        % (time.strftime("%F %T"), len(txids), lock_wait_used, path3, path601, len(still), tip)
    )
    try:
        with open(os.path.join(RUN_ROOT, "mine-tx.log"), "a") as lf:
            lf.write("\n".join(lines) + "\n")
    except OSError:
        pass
    for t in txids:
        log("mine-tx %s: %s" % (t[:12], paths[t]))
    log(
        "mine-tx done: %d tx(s), lock_wait=%d 3s_path=%d 601s_path=%d missing=%d; tip=%s"
        % (len(txids), lock_wait_used, path3, path601, len(still), tip)
    )
    print(
        "mine-tx: %d tx(s); lock_wait=%d 3s_path=%d 601s_path=%d missing=%d"
        % (len(txids), lock_wait_used, path3, path601, len(still)),
        flush=True,
    )
    if still:
        die("mine-tx: not mined %s" % ", ".join(still))
    return 0


def _tip_chainlocked(envj):
    """(tip, chainlock_height|None, gap|None) from the faucet's view."""
    tip = faucet_rpc(envj, "getblockcount")
    cl = faucet_rpc(envj, "getbestchainlock")
    clh = cl.get("height") if isinstance(cl, dict) else cl
    gap = (tip - clh) if clh is not None else None
    return tip, clh, gap


def cmd_settle(_args):
    """Bring the env's ChainLock up to the tip (getbestchainlock == getblockcount).

    A plain `mine` keeps the tip chainlocked while the current quorum still
    covers it, but the e2e files advance the clock per-block (mocktime 3 then
    mine 1) over hundreds of blocks. When the tip lands beyond the last valid
    quorum and no new DKG has completed, the tip is NOT chainlocked. The
    scenario-1 chainlock wait can never form that DKG itself -- it only
    advances the mocked clock and syncs -- so an uncovered tip stalls it
    forever ("tip not chainlocked after 30 syncs", P4-T5).

    settle closes that gap at the source: loop (advance the mocked clock,
    mine a batch, wait for whole-mesh convergence) until a fresh quorum
    re-covers the tip. It is a no-op when the tip is already chainlocked.
    It must run in a mode where ChainLocks are on (full or regtest); in
    mainnet mode the CL spork is off and it hits the cap by design.
    """
    envj = require_env_json()
    addr = faucet_rpc(envj, "getnewaddress")
    tip, clh, gap = _tip_chainlocked(envj)
    if clh is not None and clh >= tip:
        log("settle: tip %s already chainlocked" % tip)
        print("settle: tip=%s chainlocked" % tip, flush=True)
        return 0
    log("settle: tip %s, best chainlock %s (gap %s) -- settling" % (tip, clh, gap))
    for i in range(SETTLE_MAX_CYCLES):
        mock_bump(envj, SETTLE_CLOCK_PER_CYCLE)
        faucet_rpc(envj, "generatetoaddress", SETTLE_MINE_PER_CYCLE, addr, timeout=mine_timeout(SETTLE_MINE_PER_CYCLE))
        all_nodes_agree(envj, "getbestblockhash", label="settle cycle %d" % i)
        tip, clh, gap = _tip_chainlocked(envj)
        if clh is not None and clh >= tip:
            log("settle: tip %s chainlocked after %d cycle(s)" % (tip, i + 1))
            print("settle: tip=%s chainlocked after %d cycle(s)" % (tip, i + 1), flush=True)
            return 0
    die(
        "settle: tip %s still not chainlocked after %d cycles "
        "(best chainlock %s) -- is ChainLock on (full/regtest mode)?" % (tip, SETTLE_MAX_CYCLES, clh)
    )


def cmd_fund(args):
    if len(args) != 2:
        die("usage: fund ADDR AMT")
    addr, amt = args[0], float(args[1])
    envj = require_env_json()
    txid = faucet_rpc(envj, "sendtoaddress", addr, amt)
    log("faucet sent %s RTM to %s (txid=%s)" % (amt, addr, txid))
    t0 = time.monotonic()
    locked = None
    while time.monotonic() - t0 < 60:
        try:
            locked = bool(faucet_rpc(envj, "getrawtransaction", txid, True, timeout=10).get("instantlock"))
            if locked:
                break
        except Exception:
            pass
        # IS relay runs on the mocked clock: advance it each poll, as the
        # framework's wait_for_instantlock does (bump 3s per 0.5s poll).
        mock_bump(envj, 3)
        time.sleep(0.5)
    log("IS lock: %s (%.0fs)" % ("yes" if locked else "not within 60s", time.monotonic() - t0))
    print("fund ok txid=%s instantlock=%s" % (txid, bool(locked)), flush=True)
    return 0


def cmd_mocktime(args):
    if len(args) != 1:
        die("usage: mocktime SECS (advance chain time by SECS from the tip; 0 = real time)")
    secs = int(args[0])
    envj = require_env_json()
    if secs == 0:
        target = 0  # wall-clock time (stales the quorums; use deliberately)
    else:
        # Advance from the tip's block time (the chain's "now" under mocktime),
        # NOT from wall-clock: jumping to real time would expire the quorums and
        # break IS locking of new txs. This fork's getblockchaininfo has no
        # "time" key, so read it from the tip block itself; and setmocktime
        # takes SECONDS (util/time.cpp stores the value as-is — no *1000).
        tip = faucet_rpc(envj, "getbestblockhash")
        base = faucet_rpc(envj, "getblock", tip)["time"]
        target = int(base + secs)
    for n in envj["nodes"]:
        rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"], "setmocktime", target)
    fresh = dict(envj or {})
    fresh["mocktime"] = target
    atomic_write_json(ENV_JSON, fresh)
    log("mocktime set to %s on %d node(s)" % (target, len(envj["nodes"])))
    print("mocktime=%d" % target, flush=True)
    return 0


# ------------------------------------------ P3-T1: spork / mode / reorg / rpc

def resolve_spork(name_or_id):
    """Accept a supported spork by name or by SporkId; die on anything else.

    Argument parsing only (no env access), so it is testable without nodes.
    """
    s = str(name_or_id).strip()
    if s in SUPPORTED_SPORKS:
        return s
    if s.isdigit():
        for name, spid in SUPPORTED_SPORKS.items():
            if spid == int(s):
                return name
    die(
        "unsupported spork %r (supported: %s)"
        % (
            s,
            ", ".join(
                "%s (%d)" % (n, i)
                for n, i in sorted(SUPPORTED_SPORKS.items(), key=lambda kv: kv[1])
            ),
        )
    )


def spork_target_value(state):
    """on -> 0 (always active); off -> SPORK_OFF_TS (year 2100, never active)."""
    if state == "on":
        return 0
    if state == "off":
        return SPORK_OFF_TS
    die("spork state must be 'on' or 'off' (got %r)" % state)


def parse_rpc_json_args(strings):
    """`rpc` arguments: try JSON first (numbers/bools/objects/arrays), else string."""
    out = []
    for a in strings:
        try:
            out.append(json.loads(a))
        except ValueError:
            out.append(a)
    return out


def node_rpc(envj, idx, method, *params, **kw):
    for n in envj["nodes"]:
        if n["idx"] == idx:
            return rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"], method, *params, **kw)
    die(
        "node %d not in %s (have nodes %s)"
        % (idx, ENV_JSON, ", ".join(str(n["idx"]) for n in envj["nodes"]))
    )


def all_nodes_agree(envj, method, params=(), deadline=CONVERGE_TIMEOUT_S, label=""):
    """Poll `method` on every node until all results agree (or die after deadline).

    Port of the framework's wait_for_sporks_same pattern: the signed spork
    broadcast (CSporkMessage::Relay) and block relay take a couple of seconds
    to reach every peer in the mesh, so poll until the whole mesh reports the
    same value instead of trusting node0's first answer.
    """
    t0 = time.monotonic()
    last = None
    while time.monotonic() - t0 < deadline:
        try:
            vals = [
                json.dumps(
                    rpc(n["rpc_port"], n["rpc_user"], n["rpc_password"], method, *params, timeout=10),
                    sort_keys=True,
                    default=str,
                )
                for n in envj["nodes"]
            ]
            if len(set(vals)) == 1:
                return json.loads(vals[0])
            last = vals
        except Exception:
            last = None  # slow answer / node mid-processing: keep polling
        time.sleep(1)
    die("%s: nodes did not agree within %ds (last reads: %s)" % (label or method, deadline, last))


def refresh_sporks_json():
    """Recompute the env json's sporks_enabled from node0's live `spork show`.

    Same active rule as write_env_json: Core's IsSporkActive is value <
    AdjustedTime, and under mocktime the adjusted time IS the mocked clock
    stored in the env json (reloaded from disk: a verb just above may have
    advanced it).
    """
    fresh = load_env_json()
    if fresh is None:
        return
    sp = faucet_rpc(fresh, "spork", "show")
    mt = fresh.get("mocktime")
    adj = int(mt) if mt else int(time.time())
    fresh["sporks_enabled"] = sorted(k for k, v in sp.items() if v < adj)
    atomic_write_json(ENV_JSON, fresh)
    return fresh["sporks_enabled"]


def cmd_spork(args):
    if len(args) != 2:
        die("usage: spork <name|id> on|off")
    name = resolve_spork(args[0])
    value = spork_target_value(args[1])
    envj = require_env_json()
    # Advance the mocked clock BEFORE signing: a spork message is only
    # accepted by peers if its nTimeSigned is STRICTLY newer than the one
    # stored for the same id+signer (CSporkManager::ProcessSpork, spork.cpp —
    # equal timestamps log "seen" and drop the message). The env's clock
    # stays put after `up`, so without this bump every re-toggle after the
    # first one dies on the peers. +1 s is monotonic and matches the
    # per-block clock creep the rest of the harness runs on.
    mock_bump(envj, 1)
    faucet_rpc(envj, "spork", name, value)
    log(
        "spork %s -> %d on node0; waiting for all %d nodes to agree"
        % (name, value, len(envj["nodes"]))
    )
    all_nodes_agree(envj, "spork", ("show",), label="spork %s" % name)
    refresh_sporks_json()
    log("spork %s %s — agreed on all nodes" % (name, args[1]))
    print("spork %s %s — all %d nodes agree" % (name, args[1], len(envj["nodes"])), flush=True)
    return 0


def cmd_mode(args):
    if len(args) != 1:
        die("usage: mode mainnet|full")
    mode = args[0]
    if mode == "mainnet":
        # mainnet today: InstantSend and ChainLocks are both off
        plan = (("SPORK_2_INSTANTSEND_ENABLED", "off"), ("SPORK_19_CHAINLOCKS_ENABLED", "off"))
    elif mode == "full":
        plan = (("SPORK_2_INSTANTSEND_ENABLED", "on"), ("SPORK_19_CHAINLOCKS_ENABLED", "on"))
    else:
        die("mode must be 'mainnet' or 'full' (got %r)" % mode)
    for name, state in plan:
        cmd_spork([name, state])
    on = mode == "full"
    log("mode %s: sporks 2 and 19 %s" % (mode, "on" if on else "off"))
    print("mode %s — sporks 2 and 19 %s" % (mode, "on" if on else "off"), flush=True)
    return 0


def _reorg_verb(args, verb, rpc_method):
    if len(args) != 1:
        die("usage: %s <blockhash>" % verb)
    h = args[0].strip()
    if len(h) != 64 or any(c not in "0123456789abcdefABCDEF" for c in h):
        die("%s: blockhash must be 64 hex chars (got %r)" % (verb, args[0]))
    envj = require_env_json()
    log(
        "%s %s on all %d nodes; waiting for the mesh to agree on the tip"
        % (rpc_method, h[:16], len(envj["nodes"]))
    )
    # invalidateblock/reconsiderblock is per-node state: the mesh only
    # converges once every node has processed it, so run the RPC on every
    # node, not just the faucet (P3-B4-10).
    for n in envj["nodes"]:
        node_rpc(envj, n["idx"], rpc_method, h)
    tip = all_nodes_agree(envj, "getbestblockhash", label="%s %s" % (verb, h[:16]))
    print("%s %s — all %d nodes agree on tip %s" % (verb, h, len(envj["nodes"]), tip), flush=True)
    return 0


def cmd_invalidate(args):
    return _reorg_verb(args, "invalidate", "invalidateblock")


def cmd_reconsider(args):
    return _reorg_verb(args, "reconsider", "reconsiderblock")


def cmd_rpc(args):
    if len(args) < 2:
        die("usage: rpc <node-index> <method> [json-args...]")
    idx_s, method = args[0], args[1]
    try:
        idx = int(idx_s)
    except ValueError:
        die("rpc: node-index must be an integer (got %r)" % idx_s)
    if method.lower() in REFUSED_RPC_METHODS:
        die("rpc: refusing %r — %s" % (method, REFUSED_RPC_METHODS[method.lower()]))
    envj = require_env_json()
    params = parse_rpc_json_args(args[2:])
    res = node_rpc(envj, idx, method, *params)
    print(json.dumps(res, indent=2, default=str), flush=True)
    return 0


def ensure_assets_ready(envj):
    """Bring the env to a state where asset RPCs work (idempotent).

    Assets need two gates open:
    1. Round Voting (the update behind Updates().IsAssetsActive) — active by
       ASSET_CHAIN_HEIGHT on regtest (feature_assets.py mines to 830).
    2. SPORK_22_SPECIAL_TX_FEE nonzero (0 = "Under maintenance").
    """
    info = faucet_rpc(envj, "getblockchaininfo", timeout=60)
    status = ((info.get("rip1_softforks") or {}).get("Round Voting") or {}).get("status")
    h = info.get("blocks", 0)
    if status != "active":
        log("assets: Round Voting %r at height %d — mining to %d" % (status, h, ASSET_CHAIN_HEIGHT))
        addr = faucet_rpc(envj, "getnewaddress")
        # Bare generatetoaddress batches pin the mock clock while block time
        # advances, so no DKG session completes: the height-150 quorum would be
        # stale by 830 (signingActiveQuorumCount * dkgInterval = 60 blocks), so
        # special txs never IS-lock (IsTxSafeForMining). Sessions run on the
        # mocked clock, so mine one full session window per batch and advance
        # the mock clock ahead of it (the framework's mine_quorum bumps per
        # phase) — a quorum then commits inside every window and fresh signing
        # quorums exist by the asset gate.
        while h < ASSET_CHAIN_HEIGHT:
            batch = min(LLMQ_TEST_DKG_INTERVAL, ASSET_CHAIN_HEIGHT - h)
            mock_bump(envj, 3)
            faucet_rpc(envj, "generatetoaddress", batch, addr, timeout=mine_timeout(batch))
            h += batch
            time.sleep(0.5)  # let the DKG phase handler process the window
        status = ((faucet_rpc(envj, "getblockchaininfo", timeout=60).get("rip1_softforks") or {}).get("Round Voting") or {}).get("status")
        log("assets: chain at %d, Round Voting %r" % (h, status))
        if status != "active":
            die("assets: Round Voting still %r at height %d (need ~%d+)" % (status, h, ASSET_CHAIN_HEIGHT))
    spk = faucet_rpc(envj, "spork", "show")
    if spk.get("SPORK_22_SPECIAL_TX_FEE", 0) == 0:
        log("assets: opening SPORK_22 (fee %d)" % SPORK22_FEE)
        faucet_rpc(envj, "spork", "SPORK_22_SPECIAL_TX_FEE", SPORK22_FEE)
        time.sleep(3)  # let the spork propagate to the mesh


def _asset_in_index(envj, asset_id):
    """True when the faucet's asset-metadata index holds `asset_id`.

    The index is populated from the NewAsset payload when the create tx's
    block connects; it can lag that connect on a long-lived env (a reorg
    rolls the block back first), and `mintasset`/`sendasset` refuse an id the
    index does not know ("Asset metadata not found").
    """
    la = faucet_rpc(envj, "listassets")
    # The node's listassets maps the asset NAME (key) to {"Asset_Id": <id>} —
    # note the capital I: a field named Asset_id never matches.
    for meta in la.values():
        if isinstance(meta, dict) and meta.get("Asset_Id") == asset_id:
            return True
    return False


def _resend_wallet_tx(envj, txid):
    """Re-broadcast a tx the faucet wallet still holds, if it is not mined.

    After a reorg (or a mempool drop) the create tx is unmined again but the
    wallet keeps it; re-broadcasting puts it back in front of the miner.
    Returns True when a re-broadcast happened.
    """
    try:
        info = faucet_rpc(envj, "gettransaction", txid)
    except RuntimeError as e:
        log("recovery: %s unknown to the faucet wallet (%s)"
            % (txid, str(e).strip()[:160]))
        return False
    if info.get("blockhash"):
        return False
    raw = faucet_rpc(envj, "getrawtransaction", txid)
    faucet_rpc(envj, "sendrawtransaction", raw)
    log("recovery: re-broadcast %s (wallet copy)" % txid)
    return True


def _confirm_and_index(envj, asset_id, what, deadline_secs=180):
    """Wait until `asset_id` is mined AND in the metadata index.

    Maturity, per the P6-FSHOTS scene contract: the create tx must be in a
    block (verified via the wallet, _tx_mined) and the node must have indexed
    its NewAsset payload (listassets) before mint/send run against it. If
    either side lags, re-broadcast the wallet's copy (it may have been
    reorged out) and mine again before giving up.
    """
    t0 = time.monotonic()
    addr = faucet_rpc(envj, "getnewaddress")
    while True:
        mined = _tx_mined(envj, asset_id)
        indexed = mined and _asset_in_index(envj, asset_id)
        if indexed:
            break
        if time.monotonic() - t0 > deadline_secs:
            break
        if not mined and _resend_wallet_tx(envj, asset_id):
            log("%s: re-broadcast %s (wallet copy) and mining toward it"
                % (what, asset_id))
        mock_bump(envj, 3)
        faucet_rpc(envj, "generatetoaddress", 1, addr)
        time.sleep(5)
    if not _asset_in_index(envj, asset_id):
        die("%s: %s not usable after %ds — mined=%s, indexed=%s "
            "(asset metadata index stale on this env?)"
            % (what, asset_id, int(time.monotonic() - t0),
               _tx_mined(envj, asset_id), _asset_in_index(envj, asset_id)))
    _mesh_converged(envj)


def _mesh_converged(envj, deadline_secs=180):
    """Wait until EVERY node in the env reports the same tip.

    The wallet learns about blocks only through the mesh peers it dials (any
    subset of the five nodes). On a long-lived env a smartnode's relay can go
    cold and lag the miner by several blocks for minutes — the P6-W6b
    "cold-mesh" stall: the scene issued create+mint+send (tip 836) while the
    wallet's two live peers (both smartnodes) kept announcing 833 through the
    whole 240 s row-wait, so the wallet sat "caught up" at 833 and the asset
    rows never appeared. Mining one block on the controller re-announces the
    tip and pulls a lagging peer back (getblocks from its last height), so we
    nudge until the mesh agrees before the scene's wait window starts.
    """
    t0 = time.monotonic()
    addr = faucet_rpc(envj, "getnewaddress")
    while True:
        tips = []
        for n in envj["nodes"]:
            try:
                info = rpc(
                    n["rpc_port"], n["rpc_user"], n["rpc_password"],
                    "getblockchaininfo", timeout=20,
                )
                tips.append(info.get("blocks", -1))
            except Exception as e:  # noqa: BLE001 — one dead RPC is one lagging vote
                tips.append(-1)
                log("mesh: node %d RPC failed (%s)" % (n["idx"], str(e).strip()[:80]))
        if tips and min(tips) == max(tips) and max(tips) > 0:
            if int(time.monotonic() - t0) > 5:
                log("mesh: converged at tip %d after %ds"
                    % (max(tips), int(time.monotonic() - t0)))
            return
        if time.monotonic() - t0 > deadline_secs:
            die("mesh: nodes out of sync after %ds (tips=%s) — the wallet "
                "would sit on a stale tip" % (int(time.monotonic() - t0), tips))
        mock_bump(envj, 3)
        faucet_rpc(envj, "generatetoaddress", 1, addr)
        time.sleep(5)


def cmd_create_asset(args):
    if not args:
        die("usage: create-asset NAME [--maxmint N] [--decimals D] [--nft]")
    envj = require_env_json()
    ensure_assets_ready(envj)
    name = args[0].upper()  # root assets must be uppercase
    opts = {"maxmint": 1000, "decimals": 2, "nft": False}
    i = 1
    while i < len(args):
        if args[i] == "--maxmint":
            opts["maxmint"] = int(args[i + 1]); i += 2
        elif args[i] == "--decimals":
            opts["decimals"] = int(args[i + 1]); i += 2
        elif args[i] == "--nft":
            opts["nft"] = True; i += 1
        else:
            die("unknown option %s" % args[i])
    owner = faucet_rpc(envj, "getnewaddress")
    payload = {
        "name": name,
        "updatable": True,
        "is_root": True,
        "isunique": opts["nft"],
        "decimalpoint": opts["decimals"],
        "maxMintCount": opts["maxmint"],
        "referenceHash": "",
        "type": 0,
        "targetAddress": owner,
        "issueFrequency": 0,
        "amount": 100,
        "ownerAddress": owner,
    }
    # createasset takes params[0] as a JSON *object* (request.params[0].get_obj()).
    res = faucet_rpc(envj, "createasset", payload)
    txid = res.get("txid") if isinstance(res, dict) else res
    if not mine_until_confirmed(envj, txid):
        # The locked tries exhausted without a quorum signing: the wallet's
        # copy may still be live (or reorged back out) — re-arm and confirm once more.
        _resend_wallet_tx(envj, txid)
        if not mine_until_confirmed(envj, txid):
            die("create-asset: tx %s still unconfirmed (not IS-locked?)" % txid)
    # Maturity: the node's asset-metadata index must hold the NewAsset payload
    # before mint/send can use the id (lagging on a long-lived env; P6-F002-F1).
    _confirm_and_index(envj, txid, "create-asset")
    la = faucet_rpc(envj, "listassets")
    log("created asset %r (txid=%s) — listassets=%d entry(ies)" % (name, txid, len(la)))
    print("create-asset ok name=%s txid=%s" % (name, txid), flush=True)
    return 0


def cmd_mint_asset(args):
    """Mint the asset's distribution `amount` to its target address.

    `create-asset` only writes asset metadata (a CNewAssetTx) — with the
    default type=0 (manual) distribution nothing is issued until someone
    mints. This is the prerequisite for `send-asset`: the faucet wallet must
    hold the asset (and RTM for the special-tx fee) before it can transfer.
    """
    if len(args) != 1:
        die("usage: mint-asset ASSETID (the txid `create-asset` returned)")
    envj = require_env_json()
    ensure_assets_ready(envj)
    asset_id = args[0]
    # Maturity: the create tx must be mined and the metadata index updated
    # before mintasset can use the id (re-broadcast + re-mine if a reorg lagged).
    _confirm_and_index(envj, asset_id, "mint-asset")
    res = faucet_rpc(envj, "mintasset", asset_id)
    txid = res.get("txid") if isinstance(res, dict) else res
    if not mine_until_confirmed(envj, txid):
        die("mint-asset: mint tx %s still unconfirmed (not IS-locked?)" % txid)
    log("minted asset %s (txid=%s)" % (asset_id, txid))
    print("mint-asset ok asset=%s txid=%s" % (asset_id, txid), flush=True)
    return 0


def cmd_send_asset(args):
    if len(args) < 3:
        die("usage: send-asset ASSETID AMOUNT ADDRESS [change_address [asset_change_address]]")
    envj = require_env_json()
    ensure_assets_ready(envj)
    # Maturity: the metadata index must know the asset (and the mint must be
    # mined, so the faucet actually holds it) before sendasset can use the id.
    _confirm_and_index(envj, args[0], "send-asset")
    params = [args[0], float(args[1]), args[2]] + args[3:]
    txid = faucet_rpc(envj, "sendasset", *params)
    if not mine_until_confirmed(envj, txid):
        die("send-asset: send tx %s still unconfirmed (not IS-locked?)" % txid)
    log("sent asset %s x%s to %s (txid=%s)" % (args[0], args[1], args[2], txid))
    print("send-asset ok txid=%s" % txid, flush=True)
    return 0


def cmd_e2e():
    """G1 smoke (PLAN §9.5): env up, tip ChainLocked, a fresh tx IS-locks."""
    envj = load_env_json()
    if envj is None or not envj.get("ready") or not pid_alive(envj.get("runner_pid", 0)):
        log("env not up — starting it (blocking until ready)")
        rc = cmd_up()
        if rc != 0:
            return rc
        envj = load_env_json()

    f = envj["faucet"]
    tip = faucet_rpc(envj, "getbestblockhash", timeout=30)
    blk = faucet_rpc(envj, "getblock", tip, timeout=30)
    if not blk.get("chainlock"):
        log("tip not chainlocked yet — mining 1 block")
        faucet_rpc(envj, "generatetoaddress", 1, faucet_rpc(envj, "getnewaddress"))
        tip = faucet_rpc(envj, "getbestblockhash", timeout=30)
    # A fresh block's ChainLock arrives on the mocked clock (the framework's
    # wait_for_chainlocked_block bumps 1s per poll), so poll with bumps instead
    # of a single immediate re-check.
    t0 = time.monotonic()
    while not blk.get("chainlock") and time.monotonic() - t0 < 60:
        mock_bump(envj, 1)
        time.sleep(0.5)
        blk = faucet_rpc(envj, "getblock", tip, timeout=30)
    if not blk.get("chainlock"):
        die("e2e: tip %s is not chainlocked" % tip)
    log("e2e: tip %s @ %s is chainlocked" % (tip, blk.get("height")))

    addr = faucet_rpc(envj, "getnewaddress")
    txid = faucet_rpc(envj, "sendtoaddress", addr, 1)
    t0 = time.monotonic()
    locked = False
    while time.monotonic() - t0 < 120:
        try:
            locked = bool(faucet_rpc(envj, "getrawtransaction", txid, True, timeout=10).get("instantlock"))
            if locked:
                break
        except Exception:
            pass
        # IS relay runs on the mocked clock: advance it each poll, as the
        # framework's wait_for_instantlock does (bump 3s per 0.5s poll).
        mock_bump(envj, 3)
        time.sleep(0.5)
    if not locked:
        die("e2e: tx %s did not IS-lock within 120s (env may need `mine N` for a fresh quorum)" % txid)
    log("e2e: fresh tx %s IS-locked in %.1fs" % (txid, time.monotonic() - t0))
    print("regtest e2e OK: tip chainlocked, fresh tx IS-locked (env left running)", flush=True)
    return 0


# ----------------------------------------------------------------------- main

def usage():
    print(__doc__)
    return 1


def main():
    argv = sys.argv[1:]
    if not argv or argv[0] in ("-h", "--help"):
        return usage()
    verb, rest = argv[0], argv[1:]

    if verb == "_serve":
        # The framework (mininode.py) needs asyncore — re-exec under a python
        # that still ships it before anything imports test_framework.
        py = find_framework_python()
        if py and os.path.realpath(py) != os.path.realpath(sys.executable):
            log("re-execing _serve under %s (current %s lacks asyncore)" % (py, sys.executable))
            os.execv(py, [py, os.path.abspath(__file__), "_serve"])
        cmd_serve()
        return 0

    table = {
        "up": cmd_up,
        "electrum": cmd_electrum,
        "down": lambda rest: cmd_down(),
        "status": lambda rest: cmd_status(),
        "mine": cmd_mine,
        "mine-tx": cmd_mine_tx,
        "fund": cmd_fund,
        "mocktime": cmd_mocktime,
        "settle": cmd_settle,
        "spork": cmd_spork,
        "mode": cmd_mode,
        "invalidate": cmd_invalidate,
        "reconsider": cmd_reconsider,
        "rpc": cmd_rpc,
        "create-asset": cmd_create_asset,
        "mint-asset": cmd_mint_asset,
        "send-asset": cmd_send_asset,
        "e2e": lambda rest: cmd_e2e(),
    }
    fn = table.get(verb)
    if fn is None:
        die(
            "unknown verb %r (up|electrum|down|status|mine|mine-tx|settle|fund|mocktime|spork|mode|invalidate|"
            "reconsider|rpc|create-asset|mint-asset|send-asset|e2e)" % verb
        )
    return fn(rest)


if __name__ == "__main__":
    sys.exit(main())
