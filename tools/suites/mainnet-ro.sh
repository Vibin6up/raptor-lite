#!/bin/sh
# mainnet-ro — mainnet read-only acceptance suite (PLAN §9.4, P2 scope;
# P2-A5-3). Wraps the two committed probes with the PLAN thresholds and adds
# the P2-A5-2 checkpoint cross-check as a third section.
#
# Sections (each prints PASS/SKIP/FAIL plus a one-line JSON summary):
#   1. p2p         p2p_probe --seeds <committed seed list> --min 3
#                  -> >= 3 handshakes within 30 s on >= 2 distinct /16
#                     prefixes, port 10226 only (PLAN §11 P2-A1, §3.14).
#   2. sync        sync_probe --seeds <same> --checkpoint newest
#                  -> synced within the PLAN §2.3 budget (< 15 s wall,
#                     new wallet @ 50 Mbit).
#   3. checkpoints per-checkpoint `getblockhash` cross-check of
#                  crates/rl-spv/checkpoints_mainnet.json against the local
#                  Core node (P2-A5-2's cross-check, codified).
#
# Thresholds are PLAN constants, NOT worker-tunable (P2-A5-3): the recorded
# A5-2 acceptance numbers (newest->tip synced at 23.8 s, tip 1,462,026,
# 165,266 bytes, single-threaded tip-window gate) are the assertion baseline —
# a miss against the PLAN budget is a finding to block on, never a threshold
# to tune. P2-A4-F parallelized the tip-window PoW gate (ADR-0002), after
# which cold runs measure ~8 s, inside budget.
#
# SKIP policy: a section may SKIP only when a prerequisite resource the host
# lacks makes it impossible (documented per section below); every other
# outcome is PASS or FAIL, and any FAIL makes the suite exit non-zero.
#   - checkpoints: needs a local Core mainnet node (RPC cookie + node synced
#     at least to the table's newest checkpoint). Absent -> documented SKIP.
#   - p2p / sync:   need outbound network to mainnet :10226. A host without
#     it FAILs them — this suite is the acceptance oracle, not a
#     loopback test, so there is no network-isolation skip.
#
# The committed seed list (crates/rl-p2p/seeds/mainnet.json, xtask gen-seeds)
# is converted to the probes' plain-text `host[:port]` format into a temp
# workdir; every line must end in :10226 or the suite FAILs before any
# section runs (the peer-port rule: Core forces smartnodes to register on
# 10226 — a peer-port rule, not a host firewall).
#
# Probe data dirs never land in the tree (operator note 2026-10-30): the
# sync probe's store starts in a fresh mktemp dir per run (= "new wallet"
# semantics for the §2.3 budget) and everything is removed on exit.
#
# Env: RL_RPC_URL   local Core RPC (default http://127.0.0.1:18776, the
#                   P0-04 mainnet node's -rpcport)
#      RL_RPC_COOKIE  RPC auth cookie (default
#                   ~/.cache/raptor-lite/p0-04-node/.cookie) — same
#                   defaults as gen_seeds; the value is never printed.

set -u

SUITE="mainnet-ro"
PORT=10226

# --- PLAN constants (assertions) -------------------------------------------
P2P_MIN=3            # >= 3 handshakes (PLAN §11 P2-A1)
P2P_GROUPS=2         # >= 2 distinct /16 prefixes (PLAN §3.14, §5.13)
P2P_BUDGET_MS=30000  # within 30 s (PLAN §11 P2-A1)
SYNC_BUDGET_MS=15000 # new wallet -> synced < 15 s @ 50 Mbit (PLAN §2.3)
SYNC_DEADLINE_MS=200000  # probe-internal worst-case bound (JSON still emitted)
SYNC_TIMEOUT_S=240   # outer hang guard, above the internal deadline

SEEDS_JSON=crates/rl-p2p/seeds/mainnet.json
CKPT_JSON=crates/rl-spv/checkpoints_mainnet.json
BIN_P2P=target/debug/p2p_probe
BIN_SYNC=target/debug/sync_probe

RPC_URL="${RL_RPC_URL:-http://127.0.0.1:18776}"
RPC_COOKIE="${RL_RPC_COOKIE:-$HOME/.cache/raptor-lite/p0-04-node/.cookie}"
RPC_URL=${RPC_URL%/}   # the node answers JSON-RPC on the root path only

# --- helpers ----------------------------------------------------------------

fail_top() {
    printf '%s: FAIL — %s\n' "$SUITE" "$1" >&2
    exit 1
}

# One-line JSON summary for a finished section.
#   $1 = section name, $2 = PASS|SKIP|FAIL, $3 = extra JSON fields (no braces)
section_summary() {
    printf '{"suite":"%s","section":"%s","status":"%s",%s}\n' \
        "$SUITE" "$1" "$2" "$3"
}

rpc_call() {
    # $1 = method name (e.g. getblockcount), $2 = JSON params array (e.g. [0])
    # The local Core node answers JSON-RPC POST on the root path only (GET
    # 404s), so every call is a POST with a JSON body — same shape as
    # gen_seeds' http_post_json.
    curl -s --max-time 10 -X POST -H 'Content-Type: application/json' \
        -u "$RPC_AUTH" \
        --data "{\"jsonrpc\":\"1.0\",\"id\":\"mainnet-ro\",\"method\":\"$1\",\"params\":$2}" \
        "$RPC_URL/"
}

# --- required tooling -------------------------------------------------------

for tool in cargo jq curl timeout mktemp awk; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        fail_top "required tool '$tool' is missing (required, not a skip condition)"
    fi
done

# --- workdir (outside the tree) ---------------------------------------------

WORK=$(mktemp -d "${TMPDIR:-/tmp}/mainnet-ro.XXXXXX") || fail_top "mktemp failed"
trap 'rm -rf "$WORK"' EXIT INT TERM

# --- committed seed list -> probes' text format ------------------------------

[ -f "$SEEDS_JSON" ] || fail_top "committed seed list $SEEDS_JSON is missing"
jq -r '.seeds[] | "\(.host):\(.port)"' "$SEEDS_JSON" > "$WORK/seeds.txt" \
    || fail_top "cannot parse $SEEDS_JSON (jq)"

SEED_COUNT=$(wc -l < "$WORK/seeds.txt" | tr -d ' ')
[ "$SEED_COUNT" -gt 0 ] || fail_top "seed list is empty"

OFFENDERS=$(awk -F: -v p="$PORT" '$NF != p { print }' "$WORK/seeds.txt")
if [ -n "$OFFENDERS" ]; then
    printf '%s: seed lines not on port %s (peer-port rule):\n%s\n' \
        "$SUITE" "$PORT" "$OFFENDERS" >&2
    fail_top "seed list violates the port 10226 rule"
fi
printf '%s: %s seed(s) from %s, all on port %s\n' "$SUITE" "$SEED_COUNT" "$SEEDS_JSON" "$PORT"

# --- build the probe binaries ------------------------------------------------

printf '%s: building p2p_probe + sync_probe (cargo build)\n' "$SUITE"
if ! cargo build -p rl-p2p -p rl-spv; then
    fail_top "probe build failed (cargo build -p rl-p2p -p rl-spv)"
fi
[ -x "$BIN_P2P" ] || fail_top "$BIN_P2P missing after build"
[ -x "$BIN_SYNC" ] || fail_top "$BIN_SYNC missing after build"

RC=0

# --- section 1: p2p ----------------------------------------------------------

section_p2p() {
    printf '%s: p2p: p2p_probe --seeds <committed> --min %s (per-peer deadline %s ms)\n' \
        "$SUITE" "$P2P_MIN" "$P2P_BUDGET_MS"
    P2P_OUT=$(timeout 90 "$BIN_P2P" --seeds "$WORK/seeds.txt" \
        --min "$P2P_MIN" --timeout-ms "$P2P_BUDGET_MS" 2> "$WORK/p2p.err")
    P2P_ST=$?

    if [ "$P2P_ST" -eq 124 ]; then
        printf '%s: p2p: FAIL — outer timeout (90 s) before any JSON\n' "$SUITE" >&2
        sed 's/^/  /' "$WORK/p2p.err" >&2
        section_summary "p2p" "FAIL" '"reason":"outer timeout"'
        return 1
    fi

    # The probe emits its JSON even when it ends 1 (fewer successes than
    # --min); a hard usage/seed error emits none. Parse first, then classify.
    P2P_SUCC=$(printf '%s' "$P2P_OUT" | jq -r '.succeeded // empty' 2>/dev/null)
    P2P_GROUPS_N=$(printf '%s' "$P2P_OUT" | jq -r '.sixteen_groups // empty' 2>/dev/null)
    P2P_TIME=$(printf '%s' "$P2P_OUT" | jq -r '.time_ms // empty' 2>/dev/null)
    P2P_FAST=$(printf '%s' "$P2P_OUT" | jq \
        --argjson b "$P2P_BUDGET_MS" \
        '[.per_peer[] | select(.ok == true and .ms <= $b)] | length' 2>/dev/null)

    if [ -z "$P2P_SUCC" ] || [ -z "$P2P_FAST" ]; then
        printf '%s: p2p: FAIL — hard error (exit %s), no valid JSON\n' \
            "$SUITE" "$P2P_ST" >&2
        sed 's/^/  /' "$WORK/p2p.err" >&2
        section_summary "p2p" "FAIL" '"reason":"hard error (no JSON)"'
        return 1
    fi

    if [ "$P2P_FAST" -ge "$P2P_MIN" ] && [ "$P2P_GROUPS_N" -ge "$P2P_GROUPS" ]; then
        printf '%s: p2p: PASS — %s handshake(s) within %s ms on %s /16 group(s), run %s ms\n' \
            "$SUITE" "$P2P_FAST" "$P2P_BUDGET_MS" "$P2P_GROUPS_N" "$P2P_TIME"
        section_summary "p2p" "PASS" \
            "\"handshakes_in_budget\":$P2P_FAST,\"succeeded\":$P2P_SUCC,\"sixteen_groups\":$P2P_GROUPS_N,\"time_ms\":$P2P_TIME"
        return 0
    fi

    printf '%s: p2p: FAIL — %s/%s handshakes within budget (need >= %s), %s /16 group(s) (need >= %s), run %s ms\n' \
        "$SUITE" "$P2P_FAST" "$P2P_SUCC" "$P2P_MIN" "$P2P_GROUPS_N" "$P2P_GROUPS" "$P2P_TIME" >&2
    sed 's/^/  /' "$WORK/p2p.err" >&2
    section_summary "p2p" "FAIL" \
        "\"handshakes_in_budget\":$P2P_FAST,\"succeeded\":$P2P_SUCC,\"sixteen_groups\":$P2P_GROUPS_N,\"time_ms\":$P2P_TIME"
    return 1
}

# --- section 2: sync ----------------------------------------------------------

section_sync() {
    printf '%s: sync: sync_probe --seeds <same> --checkpoint newest (fresh dir, internal deadline %s ms)\n' \
        "$SUITE" "$SYNC_DEADLINE_MS"
    SYNC_DIR="$WORK/sync-store"
    mkdir -p "$SYNC_DIR"
    SYNC_OUT=$(timeout "$SYNC_TIMEOUT_S" "$BIN_SYNC" \
        --seeds "$WORK/seeds.txt" --checkpoint newest --dir "$SYNC_DIR" \
        --deadline-ms "$SYNC_DEADLINE_MS" 2> "$WORK/sync.err")
    SYNC_ST=$?

    # JSON fields, not the exit code, classify the outcome (P2-A5-1-ER N4):
    # the probe exits 1 for BOTH "not synced" and "hard error".
    SYNC_F=$(printf '%s' "$SYNC_OUT" | jq -r '.synced // empty' 2>/dev/null)
    SYNC_TIP=$(printf '%s' "$SYNC_OUT" | jq -r '.tip // empty' 2>/dev/null)
    SYNC_TIME=$(printf '%s' "$SYNC_OUT" | jq -r '.time_ms // empty' 2>/dev/null)
    SYNC_BYTES=$(printf '%s' "$SYNC_OUT" | jq -r '.bytes // empty' 2>/dev/null)
    SYNC_PEERS=$(printf '%s' "$SYNC_OUT" | jq -r '.tip_peers // empty' 2>/dev/null)
    SYNC_GROUPS=$(printf '%s' "$SYNC_OUT" | jq -r '.sixteen_groups // empty' 2>/dev/null)

    if [ -z "$SYNC_F" ]; then
        REASON="hard error (exit $SYNC_ST, no JSON)"
        [ "$SYNC_ST" -eq 124 ] && REASON="outer timeout ($SYNC_TIMEOUT_S s), no JSON"
        printf '%s: sync: FAIL — %s\n' "$SUITE" "$REASON" >&2
        sed 's/^/  /' "$WORK/sync.err" >&2
        section_summary "sync" "FAIL" "\"reason\":\"$REASON\""
        return 1
    fi

    if [ "$SYNC_F" = "true" ] && [ -n "$SYNC_TIME" ] && [ "$SYNC_TIME" -lt "$SYNC_BUDGET_MS" ]; then
        printf '%s: sync: PASS — synced=true, tip %s, %s ms (< %s ms budget), %s bytes, %s tip peer(s) on %s /16(s)\n' \
            "$SUITE" "$SYNC_TIP" "$SYNC_TIME" "$SYNC_BUDGET_MS" "$SYNC_BYTES" "$SYNC_PEERS" "$SYNC_GROUPS"
        section_summary "sync" "PASS" \
            "\"synced\":true,\"tip\":$SYNC_TIP,\"time_ms\":$SYNC_TIME,\"budget_ms\":$SYNC_BUDGET_MS,\"bytes\":$SYNC_BYTES,\"tip_peers\":$SYNC_PEERS,\"sixteen_groups\":$SYNC_GROUPS"
        return 0
    fi

    if [ "$SYNC_F" = "true" ]; then
        printf '%s: sync: FAIL — synced but %s ms >= %s ms budget (PLAN §2.3 miss — a finding, threshold not tunable); tip %s\n' \
            "$SUITE" "$SYNC_TIME" "$SYNC_BUDGET_MS" "$SYNC_TIP" >&2
        section_summary "sync" "FAIL" \
            "\"synced\":true,\"reason\":\"budget exceeded\",\"tip\":$SYNC_TIP,\"time_ms\":$SYNC_TIME,\"budget_ms\":$SYNC_BUDGET_MS"
        return 1
    fi

    printf '%s: sync: FAIL — not synced (synced=false, tip %s, %s ms)\n' \
        "$SUITE" "$SYNC_TIP" "$SYNC_TIME" >&2
    sed 's/^/  /' "$WORK/sync.err" >&2
    section_summary "sync" "FAIL" \
        "\"synced\":false,\"reason\":\"not synced\",\"tip\":$SYNC_TIP,\"time_ms\":$SYNC_TIME"
    return 1
}

# --- section 3: checkpoints (Core cross-check) -------------------------------

section_checkpoints() {
    printf '%s: checkpoints: per-row getblockhash cross-check against local Core (%s)\n' \
        "$SUITE" "$RPC_URL"

    [ -f "$CKPT_JSON" ] || fail_top "committed checkpoint table $CKPT_JSON is missing"
    if [ ! -f "$RPC_COOKIE" ]; then
        printf '%s: checkpoints: SKIP — no local Core mainnet node (RPC cookie %s absent)\n' \
            "$SUITE" "$RPC_COOKIE"
        section_summary "checkpoints" "SKIP" \
            "\"reason\":\"no local Core mainnet node (cookie absent)\""
        return 0
    fi
    RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")

    NODE_TIP=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
    case "$NODE_TIP" in
        ''|*[!0-9]*)
            printf '%s: checkpoints: SKIP — local Core node unreachable at %s\n' \
                "$SUITE" "$RPC_URL"
            section_summary "checkpoints" "SKIP" \
                "\"reason\":\"local Core node unreachable\""
            return 0
            ;;
    esac

    NEWEST=$(jq -r '.checkpoints[-1].height' "$CKPT_JSON")
    TOTAL=$(jq -r '.checkpoints | length' "$CKPT_JSON")
    if [ "$NODE_TIP" -lt "$NEWEST" ]; then
        printf '%s: checkpoints: SKIP — local Core node at height %s is behind the table newest checkpoint %s\n' \
            "$SUITE" "$NODE_TIP" "$NEWEST"
        section_summary "checkpoints" "SKIP" \
            "\"reason\":\"node behind newest checkpoint\",\"node_tip\":$NODE_TIP,\"newest\":$NEWEST"
        return 0
    fi

    CKPT_CHECKED=0
    CKPT_MISMATCH=0
    while IFS='|' read -r CKPT_H CKPT_HASH; do
        [ -n "$CKPT_H" ] || continue
        CKPT_CHECKED=$((CKPT_CHECKED + 1))
        CKPT_CORE=$(rpc_call getblockhash "[$CKPT_H]" | jq -r '.result // empty' 2>/dev/null)
        if [ "$CKPT_CORE" != "$CKPT_HASH" ]; then
            CKPT_MISMATCH=$((CKPT_MISMATCH + 1))
            if [ "$CKPT_MISMATCH" -le 5 ]; then
                printf '%s: checkpoints: MISMATCH height %s — table %s, core %s\n' \
                    "$SUITE" "$CKPT_H" "$CKPT_HASH" "${CKPT_CORE:-<rpc error>}" >&2
            fi
        fi
    done <<EOF
$(jq -r '.checkpoints[] | [.height, .hash] | join("|")' "$CKPT_JSON")
EOF

    if [ "$CKPT_CHECKED" -eq "$TOTAL" ] && [ "$TOTAL" -gt 0 ] && [ "$CKPT_MISMATCH" -eq 0 ]; then
        printf '%s: checkpoints: PASS — %s/%s row(s) match Core getblockhash (node tip %s)\n' \
            "$SUITE" "$CKPT_CHECKED" "$TOTAL" "$NODE_TIP"
        section_summary "checkpoints" "PASS" \
            "\"checked\":$CKPT_CHECKED,\"total\":$TOTAL,\"mismatches\":0,\"node_tip\":$NODE_TIP"
        return 0
    fi

    printf '%s: checkpoints: FAIL — %s mismatch(es) of %s row(s) checked (node tip %s)\n' \
        "$SUITE" "$CKPT_MISMATCH" "$CKPT_CHECKED" "$NODE_TIP" >&2
    section_summary "checkpoints" "FAIL" \
        "\"checked\":$CKPT_CHECKED,\"total\":$TOTAL,\"mismatches\":$CKPT_MISMATCH,\"node_tip\":$NODE_TIP"
    return 1
}

# --- run ----------------------------------------------------------------------

section_p2p || RC=1
section_sync || RC=1
section_checkpoints || RC=1

if [ "$RC" -eq 0 ]; then
    printf '%s: PASS — all sections PASS or documented SKIP\n' "$SUITE"
else
    printf '%s: FAIL — one or more sections failed\n' "$SUITE" >&2
fi
exit "$RC"
