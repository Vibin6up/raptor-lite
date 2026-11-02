#!/bin/sh
# mainnet-spend — gated mainnet spend acceptance suite (PLAN §9.4, card
# P3-B5-1; funded from the local node's faucet, not from an operator).
#
# What it does (one run):
#   0. refuses unless RL_ALLOW_MAINNET_SPEND=1 (PLAN §8.4; AGENTS.md rule 9 —
#      only the phase gate sets it; build/review cards never run this suite);
#   1. aborts unless the node wallet's label rl-test-faucet exists AND the
#      wallet holds >= 10 RTM of confirmed spendable UTXOs (wallet-wide
#      listunspent minconf 1 — sendtoaddress spends wallet-wide and puts
#      change on a NEW unlabeled address, so the label's own balance is NOT
#      the floor; the label-only read false-negatived P3-G5);
#   2. first run: creates the Raptor Lite test wallet (rl-cli create, name
#      rl-test, random password) in ~/.local/share/raptor-lite-tests/mainnet
#      and writes ~/.config/raptor-lite-tests/mainnet.env (chmod 600) holding
#      the password, the wallet's xpub and RL_TEST_BIRTH (the node height at
#      creation — the wallet's birthday for mainnet-ro's birthday restore);
#      every later run reuses that file;
#   3. receive test: the node sends 1 RTM to the test wallet (sendtoaddress);
#      the CLI is polled (`sync` then `history`, sync is one-shot) until the
#      tx shows confirmed/instant/final in the CLI history AND the node's
#      gettransaction reports >= SUCCESS_CONFS (2) confirmations — success
#      at 2 confirmations (Michael 11-02, for testing purposes and time
#      management); a CLI `final` is recorded if seen, never waited for;
#   4. send test: the test wallet sends 0.5 RTM to a fresh node address
#      (rl-cli send); the same success rule applies, and the node's
#      gettransaction must show the 0.5 RTM receipt (amount check);
#   5. prints one JSON line:
#        {"recv_txid":…,"send_txid":…,"pending_s":…,"confirmed_s":…,"final_s":…,"success_confs":…,"recv_success_s":…,"send_success_s":…,"fees_sats":…}
#      pending_s/confirmed_s = seconds since run start when the received tx
#      first showed that status in the CLI history; final_s is null when
#      Final wasn't seen; recv_success_s/send_success_s = seconds since run
#      start when each tx succeeded (CLI success level + node >= 2 confs).
#
# Caps: at most 5 RTM moved per run (1 + 0.5 today; guarded before any send)
# and a 90-minute run budget (checked at every poll). Secrets (the password,
# the one-shot mnemonic) are never printed: the CLI stdout is captured,
# parsed and discarded; mainnet.env holds only password + xpub + birth
# height (the mnemonic is intentionally NOT stored — PLAN §8.4
# residual-risk note, the wallet is disposable and re-fundable from the
# faucet).
#
# --dry-run: after the RL_ALLOW_MAINNET_SPEND check it prints the plan and
# exits 0 WITHOUT any wallet RPC (no node call, no rl-cli call, no env file
# read) — nothing is sent, nothing is created.
#
# --selftest: runs the card's tests against a stub node RPC (python3 HTTP
# server) and a stub rl-cli (python3 argv shim): refuses without the
# variable (twice: unset, =0), refuses on an unfunded faucet, the
# wallet-wide faucet floor (P3-G-F3: label addresses hold nothing but the
# wallet holds 50 RTM -> passes; wallet 5 RTM -> aborts), --dry-run before
# any wallet RPC, a full receive+send happy path (success at 2
# confirmations: the CLI at confirmed/instant/final plus the node's
# gettransaction at >= 2; a CLI final is recorded, never waited for), the
# CLI capped at confirmed so Final is never seen (PASS with final_s null),
# the node reporting 1 confirmation for the first polls then 2 (success
# only after it reads 2), and a reuse-path run from a pre-seeded env file
# (the password must reach the CLI as RL_VAULT_PASSWORD). It never touches
# the network or a real wallet.
#
# Prerequisites for a REAL run (operator, P3 gate): the local mainnet node
# (RPC 127.0.0.1:18776) with an address labeled rl-test-faucet and >= 10 RTM
# of confirmed spendable UTXOs in the wallet (wallet-wide — the label's own
# balance may sit lower, change included, see step 1); rl-cli built and on
# PATH (or RL_SPEND_CLI pointing at it).
#
# Env:
#   RL_ALLOW_MAINNET_SPEND  must be exactly "1" (the phase gate sets it)
#   RL_RPC_URL              node RPC (default http://127.0.0.1:18776)
#   RL_RPC_COOKIE           node RPC cookie (default
#                          ~/.cache/raptor-lite/p0-04-node/.cookie)
#   RL_SPEND_CLI            rl-cli binary (default: rl-cli on PATH)
#   RL_SPEND_DATA_DIR       wallet dir (default
#                          ~/.local/share/raptor-lite-tests/mainnet)
#   RL_SPEND_ENV_FILE       env file (default
#                          ~/.config/raptor-lite-tests/mainnet.env)
#   RL_SPEND_POLL_SECS      poll interval in the wait loops (default 5)

set -u

SUITE="mainnet-spend"

WALLET_NAME="rl-test"
FAUCET_LABEL="rl-test-faucet"
FAUCET_FLOOR_SATS=1000000000   # 10 RTM
RECV_SATS=100000000            # 1 RTM receive test
SEND_SATS=50000000             # 0.5 RTM send test
MAX_MOVED_SATS=500000000       # <= 5 RTM moved per run (PLAN §8.4)
RUN_DEADLINE_S=5400            # 90-minute run budget
SYNC_STEP_S=20                 # per-`sync` timeout cap (exit 5 tolerated)
FINAL_CONFS=6                  # the CLI's Final rule: 6 confirmations (PLAN §9.4); the suite no longer
                               # waits for it
SUCCESS_CONFS=2                # success at 2 confirmations (Michael 11-02: for testing purposes and time
                               # management)


RPC_URL="${RL_RPC_URL:-http://127.0.0.1:18776}"
RPC_COOKIE="${RL_RPC_COOKIE:-$HOME/.cache/raptor-lite/p0-04-node/.cookie}"
CLI="${RL_SPEND_CLI:-rl-cli}"
DATA_DIR="${RL_SPEND_DATA_DIR:-$HOME/.local/share/raptor-lite-tests/mainnet}"
ENV_FILE="${RL_SPEND_ENV_FILE:-$HOME/.config/raptor-lite-tests/mainnet.env}"
POLL_SECS="${RL_SPEND_POLL_SECS:-5}"
RPC_URL=${RPC_URL%/}           # the node answers JSON-RPC on the root path only

# ---------------------------------------------------------------------------
# helpers

fail_top() {
    printf '%s: FAIL — %s\n' "$SUITE" "$1" >&2
    exit 1
}

usage() {
    printf 'usage: %s [--dry-run] [--selftest]\n' "$0" >&2
}

# One-line node JSON-RPC call (same shape as mainnet-ro's rpc_call).
rpc_call() {
    # $1 = method name, $2 = JSON params array
    curl -s --max-time 10 -X POST -H 'Content-Type: application/json' \
        -u "$RPC_AUTH" \
        --data "{\"jsonrpc\":\"1.0\",\"id\":\"$SUITE\",\"method\":\"$1\",\"params\":$2}" \
        "$RPC_URL/"
}

# rl-cli wrapper: the global flags come first (data dir + network), the
# password never rides on the command line (RL_VAULT_PASSWORD is exported).
cli() {
    "$CLI" --data-dir "$DATA_DIR" --network main "$@"
}

# ---------------------------------------------------------------------------
# selftest (card P3-B5-1 tests) — stubbed node RPC + stubbed rl-cli

selftest() {
    if ! command -v python3 >/dev/null 2>&1; then
        fail_top "--selftest requires python3 (for the stub node + stub CLI)"
    fi
    for tool in curl jq timeout mktemp; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            fail_top "required tool '$tool' is missing (required, not a skip condition)"
        fi
    done

    SUITE_ABS=$(cd "$(dirname -- "$0")" && pwd)/$(basename -- "$0")
    WORK=$(mktemp -d "${TMPDIR:-/tmp}/mainnet-spend-selftest.XXXXXX") || fail_top "mktemp failed"
    # shellcheck disable=SC2329  # invoked via the trap below
    cleanup_selftest() {
        for f in "$WORK"/node-*.pid; do
            [ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null
        done
        rm -rf "$WORK"
    }
    trap cleanup_selftest EXIT INT TERM

    # --- stub node: one JSON-RPC HTTP server, scripted faucet balance ------
    cat > "$WORK/stub_node.py" <<'STUB_NODE_PY'
import json, os, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
FAUCET_RTM = float(sys.argv[2])
CHANGE_RTM = float(sys.argv[3])
STATE_DIR = sys.argv[4]
LOG_FILE = sys.argv[5]

RECV_TXID = "a1" * 32
SEND_TXID = "b2" * 32
FAUCET_ADDR = "RSTUBFaucetAddr0000000000000000000000000"
CHANGE_ADDR = "RSTUBChangeAddr0000000000000000000000000"
DEST_ADDR = "RSTUBDestAddr0000000000000000000000000"

LOCK = threading.Lock()
BLOCKS = 0

def log(method):
    with LOCK:
        with open(LOG_FILE, "a") as fh:
            fh.write(method + "\n")

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        global BLOCKS
        length = int(self.headers.get("Content-Length") or 0)
        try:
            req = json.loads(self.rfile.read(length))
        except ValueError:
            req = {}
        method = req.get("method", "?")
        log(method)
        with LOCK:
            BLOCKS += 1
            block = BLOCKS
        r = result(method, req.get("params") or [], block, STATE_DIR)
        if isinstance(r, dict) and "error" in r:
            # wire shape matches Core: error is top-level, result null
            payload = json.dumps(
                {"jsonrpc": "1.0", "id": req.get("id"),
                 "result": None, "error": r["error"]}
            ).encode()
        else:
            payload = json.dumps(
                {"jsonrpc": "1.0", "id": req.get("id"), "result": r}
            ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

def err(code, message):
    return {"error": {"code": code, "message": message}, "result": None}

def result(method, params, block, state_dir):
    if method == "getaddressesbylabel":
        return {FAUCET_ADDR: "rl-test-faucet"}
    if method == "getblockcount":
        # The wallet's birthday height when the suite creates the test
        # wallet (wallet_ensure reads it for RL_TEST_BIRTH).
        return 1464000
    if method == "listunspent":
        # Core returns only the UTXOs passing (minconf, maxconf, [addrs]).
        # The stub honors the address filter so a label-only read sees
        # exactly what the label holds, and a wallet-wide read (no filter)
        # sees everything — the change balance sits on an unlabeled
        # address, like sendtoaddress's real change outputs.
        out = []
        if FAUCET_RTM > 0:
            out.append({"txid": "f0" * 32, "vout": 0, "address": FAUCET_ADDR,
                        "amount": FAUCET_RTM, "confirmations": 100,
                        "spendable": True})
        if CHANGE_RTM > 0:
            out.append({"txid": "f1" * 32, "vout": 0, "address": CHANGE_ADDR,
                        "amount": CHANGE_RTM, "confirmations": 100,
                        "spendable": True})
        if len(params) >= 3 and isinstance(params[2], list):
            out = [u for u in out if u["address"] in params[2]]
        return out
    if method == "sendtoaddress":
        return RECV_TXID
    if method == "getnewaddress":
        return DEST_ADDR
    if method == "gettransaction":
        txid = params[0] if params else ""
        if txid == RECV_TXID:
            # mined at genesis: confirmations grow with every node call.
            # Scenario I: the first STUB_NODE_CONF_DELAY reads report exactly
            # 1 confirmation, later reads exactly 2 — the suite must succeed
            # only once it has read 2.
            cpath = os.path.join(state_dir, "recv_gt_calls")
            try:
                with open(cpath) as fh:
                    calls = int(fh.read() or "0")
            except (OSError, ValueError):
                calls = 0
            calls += 1
            with open(cpath, "w") as fh:
                fh.write(str(calls))
            delay = int(os.environ.get("STUB_NODE_CONF_DELAY", "0") or "0")
            if delay and calls <= delay:
                confs = 1
            elif delay:
                confs = 2
            else:
                confs = block
            return {"amount": 1.0, "fee": 0.0, "confirmations": confs,
                    "blockhash": "cc" * 32}
        if txid == SEND_TXID:
            if not os.path.exists(os.path.join(state_dir, "sent")):
                return err(-5, "Invalid or non-wallet transaction id")
            seen = os.path.join(state_dir, "send_birth")
            if not os.path.exists(seen):
                with open(seen, "w") as fh:
                    fh.write(str(block))
                birth = block
            else:
                with open(seen) as fh:
                    birth = int(fh.read() or block)
            return {"amount": 0.5, "fee": 0.0,
                    "confirmations": max(0, block - birth), "blockhash": "cc" * 32}
        return err(-5, "Invalid or non-wallet transaction id")
    return err(-32, "Method not found")

def main():
    os.makedirs(STATE_DIR, exist_ok=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()

main()
STUB_NODE_PY

    # --- stub rl-cli: argv shim speaking the B4-4 JSON contracts ----------
    cat > "$WORK/stub_cli.py" <<'STUB_CLI_PY'
#!/usr/bin/env python3
import json, os, sys

RECV_TXID = "a1" * 32
SEND_TXID = "b2" * 32
RECV_ADDR = "RSTUBReceiveAddr00000000000000000000000"
XPUB = "xprubSTUB00000000000000000000000000000000000000000000"
MNEMONIC = "STUB-not-a-real-mnemonic"
MINER_FEE_SATS = 1234

def log_cmd(sub):
    path = os.environ.get("STUB_CLI_LOG")
    if path:
        with open(path, "a") as fh:
            fh.write(sub + "\n")

def emit(obj):
    print(json.dumps(obj))

def state_path(data_dir):
    return os.path.join(data_dir, ".stub-cli.json")

def load_state(data_dir):
    p = state_path(data_dir)
    if os.path.exists(p):
        with open(p) as fh:
            return json.load(fh)
    return {"history_calls": 0, "send_history_calls": 0, "sent": False, "created": False}

def save_state(data_dir, st):
    os.makedirs(data_dir, exist_ok=True)
    with open(state_path(data_dir), "w") as fh:
        json.dump(st, fh)

def main():
    args = sys.argv[1:]
    data_dir = None
    sub = None
    i = 0
    while i < len(args):
        a = args[i]
        if a == "--data-dir" and i + 1 < len(args):
            data_dir = args[i + 1]
            i += 2
            continue
        if a == "--network" and i + 1 < len(args):
            i += 2
            continue
        sub = a
        break
    if sub is None or data_dir is None:
        sys.stderr.write("stub-cli: bad invocation\n")
        sys.exit(1)
    rest = args[i + 1:]
    st = load_state(data_dir)
    if sub == "create":
        st["created"] = True
        save_state(data_dir, st)
        log_cmd("create")
        emit({"ok": True, "name": "rl-test", "created_at": 0,
              "mnemonic": MNEMONIC, "xpub": XPUB})
        return
    if sub == "xpub":
        log_cmd("xpub")
        emit({"ok": True, "xpub": XPUB})
        return
    if sub == "receive":
        log_cmd("receive")
        emit({"ok": True, "address": RECV_ADDR})
        return
    if sub == "sync":
        log_cmd("sync")
        emit({"ok": True, "synced": True, "phase": "steady_state", "height": 100,
              "target_height": 100, "peers": 3, "eta_secs": 0,
              "tip_height": 100, "tip_hash": "dd" * 32, "tip_chainlocked": True})
        return
    if sub == "history":
        st["history_calls"] += 1
        if st["sent"]:
            st["send_history_calls"] += 1
        save_state(data_dir, st)
        log_cmd("history")
        rows = []
        n = st["history_calls"]
        # Scenario H caps the CLI at confirmed (never final): the suite must
        # succeed at 2 confirmations without ever seeing Final.
        top = os.environ.get("STUB_CLI_MAX_STATUS", "final")
        def status_for(calls):
            if calls <= 1:
                return "pending"
            if calls == 2:
                return "confirmed"
            return top
        recv_status = status_for(n)
        rows.append({"txid": RECV_TXID,
                     "height": 100 if recv_status == "final" else None,
                     "timestamp": 0, "status": recv_status,
                     "net_sats": 100000000, "label": None})
        if st["sent"]:
            m = st["send_history_calls"]
            send_status = status_for(m)
            rows.append({"txid": SEND_TXID,
                         "height": 101 if send_status == "final" else None,
                         "timestamp": 0, "status": send_status,
                         "net_sats": -(50000000 + MINER_FEE_SATS), "label": None})
        emit({"ok": True, "transactions": rows})
        return
    if sub == "send":
        # Mirrors rl-cli's vault_password(): the password comes from
        # --password or $RL_VAULT_PASSWORD; the suite passes no --password,
        # so send fails unless the env var reached the CLI (scenario E pins
        # the reuse path exporting it).
        if not (os.environ.get("RL_VAULT_PASSWORD") or ""):
            sys.stderr.write(
                "stub-cli: send refused — RL_VAULT_PASSWORD is unset or empty\n")
            sys.exit(3)
        to = rest[0] if rest else ""
        amount = int(rest[1]) if len(rest) > 1 else -1
        log_cmd("send")
        if amount != 50000000 or not to:
            sys.stderr.write("stub-cli: unexpected send (to=%s amount=%s)\n" % (to, amount))
            sys.exit(1)
        st["sent"] = True
        save_state(data_dir, st)
        ns = os.environ.get("STUB_NODE_STATE")
        if ns:
            os.makedirs(ns, exist_ok=True)
            with open(os.path.join(ns, "sent"), "w") as fh:
                fh.write("1\n")
        emit({"ok": True, "confirmed": True, "txid": SEND_TXID,
              "draft": {"id": 1, "miner_fee_sats": MINER_FEE_SATS,
                        "special_fee_sats": 0, "size_bytes": 225,
                        "warnings": [], "inputs": [], "outputs": []}})
        return
    sys.stderr.write("stub-cli: unknown subcommand %s\n" % sub)
    sys.exit(1)

main()
STUB_CLI_PY
    chmod +x "$WORK/stub_cli.py"

    # --- shared stub plumbing ---------------------------------------------
    PASS_N=0
    FAIL_N=0
    check() {
        # $1 = description, $2 = 0/1 (0 = ok)
        if [ "$2" -eq 0 ]; then
            PASS_N=$((PASS_N + 1))
            printf '  ok   %s\n' "$1"
        else
            FAIL_N=$((FAIL_N + 1))
            printf '  FAIL %s\n' "$1" >&2
        fi
    }

    start_node() {
        # $1 = pid file, $2 = port, $3 = faucet label RTM, $4 = wallet-wide
        # extra RTM on an unlabeled change address, $5 = state dir,
        # $6 = rpc log
        python3 "$WORK/stub_node.py" "$2" "$3" "$4" "$5" "$6" &
        echo $! > "$1"
    }

    stop_node() {
        kill "$(cat "$1")" 2>/dev/null
        wait "$(cat "$1")" 2>/dev/null
    }

    wait_port() {
        i=0
        while [ "$i" -lt 15 ]; do
            if curl -s -o /dev/null --max-time 2 "http://127.0.0.1:$1/"; then
                return 0
            fi
            sleep 1
            i=$((i + 1))
        done
        return 1
    }

    preseed_env() {
        # $1 = wallet name, $2 = password, $3 = xprub, $4 = env file path,
        # $5 = birth height. Writes the env file exactly the way a prior
        # run's wallet_ensure would have (umask 077 subshell, born 0600)
        # so scenario E seeds the reuse path.
        (
            umask 077
            printf 'RL_TEST_WALLET=%s\nRL_TEST_PASSWORD=%s\nRL_TEST_XPUB=%s\nRL_TEST_BIRTH=%s\n' \
                "$1" "$2" "$3" "$5" > "$4"
        ) || fail_top "could not pre-seed env file $4"
    }

    COOK=$WORK/cookie
    printf 'stubuser:stubpass\n' > "$COOK"
    : > "$WORK/nodes.pid"

    printf 'mainnet-spend: selftest — scenario A (refuses without RL_ALLOW_MAINNET_SPEND)\n'

    # A1: variable unset entirely. A2: variable set to a non-"1" value.
    for spec in "unset|18791" "zero|18792"; do
        MODE=${spec%%|*}
        PORT=${spec##*|}
        start_node "$WORK/node-$MODE.pid" "$PORT" 25 0 "$WORK/A-$MODE-state" "$WORK/A-$MODE-rpc.log"
        wait_port "$PORT" || fail_top "stub node (port $PORT) did not come up"
        if [ "$MODE" = "unset" ]; then
            env -u RL_ALLOW_MAINNET_SPEND \
                RL_RPC_URL="http://127.0.0.1:$PORT" RL_RPC_COOKIE="$COOK" \
                RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/A-$MODE-data" \
                RL_SPEND_ENV_FILE="$WORK/A-$MODE-env" STUB_CLI_LOG="$WORK/A-$MODE-cli.log" \
                sh "$SUITE_ABS" > "$WORK/A-$MODE.out" 2> "$WORK/A-$MODE.err"
        else
            env RL_ALLOW_MAINNET_SPEND=0 \
                RL_RPC_URL="http://127.0.0.1:$PORT" RL_RPC_COOKIE="$COOK" \
                RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/A-$MODE-data" \
                RL_SPEND_ENV_FILE="$WORK/A-$MODE-env" STUB_CLI_LOG="$WORK/A-$MODE-cli.log" \
                sh "$SUITE_ABS" > "$WORK/A-$MODE.out" 2> "$WORK/A-$MODE.err"
        fi
        RC=$?
        [ "$RC" -ne 0 ]; check "A($MODE): exits non-zero without the variable (rc=$RC)" $?
        grep -q 'RL_ALLOW_MAINNET_SPEND' "$WORK/A-$MODE.err"; \
            check "A($MODE): message names RL_ALLOW_MAINNET_SPEND" $?
        [ ! -s "$WORK/A-$MODE-rpc.log" ]; check "A($MODE): zero node RPC calls made" $?
        [ ! -s "$WORK/A-$MODE-cli.log" ]; check "A($MODE): zero rl-cli calls made" $?
        [ ! -e "$WORK/A-$MODE-env" ]; check "A($MODE): no env file created" $?
        stop_node "$WORK/node-$MODE.pid"
    done

    printf 'mainnet-spend: selftest — scenario B (refuses on an unfunded faucet)\n'
    start_node "$WORK/node-B.pid" 18793 5 0 "$WORK/B-state" "$WORK/B-rpc.log"
    wait_port 18793 || fail_top "stub node (port 18793) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 \
        RL_RPC_URL="http://127.0.0.1:18793" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/B-data" \
        RL_SPEND_ENV_FILE="$WORK/B-env" STUB_CLI_LOG="$WORK/B-cli.log" \
        sh "$SUITE_ABS" > "$WORK/B.out" 2> "$WORK/B.err"
    RC=$?
    [ "$RC" -ne 0 ]; check "B: exits non-zero with faucet below 10 RTM (rc=$RC)" $?
    grep -q 'faucet' "$WORK/B.err"; check "B: abort message names the faucet" $?
    grep -q '^getaddressesbylabel$' "$WORK/B-rpc.log"; check "B: faucet read happened" $?
    grep -q '^listunspent$' "$WORK/B-rpc.log"; check "B: faucet balance read happened" $?
    grep -Eq '^(sendtoaddress|getnewaddress|gettransaction)$' "$WORK/B-rpc.log"; \
        check "B: no send-side node RPC attempted" $((1 - $?))
    [ ! -s "$WORK/B-cli.log" ]; check "B: zero rl-cli calls made" $?
    [ ! -e "$WORK/B-env" ]; check "B: no env file created" $?
    stop_node "$WORK/node-B.pid"

    printf 'mainnet-spend: selftest — scenario C (--dry-run stops before any wallet RPC)\n'
    start_node "$WORK/node-C.pid" 18794 25 0 "$WORK/C-state" "$WORK/C-rpc.log"
    wait_port 18794 || fail_top "stub node (port 18794) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 \
        RL_RPC_URL="http://127.0.0.1:18794" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/C-data" \
        RL_SPEND_ENV_FILE="$WORK/C-env" STUB_CLI_LOG="$WORK/C-cli.log" \
        sh "$SUITE_ABS" --dry-run > "$WORK/C.out" 2> "$WORK/C.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "C: dry-run exits 0 (rc=$RC)" $?
    grep -q 'dry-run' "$WORK/C.out"; check "C: announces the dry run" $?
    [ ! -s "$WORK/C-rpc.log" ]; check "C: zero node RPC calls made (no wallet RPC)" $?
    [ ! -s "$WORK/C-cli.log" ]; check "C: zero rl-cli calls made" $?
    [ ! -e "$WORK/C-env" ]; check "C: no env file created" $?
    stop_node "$WORK/node-C.pid"

    printf 'mainnet-spend: selftest — scenario D (full receive+send happy path on stubs)\n'
    start_node "$WORK/node-D.pid" 18795 25 0 "$WORK/D-state" "$WORK/D-rpc.log"
    wait_port 18795 || fail_top "stub node (port 18795) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/D-state" \
        RL_RPC_URL="http://127.0.0.1:18795" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/D-data" \
        RL_SPEND_ENV_FILE="$WORK/D-env" STUB_CLI_LOG="$WORK/D-cli.log" \
        sh "$SUITE_ABS" > "$WORK/D.out" 2> "$WORK/D.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "D: full run exits 0 (rc=$RC)" $?
    if [ "$RC" -eq 0 ]; then
        if grep -q '^{"recv_txid":' "$WORK/D.out"; then RC=0; else RC=1; fi
        check "D: JSON result line printed" "$RC"
        grep '^{"recv_txid":' "$WORK/D.out" | tail -n1 | jq -e \
            '(.recv_txid | test("^[0-9a-f]{64}$"))
             and (.send_txid | test("^[0-9a-f]{64}$"))
             and (.fees_sats > 0)
             and (.pending_s >= 0)
             and (.confirmed_s >= .pending_s)
             and (.success_confs == 2)
             and (.recv_success_s >= .confirmed_s)
             and (.send_success_s >= .confirmed_s)
             and (.final_s == null or .final_s >= .confirmed_s)' >/dev/null 2>&1
        check "D: JSON line carries all fields with consistent timing (final_s null when Final unseen)" $?
        if [ "$(grep -c 'reached 2 confirmations at' "$WORK/D.out")" -ge 2 ]; then RC=0; else RC=1; fi
        check "D: both txs succeeded at 2 confirmations" $RC
        grep -q 'reached final in the CLI history' "$WORK/D.out"; \
            check "D: a CLI final was recorded, not waited for" $?
        if [ "$(stat -c %a "$WORK/D-env" 2>/dev/null)" = "600" ]; then RC=0; else RC=1; fi
        check "D: env file is chmod 600" "$RC"
        if [ "$(grep -c '^RL_' "$WORK/D-env" 2>/dev/null)" = "4" ]; then RC=0; else RC=1; fi
        check "D: env file holds exactly four RL_ keys (wallet, password, xpub, birth)" "$RC"
        grep -q '^RL_TEST_XPUB=' "$WORK/D-env"; check "D: env file holds the xpub" $?
        grep -q '^RL_TEST_PASSWORD=' "$WORK/D-env"; check "D: env file holds the password" $?
        grep -q '^RL_TEST_BIRTH=1464000$' "$WORK/D-env"; check "D: env file holds the birth height (node tip at create)" $?
        grep -qi 'mnemonic' "$WORK/D-env"; check "D: mnemonic never lands in the env file" $((1 - $?))
        grep -q '^create$' "$WORK/D-cli.log"; check "D: rl-cli create ran" $?
        grep -q '^receive$' "$WORK/D-cli.log"; check "D: rl-cli receive ran" $?
        grep -q '^send$' "$WORK/D-cli.log"; check "D: rl-cli send ran" $?
        if [ "$(grep -c '^history$' "$WORK/D-cli.log")" -ge 6 ]; then RC=0; else RC=1; fi
        check "D: history polled across both phases" "$RC"
        grep -q '^sendtoaddress$' "$WORK/D-rpc.log"; check "D: node sent the 1 RTM" $?
        grep -q '^getnewaddress$' "$WORK/D-rpc.log"; check "D: node gave a fresh address" $?
        if [ "$(grep -c '^gettransaction$' "$WORK/D-rpc.log")" -ge 2 ]; then RC=0; else RC=1; fi
        check "D: node gettransaction cross-checked both txs" "$RC"
    else
        sed 's/^/  /' "$WORK/D.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL D: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-D.pid"

    printf 'mainnet-spend: selftest — scenario E (reuse path: a pre-seeded env file must reach the CLI as RL_VAULT_PASSWORD)\n'
    start_node "$WORK/node-E.pid" 18796 25 0 "$WORK/E-state" "$WORK/E-rpc.log"
    wait_port 18796 || fail_top "stub node (port 18796) did not come up"
    # Pre-seed the env file exactly as a prior run's wallet_ensure would have
    # (umask 077 subshell, mode 600) so this run takes the reuse path.
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/E-env" 1464000
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/E-state" \
        RL_RPC_URL="http://127.0.0.1:18796" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/E-data" \
        RL_SPEND_ENV_FILE="$WORK/E-env" STUB_CLI_LOG="$WORK/E-cli.log" \
        sh "$SUITE_ABS" > "$WORK/E.out" 2> "$WORK/E.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "E: reuse-path run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q '^{"recv_txid":' "$WORK/E.out"; check "E: JSON result line printed" $?
        grep -q '^RL_TEST_PASSWORD=selftest-reuse-pw-0123456789$' "$WORK/E-env"; \
            check "E: env file was reused, not rewritten" $?
        grep -q '^RL_TEST_BIRTH=1464000$' "$WORK/E-env"; \
            check "E: birth line kept on the reuse path" $?
        grep -q '^create$' "$WORK/E-cli.log"; check "E: no wallet create on the reuse path" $((1 - $?))
        grep -q '^receive$' "$WORK/E-cli.log"; check "E: rl-cli receive ran" $?
        grep -q '^send$' "$WORK/E-cli.log"; check "E: rl-cli send ran" $?
        grep -q '^sendtoaddress$' "$WORK/E-rpc.log"; check "E: node sent the 1 RTM" $?
        grep -q 'RL_VAULT_PASSWORD' "$WORK/E.err"; check "E: no password failure on the reuse path" $((1 - $?))
    else
        sed 's/^/  /' "$WORK/E.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL E: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-E.pid"

    printf 'mainnet-spend: selftest — scenario F (P3-G-F3: wallet-wide floor — label addresses hold nothing, wallet 50 RTM -> passes)\n'
    start_node "$WORK/node-F.pid" 18797 0 50 "$WORK/F-state" "$WORK/F-rpc.log"
    wait_port 18797 || fail_top "stub node (port 18797) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/F-state" \
        RL_RPC_URL="http://127.0.0.1:18797" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/F-data" \
        RL_SPEND_ENV_FILE="$WORK/F-env" STUB_CLI_LOG="$WORK/F-cli.log" \
        sh "$SUITE_ABS" > "$WORK/F.out" 2> "$WORK/F.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "F: full run exits 0 with the label empty and 50 RTM wallet-wide (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q '^getaddressesbylabel$' "$WORK/F-rpc.log"; check "F: label-exists check ran" $?
        grep -q '^listunspent$' "$WORK/F-rpc.log"; check "F: wallet-wide balance read ran" $?
        grep -q '^getblockcount$' "$WORK/F-rpc.log"; check "F: birth height read on wallet create" $?
        grep -q 'confirmed spendable wallet-wide' "$WORK/F.out"; \
            check "F: pass message reports the wallet-wide total" $?
        grep -q '^RL_TEST_BIRTH=1464000$' "$WORK/F-env"; \
            check "F: env file written with the birth height" $?
    else
        sed 's/^/  /' "$WORK/F.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL F: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-F.pid"

    printf 'mainnet-spend: selftest — scenario G (P3-G-F3: wallet-wide floor — wallet 5 RTM below the 10 RTM floor -> aborts)\n'
    start_node "$WORK/node-G.pid" 18798 0 5 "$WORK/G-state" "$WORK/G-rpc.log"
    wait_port 18798 || fail_top "stub node (port 18798) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 \
        RL_RPC_URL="http://127.0.0.1:18798" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/G-data" \
        RL_SPEND_ENV_FILE="$WORK/G-env" STUB_CLI_LOG="$WORK/G-cli.log" \
        sh "$SUITE_ABS" > "$WORK/G.out" 2> "$WORK/G.err"
    RC=$?
    [ "$RC" -ne 0 ]; check "G: exits non-zero with the wallet below the floor (rc=$RC)" $?
    grep -q 'faucet' "$WORK/G.err"; check "G: abort message names the faucet floor" $?
    grep -q '^getaddressesbylabel$' "$WORK/G-rpc.log"; check "G: label check ran before the floor read" $?
    grep -q '^listunspent$' "$WORK/G-rpc.log"; check "G: wallet-wide balance read happened" $?
    grep -Eq '^(sendtoaddress|getnewaddress|gettransaction)$' "$WORK/G-rpc.log"; \
        check "G: no send-side node RPC attempted" $((1 - $?))
    [ ! -s "$WORK/G-cli.log" ]; check "G: zero rl-cli calls made" $?
    [ ! -e "$WORK/G-env" ]; check "G: no env file created" $?
    stop_node "$WORK/node-G.pid"

    printf 'mainnet-spend: selftest — scenario H (P3-G-F5: success at 2 confirmations — CLI capped at confirmed, node >= 2, never final -> PASS with final_s null)\n'
    start_node "$WORK/node-H.pid" 18799 25 0 "$WORK/H-state" "$WORK/H-rpc.log"
    wait_port 18799 || fail_top "stub node (port 18799) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/H-state" \
        STUB_CLI_MAX_STATUS=confirmed \
        RL_RPC_URL="http://127.0.0.1:18799" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/H-data" \
        RL_SPEND_ENV_FILE="$WORK/H-env" STUB_CLI_LOG="$WORK/H-cli.log" \
        sh "$SUITE_ABS" > "$WORK/H.out" 2> "$WORK/H.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "H: full run exits 0 with the CLI never reaching final (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep '^{"recv_txid":' "$WORK/H.out" | tail -n1 | jq -e \
            '(.final_s == null)
             and (.success_confs == 2)
             and (.recv_success_s >= .confirmed_s)
             and (.send_success_s >= .confirmed_s)' >/dev/null 2>&1
        check "H: PASS with final_s null and both success times present" $?
        grep -q 'reached 2 confirmations at .* (CLI: confirmed, node: [0-9]*)' "$WORK/H.out"; \
            check "H: success logged at CLI confirmed plus node confs" $?
        grep -q 'reached final' "$WORK/H.out"; \
            check "H: Final was never seen and never waited for" $((1 - $?))
    else
        sed 's/^/  /' "$WORK/H.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL H: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-H.pid"

    printf 'mainnet-spend: selftest — scenario I (P3-G-F5: the node reports 1 confirmation for the first polls, then 2 — success only after it reads 2)\n'
    STUB_NODE_CONF_DELAY=1 start_node "$WORK/node-I.pid" 18800 25 0 "$WORK/I-state" "$WORK/I-rpc.log"
    wait_port 18800 || fail_top "stub node (port 18800) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/I-state" \
        RL_RPC_URL="http://127.0.0.1:18800" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/I-data" \
        RL_SPEND_ENV_FILE="$WORK/I-env" STUB_CLI_LOG="$WORK/I-cli.log" \
        sh "$SUITE_ABS" > "$WORK/I.out" 2> "$WORK/I.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "I: full run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q 'has 1 confirmation(s) on the node' "$WORK/I.out"; \
            check "I: the 1-confirmation polls were seen and waited out" $?
        grep -q 'reached 2 confirmations at .* (CLI: [a-z]*, node: 2)' "$WORK/I.out"; \
            check "I: success only once the node read 2 confirmations" $?
        if [ "$(grep -c '^gettransaction$' "$WORK/I-rpc.log")" -ge 3 ]; then RC=0; else RC=1; fi
        check "I: the node was re-polled until it read 2 (>= 3 gettransaction calls)" $RC
    else
        sed 's/^/  /' "$WORK/I.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL I: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-I.pid"

    if [ "$FAIL_N" -eq 0 ]; then
        printf 'mainnet-spend: selftest: PASS — %s check(s), no network, no real spend\n' "$PASS_N"
        return 0
    fi
    printf 'mainnet-spend: selftest: FAIL — %s of %s check(s) failed\n' "$FAIL_N" "$((PASS_N + FAIL_N))" >&2
    return 1
}

# ---------------------------------------------------------------------------
# argument parsing

DRY_RUN=0
SELFTEST=0
while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        --selftest) SELFTEST=1 ;;
        *) usage; exit 2 ;;
    esac
    shift
done

if [ "$SELFTEST" -eq 1 ]; then
    selftest
    exit $?
fi

# 0. the spend gate (PLAN §8.4; AGENTS.md rule 9) — first check, no side effects
if [ "${RL_ALLOW_MAINNET_SPEND:-}" != "1" ]; then
    printf '%s: refusing to run — RL_ALLOW_MAINNET_SPEND=1 is required (PLAN §8.4).\n' "$SUITE" >&2
    printf '%s: only the phase gate sets it; build/review cards must never run this suite.\n' "$SUITE" >&2
    exit 1
fi

# --dry-run: print the plan, do nothing wallet-related (no RPC, no CLI, no
# env file access), exit 0.
if [ "$DRY_RUN" -eq 1 ]; then
    printf '%s: dry-run — no wallet RPC, no sends, nothing created\n' "$SUITE"
    printf '%s:   would: ensure test wallet %s at %s (env %s)\n' "$SUITE" "$WALLET_NAME" "$DATA_DIR" "$ENV_FILE"
    printf '%s:   would: receive %s sats from the node faucet, until the CLI shows confirmed/instant/final and the node reports >= %s confirmations\n' \
        "$SUITE" "$RECV_SATS" "$SUCCESS_CONFS"
    printf '%s:   would: send %s sats to a fresh node address, same success rule (plus the %s-sat receipt check)\n' \
        "$SUITE" "$SEND_SATS" "$SEND_SATS"
    printf '%s:   planned move %s sats (budget %s sats per run, %s-second run budget)\n' \
        "$SUITE" "$((RECV_SATS + SEND_SATS))" "$MAX_MOVED_SATS" "$RUN_DEADLINE_S"
    printf '%s: dry-run complete — no wallet RPC issued\n' "$SUITE"
    exit 0
fi

# The success rule for this run (P3-G-F5): SUCCESS_CONFS confirmations on
# the node plus a CLI success level; the CLI's Final rule (FINAL_CONFS) is
# recorded if seen, never waited for.
printf "%s: success at %s confirmations (the CLI's Final rule is %s confirmations; never waited for)\n" \
    "$SUITE" "$SUCCESS_CONFS" "$FINAL_CONFS"

# --- required tooling -------------------------------------------------------
for tool in curl jq timeout mktemp; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        fail_top "required tool '$tool' is missing (required, not a skip condition)"
    fi
done

# --- workdir (outside the tree) ---------------------------------------------
WORK=$(mktemp -d "${TMPDIR:-/tmp}/mainnet-spend.XXXXXX") || fail_top "mktemp failed"
trap 'rm -rf "$WORK"' EXIT INT TERM

RUN_START=$(date +%s)
DEADLINE=$((RUN_START + RUN_DEADLINE_S))

deadline_hit() {
    if [ "$(date +%s)" -ge "$DEADLINE" ]; then
        fail_top "$((RUN_DEADLINE_S / 60))-minute run budget exceeded ($1)"
    fi
}

# --- node RPC ----------------------------------------------------------------
[ -f "$RPC_COOKIE" ] || fail_top "no local Core node (RPC cookie $RPC_COOKIE absent)"
RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")

rpc_error() {
    # $1 = method, $2 = response JSON — fails when the node reported an error
    RERR=$(printf '%s' "$2" | jq -r '.error.message // empty')
    if [ -n "$RERR" ]; then
        fail_top "node RPC $1 failed: $RERR"
    fi
}

# 1. faucet floor (read-only node RPC). The label rl-test-faucet must exist
# (the operator labeled the faucet address), and the FLOOR counts the
# wallet's confirmed spendable UTXOs (listunspent minconf 1, no address
# filter) — the same coins sendtoaddress spends. Not the label's own
# balance: sendtoaddress spends wallet-wide and puts change on a NEW
# unlabeled address, so after the first funded send the label holds nothing
# while the wallet still holds almost everything — the label-only read
# false-negatived P3-G5 ("node faucet holds 0 sats" with ~499 RTM in the
# wallet).
check_faucet() {
    printf '%s: faucet: checking label %s exists and the node wallet holds >= %s RTM of confirmed spendable coins\n' \
        "$SUITE" "$FAUCET_LABEL" "$((FAUCET_FLOOR_SATS / 100000000))"
    RESP=$(rpc_call getaddressesbylabel "[\"$FAUCET_LABEL\"]")
    rpc_error getaddressesbylabel "$RESP"
    N_ADDRS=$(printf '%s' "$RESP" | jq '.result | length')
    if [ "${N_ADDRS:-0}" -eq 0 ]; then
        fail_top "faucet label $FAUCET_LABEL has no addresses in the node wallet — operator must label the faucet address"
    fi
    RESP=$(rpc_call listunspent '[1, 99999999]')
    rpc_error listunspent "$RESP"
    SATS=$(printf '%s' "$RESP" | jq '[.result[]?.amount * 100000000 | round] | add // 0')
    if [ "${SATS:-0}" -lt "$FAUCET_FLOOR_SATS" ]; then
        printf '%s: abort — node wallet holds %s sats of confirmed spendable coins (< %s sats floor for faucet label %s); no wallet action taken\n' \
            "$SUITE" "$SATS" "$FAUCET_FLOOR_SATS" "$FAUCET_LABEL" >&2
        exit 1
    fi
    printf '%s: faucet: %s sats confirmed spendable wallet-wide (label %s has %s address(es); change may sit on unlabeled ones) — above the %s RTM floor\n' \
        "$SUITE" "$SATS" "$FAUCET_LABEL" "$N_ADDRS" "$((FAUCET_FLOOR_SATS / 100000000))"
}

# --- wallet (first run: create; later: reuse the env file) --------------------

wallet_ensure() {
    if [ -f "$ENV_FILE" ]; then
        PW=$(sed -n 's/^RL_TEST_PASSWORD=//p' "$ENV_FILE" | head -n1)
        XPUB=$(sed -n 's/^RL_TEST_XPUB=//p' "$ENV_FILE" | head -n1)
        if [ -z "$PW" ] || [ -z "$XPUB" ]; then
            fail_top "env file $ENV_FILE exists but is incomplete (needs RL_TEST_PASSWORD and RL_TEST_XPUB) — delete it or restore it"
        fi
        printf '%s: wallet: reusing %s (env file present; values never printed)\n' "$SUITE" "$ENV_FILE"
        export RL_VAULT_PASSWORD="$PW"
        return 0
    fi
    mkdir -p "$(dirname -- "$ENV_FILE")" "$DATA_DIR" || fail_top "cannot create wallet dirs"
    PW=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
    [ -n "$PW" ] || fail_top "could not generate a random password"
    export RL_VAULT_PASSWORD="$PW"
    printf '%s: wallet: creating %s in %s (random password, mnemonic shown once by the CLI and never stored)\n' \
        "$SUITE" "$WALLET_NAME" "$DATA_DIR"
    OUT=$(cli create --name "$WALLET_NAME" --json 2> "$WORK/create.err")
    RC=$?
    if [ "$RC" -ne 0 ]; then
        sed 's/^/  /' "$WORK/create.err" >&2
        fail_top "rl-cli create failed (exit $RC) — if the wallet dir already exists, delete $DATA_DIR (or restore $ENV_FILE) and re-run"
    fi
    XPUB=$(printf '%s' "$OUT" | jq -r '.xpub // empty')
    if [ "$(printf '%s' "$OUT" | jq -r '.ok // false')" != "true" ] || [ -z "$XPUB" ]; then
        fail_top "rl-cli create produced no usable xpub"
    fi
    # Birth (P3-G-F3): the node height at creation. mainnet-ro restores the
    # wallet's history from it instead of the 1-year-old fallback.
    BIRTH=$(rpc_call getblockcount '[]' | jq -r '.result // empty')
    case "$BIRTH" in
        ''|*[!0-9]*) fail_top "getblockcount returned no usable height for RL_TEST_BIRTH (local node unreachable?)" ;;
    esac
    # umask 077 in a subshell: the file is created 0600, so the password
    # never exists on disk at the default 0644 mode between creation and
    # the chmod below (kept as a belt-and-braces).
    (
        umask 077
        printf 'RL_TEST_WALLET=%s\nRL_TEST_PASSWORD=%s\nRL_TEST_XPUB=%s\nRL_TEST_BIRTH=%s\n' \
            "$WALLET_NAME" "$PW" "$XPUB" "$BIRTH" > "$ENV_FILE"
    ) || fail_top "writing $ENV_FILE failed"
    chmod 600 "$ENV_FILE" || fail_top "chmod 600 $ENV_FILE failed"
    printf '%s: wallet: created %s; env file written (%s, mode 600)\n' "$SUITE" "$WALLET_NAME" "$ENV_FILE"
}

# --- the sync->history poll loop ---------------------------------------------

sync_once() {
    cli sync --timeout "${SYNC_STEP_S}s" --json > "$WORK/sync.json" 2> "$WORK/sync.err"
    ST=$?
    # exit 5 = "not synced yet" (the one-shot sync hit its own cap) — expected
    # mid-poll; any other non-zero is a hard error.
    if [ "$ST" -ne 0 ] && [ "$ST" -ne 5 ]; then
        sed 's/^/  /' "$WORK/sync.json" >&2
        sed 's/^/  /' "$WORK/sync.err" >&2
        fail_top "rl-cli sync failed (exit $ST)"
    fi
}

# Wait until $1 succeeds (P3-G-F5; Michael 11-02: 2 confirmations is a
# success for testing purposes and time management): the CLI history shows
# the tx as confirmed/instant/final AND the node's gettransaction reports
# >= SUCCESS_CONFS confirmations. Both txs are in the node wallet (the
# receive is the node's own send; the send pays a node address), so the node
# is asked only once the CLI first shows one of those statuses. $2 (optional)
# = the sats the node's gettransaction must show for $1 (the send's receipt
# amount check); a different amount is a hard error. If the CLI shows final,
# its time is recorded — never waited for. Records the seconds since run
# start in T_PENDING/T_CONFIRMED/T_FINAL (each CLI status first seen) and
# T_SUCCESS (when the node reached SUCCESS_CONFS).
wait_success() {
    WS_TX="$1"
    WS_AMOUNT="${2:-}"
    T_PENDING=""
    T_CONFIRMED=""
    T_FINAL=""
    T_SUCCESS=""
    WS_ASKED=0
    while :; do
        deadline_hit "waiting for $WS_TX to reach $SUCCESS_CONFS confirmations"
        sync_once
        cli history --json > "$WORK/history.json" 2> "$WORK/history.err"
        ST=$?
        if [ "$ST" -ne 0 ]; then
            sed 's/^/  /' "$WORK/history.json" >&2
            sed 's/^/  /' "$WORK/history.err" >&2
            fail_top "rl-cli history failed (exit $ST)"
        fi
        STATUS=$(printf '%s' "$(cat "$WORK/history.json")" \
            | jq -r --arg t "$WS_TX" '[.transactions[]? | select(.txid == $t) | .status] | first // "absent"')
        NOW=$(( $(date +%s) - RUN_START ))
        case "$STATUS" in
            absent | unverified)
                printf '%s: waiting: %s not visible/pending yet (elapsed %s s)\n' "$SUITE" "$WS_TX" "$NOW"
                ;;
            pending)
                [ -n "$T_PENDING" ] || T_PENDING=$NOW
                printf '%s: waiting: %s pending (elapsed %s s)\n' "$SUITE" "$WS_TX" "$NOW"
                ;;
            # instant = InstantSend-locked: at least confirmed for timing
            # purposes. confirmed/instant/final are the success level: from
            # here on the node's confirmation count decides.
            confirmed | instant | final)
                [ -n "$T_PENDING" ] || T_PENDING=$NOW
                [ -n "$T_CONFIRMED" ] || T_CONFIRMED=$NOW
                if [ "$STATUS" = "final" ] && [ -z "$T_FINAL" ]; then
                    T_FINAL=$NOW
                    printf '%s: %s reached final in the CLI history at %s s (pending %s s, confirmed %s s)\n' \
                        "$SUITE" "$WS_TX" "$NOW" "${T_PENDING:-?}" "${T_CONFIRMED:-?}"
                fi
                if [ "$WS_ASKED" -eq 0 ]; then
                    WS_ASKED=1
                    printf '%s: %s: the CLI shows %s — asking the node for confirmations\n' \
                        "$SUITE" "$WS_TX" "$STATUS"
                fi
                RESP=$(rpc_call gettransaction "$(jq -n -c --arg t "$WS_TX" '[$t]')")
                CONF=$(printf '%s' "$RESP" | jq -r '.result.confirmations // empty')
                if [ -n "$WS_AMOUNT" ]; then
                    AMT=$(printf '%s' "$RESP" | jq -r '(.result.amount * 100000000 | round) // empty')
                    if [ -n "$AMT" ] && [ "$AMT" -ne "$WS_AMOUNT" ]; then
                        fail_top "node gettransaction shows $AMT sats for $WS_TX, expected $WS_AMOUNT"
                    fi
                fi
                if [ -n "$CONF" ] && [ "$CONF" -ge "$SUCCESS_CONFS" ]; then
                    T_SUCCESS=$NOW
                    printf '%s: %s reached %s confirmations at %s s (CLI: %s, node: %s)\n' \
                        "$SUITE" "$WS_TX" "$SUCCESS_CONFS" "$NOW" "$STATUS" "$CONF"
                    if [ -n "$WS_AMOUNT" ]; then
                        printf '%s: %s: node confirms the receipt (%s sats)\n' "$SUITE" "$WS_TX" "$WS_AMOUNT"
                    fi
                    return 0
                fi
                if [ -n "$CONF" ]; then
                    printf '%s: waiting: %s has %s confirmation(s) on the node (< %s) (elapsed %s s)\n' \
                        "$SUITE" "$WS_TX" "$CONF" "$SUCCESS_CONFS" "$NOW"
                else
                    printf '%s: waiting: node does not report %s yet (elapsed %s s)\n' "$SUITE" "$WS_TX" "$NOW"
                fi
                ;;
            conflicted | dropped)
                fail_top "$WS_TX: the CLI history reports the tx as $STATUS — not retrying"
                ;;
            *)
                fail_top "unexpected history status '$STATUS' for $WS_TX"
                ;;
        esac
        sleep "$POLL_SECS"
    done
}

# --- receive test -------------------------------------------------------------

receive_test() {
    printf '%s: receive: asking the wallet for a fresh address\n' "$SUITE"
    OUT=$(cli receive --json 2> "$WORK/receive.err")
    RC=$?
    ADDR=$(printf '%s' "$OUT" | jq -r '.address // empty')
    if [ -z "$ADDR" ]; then
        sed 's/^/  /' "$WORK/receive.err" >&2
        fail_top "rl-cli receive produced no address (exit $RC)"
    fi
    printf '%s: receive: node faucet sends 1 RTM to the test wallet\n' "$SUITE"
    PARAMS=$(jq -n -c --arg a "$ADDR" '[$a, 1]')
    RESP=$(rpc_call sendtoaddress "$PARAMS")
    rpc_error sendtoaddress "$RESP"
    RECV_TXID=$(printf '%s' "$RESP" | jq -r '.result // empty')
    if [ -z "$RECV_TXID" ]; then
        fail_top "sendtoaddress returned no txid"
    fi
    printf '%s: receive: watching %s for %s confirmations (CLI success level + node >= %s)\n' \
        "$SUITE" "$RECV_TXID" "$SUCCESS_CONFS" "$SUCCESS_CONFS"
    # Success at 2 confirmations: wait_success cross-checks the node's
    # gettransaction (the faucet tx is the node's own send, so it is in the
    # node wallet) once the CLI shows the success level.
    wait_success "$RECV_TXID"
    RECV_PENDING_S=${T_PENDING:-0}
    RECV_CONFIRMED_S=${T_CONFIRMED:-0}
    RECV_FINAL_S=${T_FINAL:-null}
    RECV_SUCCESS_S=${T_SUCCESS:-0}
}

# --- send test ----------------------------------------------------------------

send_test() {
    PLANNED=$((RECV_SATS + SEND_SATS))
    if [ "$PLANNED" -gt "$MAX_MOVED_SATS" ]; then
        fail_top "planned move $PLANNED sats exceeds the $MAX_MOVED_SATS sats (5 RTM) per-run budget"
    fi
    printf '%s: send: asking the node for a fresh destination address\n' "$SUITE"
    RESP=$(rpc_call getnewaddress "[]")
    rpc_error getnewaddress "$RESP"
    DEST=$(printf '%s' "$RESP" | jq -r '.result // empty')
    if [ -z "$DEST" ]; then
        fail_top "getnewaddress returned no address"
    fi
    printf '%s: send: test wallet sends 0.5 RTM to the new node address\n' "$SUITE"
    OUT=$(cli send "$DEST" "$SEND_SATS" --yes --json 2> "$WORK/send.err")
    RC=$?
    if [ "$RC" -ne 0 ]; then
        printf '%s\n' "$OUT" | sed 's/^/  /' >&2
        sed 's/^/  /' "$WORK/send.err" >&2
        fail_top "rl-cli send failed (exit $RC)"
    fi
    SEND_TXID=$(printf '%s' "$OUT" | jq -r '.txid // empty')
    if [ "$(printf '%s' "$OUT" | jq -r '.ok // false')" != "true" ] \
        || [ "$(printf '%s' "$OUT" | jq -r '.confirmed // false')" != "true" ] \
        || [ -z "$SEND_TXID" ]; then
        fail_top "rl-cli send was not confirmed/broadcast (no txid)"
    fi
    FEES_SATS=$(printf '%s' "$OUT" | jq '(.draft.miner_fee_sats // 0) + (.draft.special_fee_sats // 0)')
    printf '%s: send: broadcast %s (fees %s sats)\n' "$SUITE" "$SEND_TXID" "$FEES_SATS"
    printf '%s: send: watching %s for %s confirmations (CLI success level + node >= %s)\n' \
        "$SUITE" "$SEND_TXID" "$SUCCESS_CONFS" "$SUCCESS_CONFS"
    # The node's gettransaction (asked once the CLI shows the success level)
    # also carries the receipt amount check: the spend must show the 0.5 RTM
    # landing in the node wallet (the tx is a receive for the node).
    wait_success "$SEND_TXID" "$SEND_SATS"
    SEND_SUCCESS_S=${T_SUCCESS:-0}
}

# ---------------------------------------------------------------------------
# run

check_faucet
wallet_ensure
receive_test
send_test

TOTAL_S=$(( $(date +%s) - RUN_START ))
printf '{"recv_txid":"%s","send_txid":"%s","pending_s":%s,"confirmed_s":%s,"final_s":%s,"success_confs":%s,"recv_success_s":%s,"send_success_s":%s,"fees_sats":%s}\n' \
    "$RECV_TXID" "$SEND_TXID" "$RECV_PENDING_S" "$RECV_CONFIRMED_S" "$RECV_FINAL_S" \
    "$SUCCESS_CONFS" "$RECV_SUCCESS_S" "$SEND_SUCCESS_S" "$FEES_SATS"
printf '%s: PASS — receive+send cycle complete in %s s (budget %s s)\n' \
    "$SUITE" "$TOTAL_S" "$RUN_DEADLINE_S"
exit 0
