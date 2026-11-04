#!/bin/sh
# mainnet-ro — mainnet read-only acceptance suite (PLAN §9.4). Sections
# 1–3 are P2-A5-3 (the two committed probes + the P2-A5-2 checkpoint
# cross-check); sections 4–7 are P3-A6 (SML, ChainLock, watch set, bloom
# stats).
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
#   4. sml         sml_probe exits 0: the smartnode list resolves at
#                  tip − 8 and both coinbase roots (smartnode Merkle root +
#                  quorum commitment-set root) verify (PLAN §5.6).
#   5. chainlock   cl_probe: the network's best ChainLock verifies against
#                  its historical quorum pool and is reported NOT live — the
#                  steady state since the last CL. A verified AND live CL is
#                  a PASS with a "notable change" note, not a failure
#                  (PLAN §9.4).
#   6. watch       scan_probe --watch test-vectors/mainnet/watch.json over
#                  full history (--from 1, the first mined block — the probe
#                  rejects --from 0): the delivered history and balance equal
#                  ElectrumX's for every corpus address (electrum_match).
#                  Wall time is always recorded; the PLAN §2.3 10-minute
#                  full-history budget is ENFORCED only under --nightly. If
#                  ~/.config/raptor-lite-tests/mainnet.env (written by
#                  P3-B5-1's mainnet-spend) holds the test wallet's xpub, a
#                  birthday restore of it runs too — from RL_TEST_BIRTH
#                  (the node height at wallet creation, P3-G-F3; a missing
#                  birthday falls back to the 1-year-old row) — its
#                  < 60 s budget always enforced.
#   7. bloom       records the bloom privacy stats of the section-6 scan
#                  (no threshold — record only).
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
#   - chainlock:   needs the same local Core node as cl_probe's read-only
#     oracle (best ChainLock + guard headers). Absent -> documented SKIP,
#     the same precondition class as checkpoints.
#   - p2p / sync:   need outbound network to mainnet :10226. A host without
#     it FAILs them — this suite is the acceptance oracle, not a
#     loopback test, so there is no network-isolation skip.
#   - watch / bloom: ElectrumX (x1/x2.raptoreum.com:50001) is REQUIRED, not
#     skippable: both endpoints unreachable after WATCH_ATTEMPTS retries is a
#     FAIL. The section-6 birthday restore is env-dependent, not
#     host-dependent: it runs only when P3-B5-1's env file
#     (~/.config/raptor-lite-tests/mainnet.env, chmod 600) exists and holds
#     the test wallet's xpub; an absent env file is a recorded note inside
#     the watch section, never a section-level SKIP.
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
#      NIGHTLY=1    equivalent to the `--nightly` arg (the xtask suite hook
#                   forwards no arguments): enforce the watch section's
#                   10-minute full-history budget (PLAN §2.3).

set -u

# --nightly (or NIGHTLY=1): enforce the watch section's 10-minute
# full-history budget. The xtask suite hook forwards no arguments, so the
# env form is how a nightly profile would flip it; a direct
# `sh tools/suites/mainnet-ro.sh --nightly` works too.
NIGHTLY="${NIGHTLY:-0}"
for _arg in "$@"; do
    [ "$_arg" = "--nightly" ] && NIGHTLY=1
done

SUITE="mainnet-ro"
PORT=10226

# --- PLAN constants (assertions) -------------------------------------------
P2P_MIN=3            # >= 3 handshakes (PLAN §11 P2-A1)
P2P_GROUPS=2         # >= 2 distinct /16 prefixes (PLAN §3.14, §5.13)
P2P_BUDGET_MS=30000  # within 30 s (PLAN §11 P2-A1)
SYNC_BUDGET_MS=15000 # new wallet -> synced < 15 s @ 50 Mbit (PLAN §2.3)
SYNC_DEADLINE_MS=200000  # probe-internal worst-case bound (JSON still emitted)
SYNC_TIMEOUT_S=240   # outer hang guard, above the internal deadline
SML_TIMEOUT_S=600    # sml_probe outer hang guard (internal header deadline 300 s)
CL_TIMEOUT_S=420     # cl_probe outer hang guard (P2P clsig + SML jump diff)
WATCH_FROM=1         # full history: the first mined block (the probe rejects --from 0)
WATCH_TIMEOUT_S=10800 # per-attempt outer hang guard for the full-history scan.
                      # PLAN §2.3 budgets <10 min; at ~90 blocks/s that is hours
                      # for 1.4M blocks, so we need the true rate. 3 h is the
                      # runaway cutoff, not a target. (Operator 2026-11-01.)
WATCH_ATTEMPTS=1     # one attempt (the probe itself retries x1 -> x2); more
                     # attempts only if ElectrumX is down (operator 2026-11-01)
WATCH_BUDGET_MS=600000  # PLAN §2.3: full-history restore < 10 min (--nightly only)
BIRTH_BUDGET_MS=60000   # PLAN §2.3: birthday restore < 60 s (always enforced)
BIRTH_GAP=20           # xpub derivation gap for the birthday restore
ELECTRUM_X1="x1.raptoreum.com:50001"  # scan_probe's default oracle
ELECTRUM_X2="x2.raptoreum.com:50001"  # scan_probe's fallback oracle
TEST_ENV="$HOME/.config/raptor-lite-tests/mainnet.env"  # P3-B5-1 (chmod 600)

SEEDS_JSON=crates/rl-p2p/seeds/mainnet.json
CKPT_JSON=crates/rl-spv/checkpoints_mainnet.json
BIN_P2P=target/debug/p2p_probe
BIN_SYNC=target/debug/sync_probe
BIN_SML=target/debug/sml_probe
BIN_CL=target/debug/cl_probe
BIN_SCAN=target/release/scan_probe   # watch/bloom run RELEASE (PLAN §2.3 budget
                                     # is meaningless on a debug binary)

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

# jq -r "$1" over the JSON string $2 — POSIX stand-in for a here-string
# (this suite is #!/bin/sh, and here-strings are bash-only).
jget() {
    printf '%s\n' "$2" | jq -r "$1" 2>/dev/null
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
# One debug build covers p2p/sync/sml/cl (fast sections); scan_probe is
# built RELEASE because the watch section measures the PLAN §2.3 full-history
# budget, which a debug binary cannot answer.

printf '%s: building p2p_probe, sync_probe, sml_probe, cl_probe (cargo build) + scan_probe (release)\n' "$SUITE"
if ! cargo build -p rl-p2p -p rl-spv; then
    fail_top "probe build failed (cargo build -p rl-p2p -p rl-spv)"
fi
if ! cargo build --release -p rl-spv --bin scan_probe; then
    fail_top "release scan_probe build failed (cargo build --release -p rl-spv --bin scan_probe)"
fi
[ -x "$BIN_P2P" ] || fail_top "$BIN_P2P missing after build"
[ -x "$BIN_SYNC" ] || fail_top "$BIN_SYNC missing after build"
[ -x "$BIN_SML" ] || fail_top "$BIN_SML missing after build"
[ -x "$BIN_CL" ] || fail_top "$BIN_CL missing after build"
[ -x "$BIN_SCAN" ] || fail_top "$BIN_SCAN missing after build"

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

# --- section 4: sml ----------------------------------------------------------

section_sml() {
    printf '%s: sml: sml_probe --seeds <committed> --dir <fresh> (internal header deadline 300 s)\n' "$SUITE"
    SML_DIR=$(mktemp -d "${WORK}/sml.XXXXXX")
    SML_OUT=$(timeout "$SML_TIMEOUT_S" "$BIN_SML" \
        --seeds "$WORK/seeds.txt" --dir "$SML_DIR" 2> "$WORK/sml.err")
    SML_ST=$?
    SML_JSON=""
    # sml_probe's stdout is exactly one (multi-line, pretty) JSON object —
    # every log line goes to stderr — so validate the whole capture.
    if [ -n "$SML_OUT" ] && printf '%s\n' "$SML_OUT" | jq -e . >/dev/null 2>&1; then
        SML_JSON="$SML_OUT"
    fi

    if [ "$SML_ST" -ne 0 ] || [ -z "$SML_JSON" ]; then
        if [ "$SML_ST" -eq 124 ]; then
            printf '%s: sml: FAIL — outer timeout (%s s), no JSON\n' "$SUITE" "$SML_TIMEOUT_S" >&2
            SML_REASON="outer timeout ${SML_TIMEOUT_S}s, no JSON"
        else
            printf '%s: sml: FAIL — exit %s, no valid JSON\n' "$SUITE" "$SML_ST" >&2
            sed 's/^/  /' "$WORK/sml.err" | awk 'NR <= 20' >&2
            SML_REASON="exit ${SML_ST}, no JSON"
        fi
        section_summary "sml" "FAIL" "\"reason\":\"$SML_REASON\""
        return 1
    fi

    S_MN_OK=$(jget '.mn_root_ok // empty' "$SML_JSON")
    S_Q_OK=$(jget '.quorum_root_ok // empty' "$SML_JSON")
    S_H=$(jget '.height // empty' "$SML_JSON")
    S_MS=$(jget '.ms // empty' "$SML_JSON")
    S_QBY=$(jget '([.quorums_by_type // {} | to_entries[].value] | add) // 0' "$SML_JSON")
    [ -n "$S_QBY" ] || S_QBY=0
    S_FIELDS=""
    [ -n "$S_H" ] && S_FIELDS="\"height\":$S_H"
    [ -n "$S_QBY" ] && S_FIELDS="${S_FIELDS:+$S_FIELDS,}\"quorums_by_type_total\":$S_QBY"
    [ -n "$S_MS" ] && S_FIELDS="${S_FIELDS:+$S_FIELDS,}\"ms\":$S_MS"

    if [ "$S_MN_OK" = "true" ] && [ "$S_Q_OK" = "true" ]; then
        printf '%s: sml: PASS — smartnode list at height %s: both coinbase roots verify (mn_root_ok, quorum_root_ok), %s quorum(s), %s ms\n' \
            "$SUITE" "$S_H" "$S_QBY" "$S_MS"
        section_summary "sml" "PASS" "$S_FIELDS"
        return 0
    fi

    printf '%s: sml: FAIL — roots not both verified (mn_root_ok=%s quorum_root_ok=%s) at height %s\n' \
        "$SUITE" "${S_MN_OK:-?}" "${S_Q_OK:-?}" "${S_H:-?}" >&2
    section_summary "sml" "FAIL" \
        "\"mn_root_ok\":${S_MN_OK:-false},\"quorum_root_ok\":${S_Q_OK:-false}${S_FIELDS:+,$S_FIELDS}"
    return 1
}

# --- section 5: chainlock ----------------------------------------------------

section_chainlock() {
    printf '%s: chainlock: cl_probe --chain mainnet --oracle %s (local Core node, read-only)\n' \
        "$SUITE" "${RPC_URL#http://}"

    if [ ! -f "$RPC_COOKIE" ]; then
        printf '%s: chainlock: SKIP — no RPC cookie at %s (local Core node prerequisite, same class as checkpoints)\n' \
            "$SUITE" "$RPC_COOKIE"
        section_summary "chainlock" "SKIP" "\"reason\":\"no local Core node (cookie absent)\""
        return 0
    fi
    RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")
    NODE_TIP=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
    case "$NODE_TIP" in
        ''|*[!0-9]*)
            printf '%s: chainlock: SKIP — local Core node at %s unreachable (read-only oracle prerequisite)\n' \
                "$SUITE" "$RPC_URL"
            section_summary "chainlock" "SKIP" "\"reason\":\"local Core node unreachable\""
            return 0
            ;;
    esac

    CL_DIR=$(mktemp -d "${WORK}/cl.XXXXXX")
    CL_OUT=$(timeout "$CL_TIMEOUT_S" "$BIN_CL" \
        --chain mainnet --seeds "$WORK/seeds.txt" --oracle "${RPC_URL#http://}" \
        --cookie-file "$RPC_COOKIE" --dir "$CL_DIR" 2> "$WORK/cl.err")
    CL_ST=$?
    CL_JSON=""
    if [ -n "$CL_OUT" ]; then
        CL_JSON=$(printf '%s\n' "$CL_OUT" | sed -n '$p')
    fi
    case "$CL_JSON" in
        "{"*) jq -e . >/dev/null 2>&1 <<EJ || CL_JSON=""
$CL_JSON
EJ
            ;;
    esac

    if [ "$CL_ST" -ne 0 ] || [ -z "$CL_JSON" ]; then
        if [ "$CL_ST" -eq 124 ]; then
            printf '%s: chainlock: FAIL — outer timeout (%s s), no JSON\n' "$SUITE" "$CL_TIMEOUT_S" >&2
            CL_REASON="outer timeout ${CL_TIMEOUT_S}s, no JSON"
        else
            printf '%s: chainlock: FAIL — exit %s, no valid JSON\n' "$SUITE" "$CL_ST" >&2
            sed 's/^/  /' "$WORK/cl.err" | awk 'NR <= 20' >&2
            CL_REASON="exit ${CL_ST}, no JSON"
        fi
        section_summary "chainlock" "FAIL" "\"reason\":\"$CL_REASON\""
        return 1
    fi

    C_VERIFIED=$(jget '.verified // empty' "$CL_JSON")
    C_LIVE=$(jget '.live // empty' "$CL_JSON")
    C_H=$(jget '.height // empty' "$CL_JSON")
    C_HASH=$(jget '.block_hash // empty' "$CL_JSON")
    C_TIP=$(jget '.tip // empty' "$CL_JSON")
    C_MS=$(jget '.ms // empty' "$CL_JSON")
    C_FIELDS=""
    [ -n "$C_H" ] && C_FIELDS="\"height\":$C_H"
    [ -n "$C_HASH" ] && C_FIELDS="${C_FIELDS:+$C_FIELDS,}\"block_hash\":\"$C_HASH\""
    [ -n "$C_TIP" ] && C_FIELDS="${C_FIELDS:+$C_FIELDS,}\"tip\":$C_TIP"
    [ -n "$C_MS" ] && C_FIELDS="${C_FIELDS:+$C_FIELDS,}\"ms\":$C_MS"

    if [ "$C_VERIFIED" != "true" ]; then
        printf '%s: chainlock: FAIL — best ChainLock (height %s) did NOT verify (verified=%s live=%s, node tip %s)\n' \
            "$SUITE" "$C_H" "${C_VERIFIED:-?}" "${C_LIVE:-?}" "${C_TIP:-?}" >&2
        section_summary "chainlock" "FAIL" \
            "\"verified\":${C_VERIFIED:-false},\"live\":${C_LIVE:-false}${C_FIELDS:+,$C_FIELDS}"
        return 1
    fi

    if [ "$C_LIVE" = "true" ]; then
        # A freshly established ChainLock: verifies AND is live. Not a
        # failure — PLAN §9.4 calls it a notable change to surface.
        printf '%s: chainlock: PASS — best ChainLock (height %s) verifies and is LIVE at node tip %s — notable change (a new ChainLock has landed)\n' \
            "$SUITE" "$C_H" "${C_TIP:-?}"
        section_summary "chainlock" "PASS" \
            "\"verified\":true,\"live\":true,\"notable_change\":\"new live ChainLock\"${C_FIELDS:+,$C_FIELDS}"
        return 0
    fi

    printf '%s: chainlock: PASS — best ChainLock (height %s) verifies, reported NOT live (node tip %s) — steady state\n' \
        "$SUITE" "$C_H" "${C_TIP:-?}"
    section_summary "chainlock" "PASS" \
        "\"verified\":true,\"live\":false${C_FIELDS:+,$C_FIELDS}"
    return 0
}

# --- section 6: watch (+ birthday restore) -----------------------------------

# scan_probe's stderr signature for "both ElectrumX endpoints failed": it
# logs the primary failure, then tries the fallback and fails there too.
electrum_down() {
    grep -q "electrum $ELECTRUM_X1 failed" "$1" 2>/dev/null && \
        grep -q "electrum fallback $ELECTRUM_X2" "$1" 2>/dev/null
}

# Bounded stderr dump: last $2 (default 30) lines of $1, indented.
err_tail() {
    _ET_N=${2:-30}
    _ET_TOTAL=$(wc -l < "$1" 2>/dev/null) || _ET_TOTAL=0
    _ET_START=$(( _ET_TOTAL - _ET_N + 1 ))
    [ "$_ET_START" -lt 1 ] && _ET_START=1
    sed -n "${_ET_START},\$p" "$1" 2>/dev/null | sed 's/^/  /'
}

# One KEY=VALUE from P3-B5-1's env file, $1 = ERE the key must match
# (e.g. 'XPUB'). awk-parsed — the file is never eval'd and its values are
# never printed by this suite; the xpub is public material, the password
# is only ever passed to a binary on disk.
env_val() {
    awk -F= -v re="$1" 'NF >= 2 && $1 ~ re { print $2; exit }' "$TEST_ENV" 2>/dev/null \
        | tr -d '"' | tr -d "'"
}

# First block height whose timestamp is >= $1 (unix secs): binary search
# over the local node (getblockhash + getblockheader .time — Core has no
# getblocktime; the block header's .time is the block timestamp). Prints
# the height; non-zero when the node cannot answer, with the failing RPC
# named on stderr so the caller can report it in the skip reason.
d2h_fail() {
    printf 'date_to_height: node RPC %s failed\n' "$1" >&2
    return 1
}

date_to_height() {
    D2H_T="$1"
    D2H_LO=1
    D2H_HI=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
    case "$D2H_HI" in
        ''|*[!0-9]*) d2h_fail getblockcount ;;
    esac
    [ "$D2H_HI" -lt 1 ] && d2h_fail getblockcount
    while [ "$D2H_LO" -lt "$D2H_HI" ]; do
        D2H_MID=$(( (D2H_LO + D2H_HI) / 2 ))
        D2H_HASH=$(rpc_call getblockhash "[$D2H_MID]" | jq -r '.result // empty' 2>/dev/null)
        [ -z "$D2H_HASH" ] && d2h_fail getblockhash
        D2H_BT=$(rpc_call getblockheader "[\"$D2H_HASH\"]" | jq -r '.result.time // empty' 2>/dev/null)
        case "$D2H_BT" in
            ''|*[!0-9]*) d2h_fail getblockheader ;;
        esac
        if [ "$D2H_BT" -lt "$D2H_T" ]; then
            D2H_LO=$(( D2H_MID + 1 ))
        else
            D2H_HI=$D2H_MID
        fi
    done
    printf '%s\n' "$D2H_LO"
}

section_watch() {
    printf '%s: watch: scan_probe --watch test-vectors/mainnet/watch.json over full history (--from %s)\n' \
        "$SUITE" "$WATCH_FROM"
    if [ "$NIGHTLY" = "1" ]; then
        printf '%s: watch: PLAN §2.3 full-history budget %s ms ENFORCED (--nightly)\n' "$SUITE" "$WATCH_BUDGET_MS"
    else
        printf '%s: watch: wall time recorded; PLAN §2.3 budget %s ms enforced only under --nightly\n' \
            "$SUITE" "$WATCH_BUDGET_MS"
    fi

    CORPUS_ADS=$(jq '.addresses | length' test-vectors/mainnet/watch.json 2>/dev/null)
    case "$CORPUS_ADS" in
        ''|*[!0-9]*) fail_top "cannot read the watch corpus (test-vectors/mainnet/watch.json)" ;;
    esac

    REPORT="$WORK/watch-report.json"
    rm -f "$REPORT" "$WORK/scan.out" "$WORK/scan.err"
    ATTEMPT=0
    ORACLE_DOWN=0
    while [ "$ATTEMPT" -lt "$WATCH_ATTEMPTS" ]; do
        ATTEMPT=$(( ATTEMPT + 1 ))
        [ "$ATTEMPT" -gt 1 ] && \
            printf '%s: watch: attempt %s/%s (retry)\n' "$SUITE" "$ATTEMPT" "$WATCH_ATTEMPTS"
        timeout "$WATCH_TIMEOUT_S" "$BIN_SCAN" \
            --watch test-vectors/mainnet/watch.json --from "$WATCH_FROM" \
            --seeds "$SEEDS_JSON" > "$WORK/scan.out" 2> "$WORK/scan.err"
        SCAN_ST=$?
        if [ -s "$WORK/scan.out" ] && jq -e . "$WORK/scan.out" >/dev/null 2>&1; then
            mv "$WORK/scan.out" "$REPORT"
            break
        fi
        if [ "$SCAN_ST" -eq 124 ]; then
            printf '%s: watch: attempt %s: outer timeout (%s s), no JSON\n' \
                "$SUITE" "$ATTEMPT" "$WATCH_TIMEOUT_S" >&2
        elif electrum_down "$WORK/scan.err"; then
            ORACLE_DOWN=1
            printf '%s: watch: attempt %s: ElectrumX unreachable on both %s and %s\n' \
                "$SUITE" "$ATTEMPT" "$ELECTRUM_X1" "$ELECTRUM_X2" >&2
        else
            printf '%s: watch: attempt %s: hard error (exit %s), no JSON\n' \
                "$SUITE" "$ATTEMPT" "$SCAN_ST" >&2
        fi
        err_tail "$WORK/scan.err" 10
    done

    if [ ! -s "$REPORT" ]; then
        if [ "$ORACLE_DOWN" -eq 1 ]; then
            printf '%s: watch: FAIL — ElectrumX unreachable on both %s and %s after %s attempt(s); the oracle is required\n' \
                "$SUITE" "$ELECTRUM_X1" "$ELECTRUM_X2" "$WATCH_ATTEMPTS" >&2
            section_summary "watch" "FAIL" \
                "\"reason\":\"electrum unreachable on both endpoints after ${WATCH_ATTEMPTS} retries\""
        else
            printf '%s: watch: FAIL — no valid JSON after %s attempt(s)\n' "$SUITE" "$ATTEMPT" >&2
            section_summary "watch" "FAIL" \
                "\"reason\":\"no JSON after ${ATTEMPT} attempt(s)\""
        fi
        return 1
    fi

    W_MATCH=$(jq -r '.electrum_match // empty' "$REPORT")
    W_MS=$(jq -r '.ms // empty' "$REPORT")
    # balance_sats is the ElectrumX value the scan must equal: electrum_match
    # asserts the delivered set covers every in-range paying entry and pays
    # nothing else, i.e. the scan-derived balance equals the oracle's.
    W_BAL=$(jq -r '.balance_sats // empty' "$REPORT")
    W_BLOCKS=$(jq -r '.blocks_scanned // empty' "$REPORT")
    W_ADS=$(jq -r '.addresses | length' "$REPORT")
    W_EP=$(jq -r '.details.electrum // empty' "$REPORT")
    W_MISS=$(jq -r '.details.missing_from_scan | length' "$REPORT" 2>/dev/null)
    W_EXTRA=$(jq -r '.details.extra_in_scan | length' "$REPORT" 2>/dev/null)
    W_UNM=$(jq -r '.details.unmatched_payments | length' "$REPORT" 2>/dev/null)

    W_RC=0
    W_FIELDS="\"electrum_match\":${W_MATCH:-false}"
    [ -n "$W_ADS" ] && W_FIELDS="$W_FIELDS,\"addresses\":$W_ADS"
    [ -n "$W_BLOCKS" ] && W_FIELDS="$W_FIELDS,\"blocks_scanned\":$W_BLOCKS"
    [ -n "$W_BAL" ] && W_FIELDS="$W_FIELDS,\"balance_sats\":$W_BAL"
    [ -n "$W_MS" ] && W_FIELDS="$W_FIELDS,\"ms\":$W_MS"
    [ -n "$W_EP" ] && W_FIELDS="$W_FIELDS,\"electrum\":\"$W_EP\""

    if [ "$W_MATCH" != "true" ] || [ "$W_ADS" != "$CORPUS_ADS" ]; then
        W_RC=1
        [ "$W_ADS" != "$CORPUS_ADS" ] && \
            printf '%s: watch: FAIL — corpus covers %s address(es) but the scan reports %s\n' \
                "$SUITE" "$CORPUS_ADS" "${W_ADS:-0}" >&2
        printf '%s: watch: FAIL — electrum_match=%s (missing=%s extra=%s unmatched_payments=%s) — balance/history do not equal ElectrumX\n' \
            "$SUITE" "${W_MATCH:-?}" "${W_MISS:-?}" "${W_EXTRA:-?}" "${W_UNM:-?}" >&2
    elif [ "$NIGHTLY" = "1" ] && [ -n "$W_MS" ] && [ "$W_MS" -ge "$WATCH_BUDGET_MS" ]; then
        W_RC=1
        printf '%s: watch: FAIL — electrum_match=true but %s ms >= %s ms budget (PLAN §2.3 miss — a finding, threshold not tunable)\n' \
            "$SUITE" "$W_MS" "$WATCH_BUDGET_MS" >&2
    else
        if [ "$NIGHTLY" = "1" ]; then
            printf '%s: watch: PASS — %s/%s address(es) equal ElectrumX (%s), %s blocks, balance %s sats, %s ms < %s ms budget\n' \
                "$SUITE" "$W_ADS" "$CORPUS_ADS" "${W_EP:-?}" "${W_BLOCKS:-?}" "${W_BAL:-?}" "$W_MS" "$WATCH_BUDGET_MS"
        else
            printf '%s: watch: PASS — %s/%s address(es) equal ElectrumX (%s), %s blocks, balance %s sats, %s ms (budget %s ms not enforced; --nightly)\n' \
                "$SUITE" "$W_ADS" "$CORPUS_ADS" "${W_EP:-?}" "${W_BLOCKS:-?}" "${W_BAL:-?}" "$W_MS" "$WATCH_BUDGET_MS"
        fi
    fi

    # Birthday restore of the test wallet's xpub (P3-B5-1's env file). Runs
    # only when the env exists and holds an xpub; an absent env is a recorded
    # note, not a section-level outcome. Its < 60 s budget (PLAN §2.3) is
    # always enforced.
    B_RC=0
    B_FIELDS=""
    if [ ! -f "$TEST_ENV" ]; then
        B_FIELDS="\"birthday\":\"skipped: env file absent (written by P3-B5-1)\""
        printf '%s: watch: birthday restore skipped — %s absent (written by P3-B5-1)\n' \
            "$SUITE" "$TEST_ENV"
    else
        B_XPUB=$(env_val 'XPUB')
        if [ -z "$B_XPUB" ]; then
            B_FIELDS="\"birthday\":\"skipped: env file holds no *XPUB* key\""
            printf '%s: watch: birthday restore skipped — %s holds no *XPUB* key\n' \
                "$SUITE" "$TEST_ENV"
        else
            B_VAL=$(env_val 'BIRTH')
            B_FROM=""
            B_SKIP=""
            case "$B_VAL" in
                ''|*[!0-9]*)
                    # Not a raw height: a date (or missing). Missing birthday
                    # falls back to the PLAN §2.3 < 1 year row: the last 365
                    # days covers every wallet younger than a year.
                    if [ -n "$B_VAL" ]; then
                        B_TS=$(date -u -d "$B_VAL" +%s 2>/dev/null) || B_TS=""
                    else
                        B_TS=$(date -u -d '365 days ago' +%s 2>/dev/null) || B_TS=""
                    fi
                    if [ -z "$B_TS" ]; then
                        B_SKIP="birthday '${B_VAL:-absent}' unresolvable by date(1)"
                    elif [ ! -f "$RPC_COOKIE" ]; then
                        B_SKIP="birthday needs the local node for date->height (cookie absent)"
                    else
                        RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")
                        B_D2H_ERR="$WORK/d2h.err"
                        : > "$B_D2H_ERR"
                        B_FROM=$(date_to_height "$B_TS" 2> "$B_D2H_ERR") || B_FROM=""
                        case "$B_FROM" in
                            ''|*[!0-9]*)
                                # Name the RPC that failed (Core has no
                                # getblocktime; getblockheader .time is what
                                # date_to_height reads) instead of the old
                                # blanket "local node unreachable".
                                B_D2H_FAIL=$(sed -n '1p' "$B_D2H_ERR" 2>/dev/null \
                                    | sed 's/^date_to_height: //')
                                B_SKIP="date->height resolution failed (${B_D2H_FAIL:-node RPC failed})"
                                ;;
                            *)
                                # Clamp to the node tip: a future birthday
                                # would otherwise start the scan past it.
                                B_TIP=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
                                case "$B_TIP" in
                                    ''|*[!0-9]*) : ;;
                                    *) [ "$B_FROM" -gt "$B_TIP" ] && B_FROM=$B_TIP ;;
                                esac
                                ;;
                        esac
                    fi
                    ;;
                *)
                    B_FROM=$B_VAL
                    ;;
            esac

            if [ -n "$B_SKIP" ]; then
                B_FIELDS="\"birthday\":\"skipped: $B_SKIP\""
                printf '%s: watch: birthday restore skipped — %s\n' "$SUITE" "$B_SKIP"
            elif [ -z "$B_FROM" ]; then
                B_FIELDS="\"birthday\":\"skipped: no usable birthday in env file\""
                printf '%s: watch: birthday restore skipped — no usable birthday in %s\n' "$SUITE" "$TEST_ENV"
            else
                B_TIMEOUT=180   # 3x the 60 s budget: hang guard, not a soft limit
                printf '%s: watch: birthday restore: scan_probe --xpub <test wallet xpub> --gap %s --from %s (budget %s ms)\n' \
                    "$SUITE" "$BIRTH_GAP" "$B_FROM" "$BIRTH_BUDGET_MS"
                timeout "$B_TIMEOUT" "$BIN_SCAN" \
                    --xpub "$B_XPUB" --gap "$BIRTH_GAP" --from "$B_FROM" \
                    --seeds "$SEEDS_JSON" > "$WORK/birth.out" 2> "$WORK/birth.err"
                B_ST=$?
                if [ -s "$WORK/birth.out" ] && jq -e . "$WORK/birth.out" >/dev/null 2>&1; then
                    B_MATCH=$(jq -r '.electrum_match // empty' "$WORK/birth.out")
                    B_MS=$(jq -r '.ms // empty' "$WORK/birth.out")
                    B_ADS=$(jq -r '.addresses | length' "$WORK/birth.out")
                    if [ "$B_ST" -eq 0 ] && [ "$B_MATCH" = "true" ] && [ -n "$B_MS" ] && [ "$B_MS" -lt "$BIRTH_BUDGET_MS" ]; then
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"addresses\":$B_ADS,\"ms\":$B_MS,\"budget_ms\":$BIRTH_BUDGET_MS}"
                        printf '%s: watch: birthday restore PASS — xpub derives %s address(es), %s ms < %s ms\n' \
                            "$SUITE" "${B_ADS:-?}" "$B_MS" "$BIRTH_BUDGET_MS"
                    else
                        B_RC=1
                        if [ "$B_ST" -eq 0 ] && [ "$B_MATCH" = "true" ]; then
                            printf '%s: watch: birthday restore FAIL — %s ms >= %s ms budget (PLAN §2.3 miss — a finding, threshold not tunable)\n' \
                                "$SUITE" "$B_MS" "$BIRTH_BUDGET_MS" >&2
                        else
                            printf '%s: watch: birthday restore FAIL — exit %s electrum_match=%s (from %s)\n' \
                                "$SUITE" "$B_ST" "${B_MATCH:-?}" "$B_FROM" >&2
                            err_tail "$WORK/birth.err" 10
                        fi
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"ms\":${B_MS:-null},\"budget_ms\":$BIRTH_BUDGET_MS,\"match\":${B_MATCH:-false},\"fail\":true}"
                    fi
                else
                    if [ "$B_ST" -eq 124 ]; then
                        B_RC=1
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"fail\":\"outer timeout ${B_TIMEOUT}s\"}"
                        printf '%s: watch: birthday restore FAIL — outer timeout (%s s), no JSON\n' \
                            "$SUITE" "$B_TIMEOUT" >&2
                    elif electrum_down "$WORK/birth.err"; then
                        # A transient oracle blip on this sub-check only (the
                        # main run above already proved the oracle reachable):
                        # recorded note, not a section failure.
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"skipped\":\"electrum blip on sub-check\"}"
                        printf '%s: watch: birthday restore skipped — ElectrumX blip on the sub-check (main scan already verified the oracle)\n' "$SUITE"
                    else
                        B_RC=1
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"fail\":\"hard error (exit $B_ST)\"}"
                        printf '%s: watch: birthday restore FAIL — hard error (exit %s), no JSON\n' \
                            "$SUITE" "$B_ST" >&2
                        err_tail "$WORK/birth.err" 10
                    fi
                fi
            fi
        fi
    fi

    if [ "$W_RC" -eq 0 ] && [ "$B_RC" -eq 0 ]; then
        section_summary "watch" "PASS" "$W_FIELDS,$B_FIELDS"
        return 0
    fi
    section_summary "watch" "FAIL" "\"status\":\"failed\",$W_FIELDS,$B_FIELDS"
    return 1
}

# --- section 7: bloom --------------------------------------------------------

section_bloom() {
    printf '%s: bloom: privacy stats from the section-6 scan (record only, no threshold)\n' "$SUITE"
    REPORT="$WORK/watch-report.json"
    if [ ! -s "$REPORT" ]; then
        printf '%s: bloom: SKIP — no section-6 scan report to read (see the watch section)\n' "$SUITE"
        section_summary "bloom" "SKIP" "\"reason\":\"no scan report (watch section)\""
        return 0
    fi
    B_PEERS=$(jq -r '.peers // empty' "$REPORT")
    B_ELEM=$(jq -r '.bloom.elements // empty' "$REPORT")
    B_DECOY=$(jq -r '.bloom.decoys // empty' "$REPORT")
    B_RELOAD=$(jq -r '.bloom.reloads // empty' "$REPORT")
    B_FP=$(jq -r '.bloom.fp_observed // empty' "$REPORT")
    B_ITEMS=$(jq -r '.bloom.items_per_tx.avg // empty' "$REPORT")
    B_FPTX=$(jq -r '.details.fp_txs | length' "$REPORT" 2>/dev/null)
    [ -n "$B_FPTX" ] || B_FPTX=0
    B_BYTES=$(jq -r '([.bloom.load_traces // [] | .bytes] | add) // 0' "$REPORT" 2>/dev/null)
    [ -n "$B_BYTES" ] || B_BYTES=0
    # Per-peer privacy stats (P4-A2-4): elements/decoys/fp-matches/share of
    # the real set per peer, from the report's `bloom.per_peer` (latest load
    # per peer + false-positive attribution).
    B_PERPEER=$(jq -c '.bloom.per_peer // []' "$REPORT" 2>/dev/null)
    [ -n "$B_PERPEER" ] || B_PERPEER="[]"
    B_PPSUM=$(jq -r '[.bloom.per_peer // [] | .[] | "\(.peer): \(.elements) elem/\(.decoys) decoy/\(.fp_matches) fp (\((.share_pct * 10 | round) / 10)%)" ] | join("; ")' "$REPORT" 2>/dev/null)
    B_FIELDS=""
    [ -n "$B_PEERS" ] && B_FIELDS="\"peers\":$B_PEERS"
    [ -n "$B_ELEM" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"filter_elements\":$B_ELEM"
    [ -n "$B_DECOY" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"decoys\":$B_DECOY"
    [ -n "$B_RELOAD" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"reloads\":$B_RELOAD"
    [ -n "$B_FP" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"fp_observed\":$B_FP"
    B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"fp_txs\":$B_FPTX"
    [ -n "$B_ITEMS" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"items_per_tx_avg\":$B_ITEMS"
    B_FIELDS="$B_FIELDS,\"filterload_bytes\":$B_BYTES"
    [ "$B_PERPEER" != "[]" ] && B_FIELDS="${B_FIELDS:+$B_FIELDS,}\"per_peer\":$B_PERPEER"
    [ -n "$B_PPSUM" ] && B_PPSUM="; per-peer $B_PPSUM" || B_PPSUM=""
    printf '%s: bloom: PASS (record) — %s peer(s): filter %s elements (%s decoy(s)), %s reload(s), %s filterload bytes, items/tx avg %s, FP observed %s%s\n' \
        "$SUITE" "${B_PEERS:-?}" "${B_ELEM:-?}" "${B_DECOY:-?}" "${B_RELOAD:-?}" "$B_BYTES" "${B_ITEMS:-n/a}" "${B_FP:-?}" "$B_PPSUM"
    section_summary "bloom" "PASS" "$B_FIELDS"
    return 0
}

# --- run ----------------------------------------------------------------------

section_p2p || RC=1
section_sync || RC=1
section_checkpoints || RC=1
section_sml || RC=1
section_chainlock || RC=1
section_watch || RC=1
section_bloom || RC=1

if [ "$RC" -eq 0 ]; then
    printf '%s: PASS — all sections PASS or documented SKIP\n' "$SUITE"
else
    printf '%s: FAIL — one or more sections failed\n' "$SUITE" >&2
fi
exit "$RC"
