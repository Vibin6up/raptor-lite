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
#                  -> synced (any time): the time is recorded against the
#                     PLAN §2.3 target (< 15 s wall, new wallet @ 50 Mbit),
#                     not enforced (the owner, 11-07; revisit at end of v1).
#   3. checkpoints per-checkpoint `getblockhash` cross-check of
#                  crates/rl-spv/checkpoints_mainnet.json against the local
#                  Core node (P2-A5-2's cross-check, codified).
#   4. sml         sml_probe exits 0: the smartnode list resolves at
#                  tip − 8 and both coinbase roots (smartnode Merkle root +
#                  quorum commitment-set root) verify (PLAN §5.6). Two
#                  sub-runs (P6-W5a, Fable P5 028 item 2): (A) the full
#                  list onto an empty state (the original check, kept);
#                  (B) the incremental restart path a wallet takes after
#                  being closed for a while — the committed snapshot
#                  fixture (test-vectors/sml/snapshot-<height>.bin, a few
#                  hundred kB at a fixed height some weeks back) gets one
#                  incremental diff to height − 50 (both roots checked),
#                  then 50 per-block diffs to height = tip − 8 (each
#                  verified against its header). The
#                  section FAILs on a missing/duplicated fixture, a
#                  fixture not below the target, or broken walk
#                  arithmetic (walked == height − walk_start, ≥ 1).
#   5. chainlock   cl_probe: the network's best ChainLock verifies against
#                  its historical quorum pool and is reported NOT live — the
#                  steady state since the last CL. A verified AND live CL is
#                  a PASS with a "notable change" note, not a failure
#                  (PLAN §9.4).
#   5b. is        InstantSend liveness (P4-A7, A6-R note): beside the
#                  ChainLock check, using the same local Core node as a
#                  read-only oracle (no cl_probe). Reports LIVE only when
#                  spork 2 (SPORK_2_INSTANTSEND_ENABLED) is active AND a
#                  verified isdlock is in the mempool (getmempoolinfo
#                  .instantsendlocks > 0). IS locks are transient, so "not
#                  live" is the steady state; a live reading is a notable
#                  change, never a FAIL (the same class as a live ChainLock).
#   6. watch       scan_probe --watch test-vectors/mainnet/watch.json over
#                  full history (--from 1, the first mined block — the probe
#                  rejects --from 0): the delivered history and balance equal
#                  ElectrumX's for every corpus address (electrum_match).
#                  Wall time is always recorded against the PLAN §2.3
#                  10-minute full-history target, never enforced (soft
#                  target: the owner, 11-16, PLAN §2.3 — the miss is a finding
#                  to record, revisited once v1 runs fully). If
#                  ~/.config/raptor-lite-tests/mainnet.env (written by
#                  P3-B5-1's mainnet-spend) holds the test wallet's xpub, a
#                  birthday restore of it runs too — from RL_TEST_BIRTH
#                  (the node height at wallet creation, P3-G-F3; a missing
#                  birthday falls back to the 1-year-old row) — its
#                  < 60 s target is recorded, never enforced (soft target:
#                  The owner, 11-16).
#   7. bloom       records the bloom privacy stats of the section-6 scan
#                  (no threshold — record only).
#   8. fast_restore  PLAN §5.11 oracle mode, timed (P4-A1-4): for the test
#                  wallet's xpub (when P3-B5-1's env file names one), run
#                  `rl-cli restore --fast` (watch-only, the verified-Electrum
#                  fast path from P4-A1-3) on a fresh temp dir, full history
#                  (scan_from 1). Its balance and history must equal the
#                  section-6 P2P scan of the same xpub in the same run (the
#                  birthday restore's report). Each restore is timed; the
#                  PLAN §2.3 < 30 s target is recorded, never enforced (soft
#                  target: the owner, 11-16, as for the P2P full-history
#                  target). Disagreement is a
#                  FAIL (PLAN §5.11 oracle mode): both views are printed.
#                  The watch-set (corpus) addresses cannot be restored
#                  watch-only in v0: rl-cli restore has no bare-address
#                  source (WIF/words/xpub/dump file; dump `script=1` lines
#                  are parsed then dropped — v0 has no P2SH — and the corpus
#                  addresses are native P2PKH). That is a recorded note
#                  inside the section, never a section-level outcome.
#   9. p2p_restore Fable 028 item 3 (P5-FX-016c): the product-path restore
#                  a user runs, checked against Electrum — `rl-cli restore
#                  --xpub` (the suite's test-wallet xpub from P3-B5-1's env
#                  file, read but never printed; NO --fast) with --birthday
#                  set to a month before the wallet's first payment (so the
#                  store must extend below the newest checkpoint), into a
#                  fresh data dir, then `rl-cli sync` until synced. Asserts:
#                  the restored history's txid set equals the section-8
#                  fast_restore set (both difference sets printed),
#                  uncovered_below is unset in the final sync object, and no
#                  scan started below the stored headers (finding 016, gated
#                  by P5-FX-016b; since P6-X34 rl-spv refuses such a start
#                  — "scan start S is below the stored headers (base B):
#                  history below B is not scanned yet" — instead of
#                  clamping it; the coverage gate's own hold line, the same
#                  words plus "the store is being extended down first", is
#                  counted, not a failure). The restore and the sync run
#                  with RL_SCAN_TRACE unset (P6-X58). The wall time is
#                  recorded only; correctness is enforced.
#   11. new_wallet  the product path nobody measured (P6-A2p): `rl-cli
#                  create` + `rl-cli sync` in a fresh data dir (a brand-new
#                  wallet). The `sync` section is the sync_probe (headers
#                  only, no wallet, no scan — its 13.7 s is what the PLAN
#                  §2.3 row recorded); this section is what a user runs.
#                  Wall time is recorded against the PLAN §2.3 15 s target,
#                  never enforced (same as sync, the owner, 11-07), plus the
#                  blocks scanned (the wallet scans one batch, birthday
#                  height -> tip, P6-A2n) and the live peers. Every sync
#                  stderr line is timestamped EXTERNALLY (a background
#                  reader loop adds monotonic seconds from sync start; no
#                  product change — the phase lines are the driver's
#                  unconditional stderr, and RL_SCAN_TRACE is the existing
#                  P3-A4-11 env knob for the per-batch scan lines) and the
#                  non-TRACE lines are printed: the phase table, where the
#                  wall went (handshakes, header batches, tip-window gates,
#                  audit slices, SML/sporks/clsig, the scan, mempool settle,
#                  second pass, exit).
#
# Flags: --nightly (or NIGHTLY=1) is still parsed and accepted; since the
# timing targets became soft (recorded, never enforced — the owner, 11-16), it
# no longer changes pass or fail (it used to enforce the 10-minute
# full-history and 30-second fast-restore budgets). --selftest first
# checks that BIRTH_GAP
# still equals rl-wallet's DEFAULT_GAP (read straight from gap.rs; P4-G-F13),
# then runs the fast_restore, p2p_restore, asset_resolve and sml sections
# against stub rl-cli/sml_probe (python3, no network) and exits; --dry-run prints
# the plan and exits 0 (no builds, no network); --only NAME runs just the
# named section plus its
# prerequisites (bloom needs the section-6 scan report and fast_restore needs
# the section-6 birthday P2P reference, so
# --only fast_restore / --only bloom run watch first; p2p_restore needs the
# section-8 set, which needs the same birthday reference, so --only
# p2p_restore runs watch + fast_restore first; under --only fast_restore or
# --only p2p_restore the watch section skips the full-history corpus walk and
# runs its birthday sub-run alone).
#
# Thresholds are PLAN constants, NOT worker-tunable (P2-A5-3): the recorded
# A5-2 acceptance numbers (newest->tip synced at 23.8 s, tip 1,462,026,
# 165,266 bytes, single-threaded tip-window gate) are the assertion baseline
# for the correctness checks. Every TIMING target is a soft target (PLAN
# §2.3, the owner, 11-16): wall time is recorded against the target
# (over_budget, budget_enforced:false), never a FAIL; a missed target is a
# finding to record and revisit once v1 runs fully, not a threshold to tune.
# Correctness checks and hang guards (a run that never finishes) still FAIL.
# P2-A4-F parallelized the tip-window PoW gate (ADR-0002), after which cold
# runs measure ~8 s.
#
# SKIP policy: a section may SKIP only when a prerequisite resource the host
# lacks makes it impossible (documented per section below); every other
# outcome is PASS or FAIL, and any FAIL makes the suite exit non-zero.
#   - checkpoints: needs a local Core mainnet node (RPC cookie + node synced
#     at least to the table's newest checkpoint). Absent -> documented SKIP.
#   - chainlock:   needs the same local Core node as cl_probe's read-only
#     oracle (best ChainLock + guard headers). Absent -> documented SKIP,
#     the same precondition class as checkpoints.
#   - is:          needs the same local Core node (read-only oracle). Absent
#     or unreachable -> documented SKIP, the same precondition class as
#     chainlock. A live IS reading is a PASS (a notable change), never a FAIL.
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
#   - p2p_restore: env-dependent, not host-dependent (the same precondition
#     class as fast_restore's xpub sub-check): it runs only when P3-B5-1's
#     env file exists, holds the xpub, AND the section-8 fast_restore set
#     exists from this run; a missing prerequisite is a recorded note inside
#     the section, never a section-level SKIP.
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
#                   forwards no arguments): still parsed and accepted; since
#                   the timing targets became soft (recorded, never
#                   enforced — the owner, 11-16), it no longer changes pass or
#                   fail (it used to enforce the watch section's 10-minute
#                   full-history budget, PLAN §2.3).
#      RL_TEST_ENV_FILE  override the test-wallet env file location (default
#                   ~/.config/raptor-lite-tests/mainnet.env); --selftest
#                   points it at a fixture.

set -u

SUITE="mainnet-ro"

fail_top() {
    printf '%s: FAIL — %s\n' "$SUITE" "$1" >&2
    exit 1
}

# --nightly (or NIGHTLY=1): still parsed and accepted; since the timing
# targets became soft (recorded, never enforced — the owner, 11-16), it no
# longer changes pass or fail (it used to enforce the watch section's
# 10-minute full-history budget AND the fast_restore section's 30-second
# budget). The xtask suite hook forwards no arguments, so the env form is
# how a nightly profile would set it; a direct `sh tools/suites/mainnet-ro.sh
# --nightly` works too. --selftest / --dry-run / --only NAME are direct
# invocations only (see the Flags note up top).
NIGHTLY="${NIGHTLY:-0}"
SELFTEST=0
DRYRUN=0
ONLY=""
while [ $# -gt 0 ]; do
    case "$1" in
        --nightly) NIGHTLY=1 ;;
        --selftest) SELFTEST=1 ;;
        --dry-run) DRYRUN=1 ;;
        --only)
            [ $# -ge 2 ] || fail_top "--only needs a section name"
            ONLY=$2
            shift
            ;;
        *) fail_top "unknown argument '$1' (--nightly, --selftest, --dry-run, --only NAME)" ;;
    esac
    shift
done
case "$ONLY" in
    '' | p2p | sync | checkpoints | sml | chainlock | is | watch | bloom | fast_restore | p2p_restore | asset_resolve | new_wallet) : ;;
    *) fail_top "--only '$ONLY' is not a section (p2p, sync, checkpoints, sml, chainlock, is, watch, bloom, fast_restore, p2p_restore, asset_resolve, new_wallet)" ;;
esac

# --only fast_restore and --only p2p_restore need only the section-6
# birthday P2P reference (birth.out), not the ~40-min full-history corpus
# walk — the watch section then runs its birthday sub-run alone
# (WATCH_CORPUS=0; p2p_restore's reference is the section-8 set, which the
# birthday reference feeds). The full suite and --only watch / --only
# bloom keep the walk.
WATCH_CORPUS=1
[ "$ONLY" = fast_restore ] && WATCH_CORPUS=0
[ "$ONLY" = p2p_restore ] && WATCH_CORPUS=0

PORT=10226

# --- PLAN constants (assertions) -------------------------------------------
P2P_MIN=3            # >= 3 handshakes (PLAN §11 P2-A1)
P2P_GROUPS=2         # >= 2 distinct /16 prefixes (PLAN §3.14, §5.13)
P2P_BUDGET_MS=30000  # within 30 s (PLAN §11 P2-A1)
SYNC_BUDGET_MS=15000 # PLAN §2.3 target (new wallet @ 50 Mbit): recorded,
                      # not enforced (the owner, 11-07); revisit at end of v1
SYNC_DEADLINE_MS=200000  # probe-internal worst-case bound (JSON still emitted)
SYNC_TIMEOUT_S=240   # outer hang guard, above the internal deadline
SML_TIMEOUT_S=600    # sml_probe outer hang guard (internal header deadline 300 s)
CL_TIMEOUT_S=420     # cl_probe outer hang guard (P2P clsig + SML jump diff)
FR_TIMEOUT_S=180     # fast_restore outer hang guard, not a budget (the owner, 11-07):
                     # gate attempt 8 hit the old 90 s guard at 93.5 s — the restore
                     # misses 30 s by design today (PLAN §2.3 note). 180 s catches
                     # a real hang only; the 30 s target stays, recorded (soft).
PR_RESTORE_TIMEOUT_S=120  # p2p_restore restore hang guard (store-only: no network)
PR_SYNC_TIMEOUT_S=5400    # p2p_restore sync runaway cutoff (not a budget): the
                          # birthday restore scans from below the newest checkpoint
                          # (full-history-class bloom work); 90 min kills only a true
                          # hang. The wall time is recorded, never enforced (Fable
                          # 028 item 3, P5-FX-016c).
ASR_ASSET_ID=5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352  # the suite asset (P4F-5)
ASR_ASSET_NAME=RAPTOR_LITE
ASR_ASSET_DECIMALS=8
ASR_ASSET_HEIGHT=1464619   # the NewAsset height (rung 2 proves against the held header there)
ASR_SYNC_TIMEOUT_S=1800    # asset_resolve sync hang guard: a fresh wallet starts at the
                           # newest checkpoint (~8 k blocks from the tip), so a full steady
                           # state lands well inside; the guard only kills a true hang.
                           # The headers stay on disk either way — resolve is the oracle.
ASR_RESOLVE_TIMEOUT_S=300  # asset resolve hang guard (one Electrum rung, seconds)
# P6-A2l: where a non-zero-exit asset_resolve sync keeps sync.out/sync.err —
# OUTSIDE $WORK, which the EXIT trap rm -rf's (P5-G: a fresh-wallet sync hit
# the 1800 s hang guard and the deleted sync.err left the cause unknown).
# Per-run UTC-timestamped subdir; the section prints the exact dir. The env
# default exists only so --selftest can redirect it (like FAST_BUDGET_MS).
ASR_LOG_KEEP="${ASR_LOG_KEEP:-$HOME/.cache/raptor-lite/mainnet-ro/asset-resolve}"
NW_SYNC_TIMEOUT_S=1800     # new_wallet sync hang guard: same class as ASR's —
                           # a fresh wallet starts at the newest checkpoint, so a
                           # full steady state lands well inside; the guard only
                           # kills a true hang. The wall is recorded, never
                           # enforced (P6-A2p).
NW_BUDGET_MS="${NW_BUDGET_MS:-$SYNC_BUDGET_MS}"  # PLAN §2.3 15 s target,
                                           # recorded not enforced (same as
                                           # sync, the owner, 11-07). The env
                                           # override exists only so --selftest
                                           # can shrink it (the FAST_BUDGET_MS
                                           # precedent); real runs and the xtask
                                           # hook never set NW_BUDGET_MS.
WATCH_FROM=1         # full history: the first mined block (the probe rejects --from 0)
WATCH_TIMEOUT_S=10800 # per-attempt outer hang guard for the full-history scan.
                      # PLAN §2.3 targets <10 min; at ~90 blocks/s that is hours
                      # for 1.4M blocks, so we need the true rate. 3 h is the
                      # runaway cutoff, not a target. (Operator 2026-11-01.)
WATCH_ATTEMPTS=1     # one attempt (the probe itself retries x1 -> x2); more
                     # attempts only if ElectrumX is down (operator 2026-11-01)
WATCH_BUDGET_MS=600000  # PLAN §2.3: full-history restore < 10 min (soft target:
                        # recorded, never enforced — the owner, 11-16)
FAST_BUDGET_MS="${FAST_BUDGET_MS:-30000}"  # PLAN §2.3: full-history restore,
                                           # Electrum on < 30 s (soft target:
                                           # recorded, never enforced — the owner
                                           # 11-16). The env default exists only
                                           # so --selftest can shrink it; real
                                           # runs (and the xtask hook) never set
                                           # FAST_BUDGET_MS.
BIRTH_BUDGET_MS=60000   # PLAN §2.3: birthday restore < 60 s (soft target:
                        # recorded, never enforced — the owner, 11-16)
BIRTH_GAP=50           # xpub derivation gap for the birthday restore. MUST equal
                      # rl-wallet's DEFAULT_GAP (crates/rl-wallet/src/keys/gap.rs;
                      # spec 13): fast_restore compares rl-cli's restore (which uses
                      # DEFAULT_GAP) against this scan, so a gap mismatch changes how
                      # far each side derives past the last used address and the
                      # history row counts diverge even though both runs are correct
                      # (P4-G-F13: gap 20 -> 33 rows vs the wallet's 34). The --selftest
                      # gap-drift check fails loudly if the two ever diverge again.
ELECTRUM_X1="x1.raptoreum.com:50001"  # scan_probe's default oracle
ELECTRUM_X2="x2.raptoreum.com:50001"  # scan_probe's fallback oracle
TEST_ENV="${RL_TEST_ENV_FILE:-$HOME/.config/raptor-lite-tests/mainnet.env}"  # P3-B5-1 (chmod 600)

SEEDS_JSON=crates/rl-p2p/seeds/mainnet.json
CKPT_JSON=crates/rl-spv/checkpoints_mainnet.json
# The committed SML snapshot fixtures for the sml section's incremental
# sub-run (P6-W5a). The env default exists only so --selftest can
# redirect it (like FAST_BUDGET_MS).
SML_FIXTURE_DIR="${SML_FIXTURE_DIR:-test-vectors/sml}"
# The cargo build dir (target/ by default): an exported CARGO_TARGET_DIR wins,
# otherwise ask cargo itself (P6-E0: per-GPU build dirs). The BIN_* paths
# below are built from it.
TARGET_DIR=${CARGO_TARGET_DIR:-$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)}
BIN_P2P=$TARGET_DIR/debug/p2p_probe
BIN_SYNC=$TARGET_DIR/debug/sync_probe
BIN_SML=$TARGET_DIR/debug/sml_probe
BIN_CL=$TARGET_DIR/debug/cl_probe
BIN_SCAN=$TARGET_DIR/release/scan_probe   # watch/bloom run RELEASE (PLAN §2.3 budget
                                         # is meaningless on a debug binary)
BIN_RLCLI=$TARGET_DIR/debug/rl-cli        # asset_resolve runs the debug CLI (the
                                         # section is untimed; P4F-5)
BIN_RLCLI_RELEASE=$TARGET_DIR/release/rl-cli  # fast_restore/p2p_restore time the
                                             # release CLI (PLAN §2.3: users run
                                             # release builds — a debug restore
                                             # cannot answer the budget; P5-FX-016g)

RPC_URL="${RL_RPC_URL:-http://127.0.0.1:18776}"
RPC_COOKIE="${RL_RPC_COOKIE:-$HOME/.cache/raptor-lite/p0-04-node/.cookie}"
RPC_URL=${RPC_URL%/}   # the node answers JSON-RPC on the root path only

# --- dry-run: print the plan, build nothing, touch no network ---------------

if [ "$DRYRUN" = 1 ]; then
    printf '%s: dry-run — the plan (nothing built, nothing run, no network):\n' "$SUITE"
    printf '  1. p2p         %s --seeds %s --min %s --timeout-ms %s\n' \
        "$BIN_P2P" "$SEEDS_JSON" "$P2P_MIN" "$P2P_BUDGET_MS"
    printf '  2. sync        %s --seeds %s --checkpoint newest (fresh temp dir; PLAN §2.3 target %s ms, recorded not enforced)\n' \
        "$BIN_SYNC" "$SEEDS_JSON" "$SYNC_BUDGET_MS"
    printf '  3. checkpoints %s cross-checked against the local Core node at %s\n' \
        "$CKPT_JSON" "$RPC_URL"
    printf '  4. sml         %s --seeds %s (full list onto an empty state) + --from-snapshot %s/snapshot-<height>.bin (incremental diff + 50-block walk; P6-W5a)\n' \
        "$BIN_SML" "$SEEDS_JSON" "$SML_FIXTURE_DIR"
    printf '  5. chainlock   %s --chain mainnet --oracle %s\n' "$BIN_CL" "${RPC_URL#http://}"
    printf '  5b. is        getmempoolinfo + spork active against the local Core node at %s (read-only; live = notable change, not a FAIL)\n' "$RPC_URL"
    printf '  6. watch       %s --watch test-vectors/mainnet/watch.json --from %s (target %s ms, recorded not enforced)\n' \
        "$BIN_SCAN" "$WATCH_FROM" "$WATCH_BUDGET_MS"
    printf '  7. bloom       reads the section-6 report (record only)\n'
    printf '  8. fast_restore %s restore --fast --xpub <test wallet xpub from %s> --data-dir <fresh temp dir> (target %s ms, recorded not enforced); balance+history must equal the section-6 P2P scan\n' \
        "$BIN_RLCLI_RELEASE" "$TEST_ENV" "$FAST_BUDGET_MS"
    printf '  9. p2p_restore  %s restore --xpub <test wallet xpub from %s> --birthday <a month before the first payment> --data-dir <fresh temp dir> (no --fast) + %s sync until steady; the txid set must equal the fast_restore section set (time recorded only)\n' \
        "$BIN_RLCLI_RELEASE" "$TEST_ENV" "$BIN_RLCLI_RELEASE"
    printf '  11. new_wallet  %s create + %s sync in a fresh temp dir (the product path; PLAN §2.3 target %s ms, recorded not enforced; every stderr line timestamped externally)\n' \
        "$BIN_RLCLI_RELEASE" "$BIN_RLCLI_RELEASE" "$NW_BUDGET_MS"
    printf '%s: dry-run — done\n' "$SUITE"
    exit 0
fi

# --- helpers ----------------------------------------------------------------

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
# One debug build covers p2p/sync/sml/cl + rl-cli (asset_resolve runs the
# debug CLI — the section is untimed); scan_probe AND rl-cli are built
# RELEASE because watch/fast_restore/p2p_restore measure the PLAN §2.3
# budgets, which a debug binary cannot answer (users run release builds;
# P5-FX-016g). --selftest uses a stub rl-cli and builds nothing.

if [ "$SELFTEST" != 1 ]; then
    printf '%s: building p2p_probe, sync_probe, sml_probe, cl_probe, rl-cli (cargo build) + scan_probe, rl-cli (release)\n' "$SUITE"
    if ! cargo build -p rl-p2p -p rl-spv -p rl-cli; then
        fail_top "probe build failed (cargo build -p rl-p2p -p rl-spv -p rl-cli)"
    fi
    if ! cargo build --release -p rl-spv --bin scan_probe; then
        fail_top "release scan_probe build failed (cargo build --release -p rl-spv --bin scan_probe)"
    fi
    if ! cargo build --release -p rl-cli; then
        fail_top "release rl-cli build failed (cargo build --release -p rl-cli)"
    fi
    [ -x "$BIN_P2P" ] || fail_top "$BIN_P2P missing after build"
    [ -x "$BIN_SYNC" ] || fail_top "$BIN_SYNC missing after build"
    [ -x "$BIN_SML" ] || fail_top "$BIN_SML missing after build"
    [ -x "$BIN_CL" ] || fail_top "$BIN_CL missing after build"
    [ -x "$BIN_SCAN" ] || fail_top "$BIN_SCAN missing after build"
    [ -x "$BIN_RLCLI" ] || fail_top "$BIN_RLCLI missing after build"
    [ -x "$BIN_RLCLI_RELEASE" ] || fail_top "$BIN_RLCLI_RELEASE missing after build"
fi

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

    if [ "$SYNC_F" = "true" ]; then
        # PLAN §2.3 target is recorded, not enforced (the owner, 11-07; revisit
        # at the end of v1): synced=true is a PASS at any time.
        if [ -n "$SYNC_TIME" ] && [ "$SYNC_TIME" -ge "$SYNC_BUDGET_MS" ]; then
            TARGET_STATE=over
            OVER_BUDGET=true
        else
            TARGET_STATE=met
            OVER_BUDGET=false
        fi
        printf '%s: sync: PASS — synced=true, tip %s, %s ms (PLAN §2.3 target %s ms: %s; recorded, not enforced), %s bytes, %s tip peer(s) on %s /16(s)\n' \
            "$SUITE" "$SYNC_TIP" "$SYNC_TIME" "$SYNC_BUDGET_MS" "$TARGET_STATE" "$SYNC_BYTES" "$SYNC_PEERS" "$SYNC_GROUPS"
        if [ "$OVER_BUDGET" = "true" ]; then
            # Over the target: show where the time went (the probe's pass lines).
            grep '^sync_probe: pass' "$WORK/sync.err" | sed 's/^/  /'
        fi
        section_summary "sync" "PASS" \
            "\"synced\":true,\"tip\":$SYNC_TIP,\"time_ms\":$SYNC_TIME,\"budget_ms\":$SYNC_BUDGET_MS,\"over_budget\":$OVER_BUDGET,\"budget_enforced\":false,\"bytes\":$SYNC_BYTES,\"tip_peers\":$SYNC_PEERS,\"sixteen_groups\":$SYNC_GROUPS"
        return 0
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
# Two sub-runs (P6-W5a, Fable P5 028 item 2): A = the full list onto an
# empty state (the original check, kept); B = the incremental restart path
# a wallet takes after being closed for a while — the committed snapshot
# fixture (test-vectors/sml/snapshot-<height>.bin) gets one incremental
# diff to height − 50 (both coinbase roots verified), then 50 per-block
# diffs to height = tip − 8 (each verified against its header).

section_sml() {
    # --- sub-run A: full list (P3-A6, kept) --------------------------------
    printf '%s: sml: sub-run A (full list): sml_probe --seeds <committed> --dir <fresh> (internal header deadline 300 s)\n' "$SUITE"
    SML_DIR=$(mktemp -d "${WORK}/sml.XXXXXX")
    SML_OUT=$(timeout "$SML_TIMEOUT_S" "$BIN_SML" \
        --seeds "$WORK/seeds.txt" --dir "$SML_DIR" 2> "$WORK/sml-full.err")
    SML_ST=$?
    SML_JSON=""
    # sml_probe's stdout is exactly one (multi-line, pretty) JSON object —
    # every log line goes to stderr — so validate the whole capture.
    if [ -n "$SML_OUT" ] && printf '%s\n' "$SML_OUT" | jq -e . >/dev/null 2>&1; then
        SML_JSON="$SML_OUT"
    fi

    if [ "$SML_ST" -eq 124 ]; then
        printf '%s: sml: FAIL — full-list sub-run: outer timeout (%s s), no JSON\n' "$SUITE" "$SML_TIMEOUT_S" >&2
        section_summary "sml" "FAIL" "\"subrun\":\"full-list\",\"reason\":\"outer timeout ${SML_TIMEOUT_S}s, no JSON\""
        return 1
    fi
    if [ -z "$SML_JSON" ]; then
        printf '%s: sml: FAIL — full-list sub-run: exit %s, no valid JSON\n' "$SUITE" "$SML_ST" >&2
        sed 's/^/  /' "$WORK/sml-full.err" | awk 'NR <= 20' >&2
        section_summary "sml" "FAIL" "\"subrun\":\"full-list\",\"reason\":\"exit ${SML_ST}, no JSON\""
        return 1
    fi

    S_MN_OK=$(jget '.mn_root_ok // empty' "$SML_JSON")
    S_Q_OK=$(jget '.quorum_root_ok // empty' "$SML_JSON")
    S_H=$(jget '.height // empty' "$SML_JSON")
    S_MS=$(jget '.ms // empty' "$SML_JSON")
    S_QBY=$(jget '([.quorums_by_type // {} | to_entries[].value] | add) // 0' "$SML_JSON")
    [ -n "$S_QBY" ] || S_QBY=0

    if [ "$S_MN_OK" != "true" ] || [ "$S_Q_OK" != "true" ]; then
        # A probe that fails its root check exits non-zero after printing
        # the JSON — the JSON is authoritative here.
        printf '%s: sml: FAIL — full-list sub-run: roots not both verified (mn_root_ok=%s quorum_root_ok=%s) at height %s\n' \
            "$SUITE" "${S_MN_OK:-?}" "${S_Q_OK:-?}" "${S_H:-?}" >&2
        section_summary "sml" "FAIL" \
            "\"subrun\":\"full-list\",\"mn_root_ok\":${S_MN_OK:-false},\"quorum_root_ok\":${S_Q_OK:-false}${S_H:+,\"height\":$S_H}"
        return 1
    fi
    if [ "$SML_ST" -ne 0 ]; then
        printf '%s: sml: FAIL — full-list sub-run: exit %s though both roots verify\n' "$SUITE" "$SML_ST" >&2
        section_summary "sml" "FAIL" "\"subrun\":\"full-list\",\"reason\":\"exit ${SML_ST} despite roots verified\""
        return 1
    fi
    printf '%s: sml: full list at height %s: both coinbase roots verify (mn_root_ok, quorum_root_ok), %s quorum(s), %s ms\n' \
        "$SUITE" "$S_H" "$S_QBY" "$S_MS"

    # --- sub-run B: incremental walk from the committed snapshot (P6-W5a) --
    SML_SNAP=$(find "$SML_FIXTURE_DIR" -maxdepth 1 -name 'snapshot-*.bin' 2>/dev/null | sort)
    SML_SNAP_N=$(printf '%s\n' "$SML_SNAP" | grep -c .)
    if [ "$SML_SNAP_N" -ne 1 ]; then
        printf '%s: sml: FAIL — snapshot sub-run: expected exactly one fixture in %s, found %s\n' \
            "$SUITE" "$SML_FIXTURE_DIR" "$SML_SNAP_N" >&2
        section_summary "sml" "FAIL" "\"subrun\":\"snapshot\",\"reason\":\"fixture count $SML_SNAP_N in $SML_FIXTURE_DIR\""
        return 1
    fi
    printf '%s: sml: sub-run B (incremental): sml_probe --from-snapshot %s --dir <fresh>\n' "$SUITE" "$SML_SNAP"
    SML2_DIR=$(mktemp -d "${WORK}/sml-snap.XXXXXX")
    SML2_OUT=$(timeout "$SML_TIMEOUT_S" "$BIN_SML" \
        --seeds "$WORK/seeds.txt" --dir "$SML2_DIR" --from-snapshot "$SML_SNAP" 2> "$WORK/sml-snap.err")
    SML2_ST=$?
    SML2_JSON=""
    if [ -n "$SML2_OUT" ] && printf '%s\n' "$SML2_OUT" | jq -e . >/dev/null 2>&1; then
        SML2_JSON="$SML2_OUT"
    fi

    if [ "$SML2_ST" -eq 124 ]; then
        printf '%s: sml: FAIL — snapshot sub-run: outer timeout (%s s), no JSON\n' "$SUITE" "$SML_TIMEOUT_S" >&2
        section_summary "sml" "FAIL" "\"subrun\":\"snapshot\",\"reason\":\"outer timeout ${SML_TIMEOUT_S}s, no JSON\""
        return 1
    fi
    if [ -z "$SML2_JSON" ]; then
        printf '%s: sml: FAIL — snapshot sub-run: exit %s, no valid JSON\n' "$SUITE" "$SML2_ST" >&2
        sed 's/^/  /' "$WORK/sml-snap.err" | awk 'NR <= 20' >&2
        section_summary "sml" "FAIL" "\"subrun\":\"snapshot\",\"reason\":\"exit ${SML2_ST}, no JSON\""
        return 1
    fi

    X_H=$(jget '.height // empty' "$SML2_JSON")
    X_SNAP_H=$(jget '.snapshot_height // empty' "$SML2_JSON")
    X_W=$(jget '.walk_start // empty' "$SML2_JSON")
    X_WALKED=$(jget '.walked // empty' "$SML2_JSON")
    X_MN=$(jget '.mn_root_ok // empty' "$SML2_JSON")
    X_Q=$(jget '.quorum_root_ok // empty' "$SML2_JSON")
    X_MS=$(jget '.ms // empty' "$SML2_JSON")
    # Numeric fields must be integers before any arithmetic test below.
    for f in "X_H:$X_H" "X_SNAP_H:$X_SNAP_H" "X_W:$X_W" "X_WALKED:$X_WALKED"; do
        case "${f#*:}" in
            '' | *[!0-9]*)
                printf '%s: sml: FAIL — snapshot sub-run: non-integer field %s=%s\n' "$SUITE" "${f%%:*}" "${f#*:}" >&2
                section_summary "sml" "FAIL" "\"subrun\":\"snapshot\",\"reason\":\"non-integer field ${f%%:*}\""
                return 1
                ;;
        esac
    done

    if [ "$X_MN" != "true" ] || [ "$X_Q" != "true" ]; then
        printf '%s: sml: FAIL — snapshot sub-run: roots not both verified (mn_root_ok=%s quorum_root_ok=%s)\n' \
            "$SUITE" "${X_MN:-?}" "${X_Q:-?}" >&2
        section_summary "sml" "FAIL" \
            "\"subrun\":\"snapshot\",\"mn_root_ok\":${X_MN:-false},\"quorum_root_ok\":${X_Q:-false},${X_H:+\"height\":$X_H}"
        return 1
    fi

    if [ "$X_SNAP_H" -ge "$X_H" ]; then
        printf '%s: sml: FAIL — snapshot sub-run: fixture at %s is not below target %s (chain stalled? fixture stale?)\n' \
            "$SUITE" "$X_SNAP_H" "$X_H" >&2
        section_summary "sml" "FAIL" \
            "\"subrun\":\"snapshot\",\"reason\":\"fixture not below target\",\"snapshot_height\":$X_SNAP_H,\"height\":$X_H"
        return 1
    fi

    if [ "$X_WALKED" -lt 1 ] || [ "$X_WALKED" != $((X_H - X_W)) ]; then
        printf '%s: sml: FAIL — snapshot sub-run: walk arithmetic (height=%s walk_start=%s walked=%s; walked must be >= 1 and == height - walk_start)\n' \
            "$SUITE" "$X_H" "$X_W" "$X_WALKED" >&2
        section_summary "sml" "FAIL" \
            "\"subrun\":\"snapshot\",\"reason\":\"walk arithmetic\",\"height\":$X_H,\"walk_start\":$X_W,\"walked\":$X_WALKED"
        return 1
    fi
    if [ "$SML2_ST" -ne 0 ]; then
        printf '%s: sml: FAIL — snapshot sub-run: exit %s though the walk verified\n' "$SUITE" "$SML2_ST" >&2
        section_summary "sml" "FAIL" "\"subrun\":\"snapshot\",\"reason\":\"exit ${SML2_ST} despite verified walk\""
        return 1
    fi

    printf '%s: sml: snapshot walk: fixture %s -> one diff to %s -> %s per-block diffs (each verified) at height %s, %s ms\n' \
        "$SUITE" "$X_SNAP_H" "$X_W" "$X_WALKED" "$X_H" "$X_MS"
    section_summary "sml" "PASS" \
        "\"height\":${S_H:-0},\"quorums_by_type_total\":$S_QBY,\"ms\":${S_MS:-0},\"snapshot_height\":$X_SNAP_H,\"walk_start\":$X_W,\"walked\":$X_WALKED"
    return 0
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

# --- section 5b: instantsend (P4-A7: IS liveness, A6-R note) -----------------
# An InstantSend liveness probe beside the ChainLock one. Same local Core node
# as a read-only oracle (no cl_probe, no new binary): IS is reported LIVE only
# when spork 2 (SPORK_2_INSTANTSEND_ENABLED) is active AND the node holds at
# least one unconfirmed InstantSend lock (`getmempoolinfo .instantsendlocks >
# 0` — a verified isdlock). IS locks are transient, so the steady state is
# "not live"; a live reading is a notable change to surface, never a FAIL
# (PLAN §9.4, the same class as a verified-and-live ChainLock in 5.).
section_is() {
    printf '%s: is: getmempoolinfo + spork active via %s (local Core node, read-only)\n' \
        "$SUITE" "${RPC_URL#http://}"

    # Prerequisite: a local Core node to query (same class as chainlock).
    if [ ! -f "$RPC_COOKIE" ]; then
        printf '%s: is: SKIP — no RPC cookie at %s (local Core node prerequisite, same class as chainlock)\n' \
            "$SUITE" "$RPC_COOKIE"
        section_summary "is" "SKIP" "\"reason\":\"no local Core node (cookie absent)\""
        return 0
    fi
    RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")
    NODE_TIP=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
    case "$NODE_TIP" in
        ''|*[!0-9]*)
            printf '%s: is: SKIP — local Core node at %s unreachable (read-only oracle prerequisite)\n' \
                "$SUITE" "$RPC_URL"
            section_summary "is" "SKIP" "\"reason\":\"local Core node unreachable\""
            return 0
            ;;
    esac

    SPORK_ACTIVE=$(rpc_call spork '["active"]' | jq -r '.result.SPORK_2_INSTANTSEND_ENABLED' 2>/dev/null)
    ISLOCKS=$(rpc_call getmempoolinfo '[]' | jq -r '.result.instantsendlocks' 2>/dev/null)
    case "$SPORK_ACTIVE" in
        true) SPORK_JSON=true ;;
        *) SPORK_JSON=false ;;
    esac
    case "$ISLOCKS" in
        ''|null|*[!0-9]*) ISLOCKS=0 ;;
    esac

    if [ "$SPORK_JSON" = "true" ] && [ "$ISLOCKS" -ge 1 ]; then
        printf '%s: is: PASS — InstantSend is LIVE (spork 2 active, %s verified isdlock(s) in mempool, node tip %s) — notable change\n' \
            "$SUITE" "$ISLOCKS" "$NODE_TIP"
        section_summary "is" "PASS" \
            "\"spork2_active\":true,\"isdlocks\":$ISLOCKS,\"live\":true,\"notable_change\":\"instant send is live\",\"tip\":$NODE_TIP"
        return 0
    fi

    printf '%s: is: PASS — InstantSend NOT live (spork 2 %s, %s verified isdlock(s) in mempool, node tip %s) — steady state\n' \
        "$SUITE" "$SPORK_JSON" "$ISLOCKS" "$NODE_TIP"
    section_summary "is" "PASS" \
        "\"spork2_active\":$SPORK_JSON,\"isdlocks\":$ISLOCKS,\"live\":false,\"tip\":$NODE_TIP"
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

# Watch-section stderr dump (P4-G-F4 decision 5): last $2 (default 40)
# lines of $1 that are NOT the scan's per-message `<- msg` traces — in a
# full-history run those traces are ~1.5M lines and drown the useful tail
# (a stalled attempt's last real signal was 10 trace lines deep). Indented.
watch_err_tail() {
    _WT_N=${2:-40}
    grep -v -- '<- msg' "$1" 2>/dev/null | tail -n "$_WT_N" | sed 's/^/  /'
}

# One KEY=VALUE from P3-B5-1's env file, $1 = ERE the key must match
# (e.g. 'XPUB'). awk-parsed — the file is never eval'd and its values are
# never printed by this suite; the xpub is public material, the password
# is only ever passed to a binary on disk.
env_val() {
    awk -F= -v re="$1" 'NF >= 2 && $1 ~ re { print $2; exit }' "$TEST_ENV" 2>/dev/null \
        | tr -d '"' | tr -d "'"
}

# Throwaway vault password for a throwaway temp-dir wallet (P6-X32): rl-core
# enforces the new-password rule on create and restore (P6-V09: 12+
# characters with upper case, lower case, a digit and a special character),
# so a bare lower-case hex string is refused. The fixed "Rl-9" prefix
# carries the four classes; the 32 random hex digits carry the entropy.
# Never printed (AGENTS rule 8); prints nothing when /dev/urandom fails, so
# the create/restore then fails closed on an empty password.
throwaway_pw() {
    _TP_HEX=$(od -An -v -N 16 -t x1 /dev/urandom | tr -d ' \n')
    [ -n "$_TP_HEX" ] && printf 'Rl-9%s' "$_TP_HEX"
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
    if [ "$WATCH_CORPUS" = 1 ]; then
    printf '%s: watch: scan_probe --watch test-vectors/mainnet/watch.json over full history (--from %s)\n' \
        "$SUITE" "$WATCH_FROM"    
    printf '%s: watch: wall time recorded; PLAN §2.3 full-history target %s ms is a soft target (recorded, never enforced)\n' \
        "$SUITE" "$WATCH_BUDGET_MS"    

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
        watch_err_tail "$WORK/scan.err" 40    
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
    # Hidden-type txs (v3 type>5) the oracle lists but a P2P filtered scan can
    # never deliver (Core drops them from every filtered block); expected missing,
    # not a mismatch (P4-A1-F1).
    W_HIDDEN=$(jq -r '.details.hidden_expected | length' "$REPORT" 2>/dev/null)

    W_RC=0    
    W_FIELDS="\"electrum_match\":${W_MATCH:-false}"    
    [ -n "$W_ADS" ] && W_FIELDS="$W_FIELDS,\"addresses\":$W_ADS"    
    [ -n "$W_BLOCKS" ] && W_FIELDS="$W_FIELDS,\"blocks_scanned\":$W_BLOCKS"    
    [ -n "$W_BAL" ] && W_FIELDS="$W_FIELDS,\"balance_sats\":$W_BAL"    
    [ -n "$W_MS" ] && W_FIELDS="$W_FIELDS,\"ms\":$W_MS"    
    # Wall time is a soft target (PLAN §2.3, the owner, 11-16): recorded as
    # over_budget / budget_enforced:false, never a FAIL (same shape as sync).
    W_OVER=false
    [ -n "$W_MS" ] && [ "$W_MS" -ge "$WATCH_BUDGET_MS" ] && W_OVER=true
    [ -n "$W_MS" ] && W_FIELDS="$W_FIELDS,\"over_budget\":$W_OVER,\"budget_enforced\":false"    
    [ -n "$W_EP" ] && W_FIELDS="$W_FIELDS,\"electrum\":\"$W_EP\""    
    [ -n "$W_HIDDEN" ] && W_FIELDS="$W_FIELDS,\"hidden_expected\":$W_HIDDEN"

    if [ "$W_MATCH" != "true" ] || [ "$W_ADS" != "$CORPUS_ADS" ]; then    
        W_RC=1    
        [ "$W_ADS" != "$CORPUS_ADS" ] && \
            printf '%s: watch: FAIL — corpus covers %s address(es) but the scan reports %s\n' \
                "$SUITE" "$CORPUS_ADS" "${W_ADS:-0}" >&2    
        printf '%s: watch: FAIL — electrum_match=%s (missing=%s extra=%s unmatched_payments=%s) — balance/history do not equal ElectrumX\n' \
            "$SUITE" "${W_MATCH:-?}" "${W_MISS:-?}" "${W_EXTRA:-?}" "${W_UNM:-?}" >&2    
    else    
        if [ "$W_OVER" = "true" ]; then    
            printf '%s: watch: PASS — %s/%s address(es) equal ElectrumX (%s), %s blocks, balance %s sats, %s ms (PLAN §2.3 target %s ms: over — recorded, not enforced)\n' \
                "$SUITE" "$W_ADS" "$CORPUS_ADS" "${W_EP:-?}" "${W_BLOCKS:-?}" "${W_BAL:-?}" "${W_MS:-?}" "$WATCH_BUDGET_MS"    
        else    
            printf '%s: watch: PASS — %s/%s address(es) equal ElectrumX (%s), %s blocks, balance %s sats, %s ms (PLAN §2.3 target %s ms: met; recorded, not enforced)\n' \
                "$SUITE" "$W_ADS" "$CORPUS_ADS" "${W_EP:-?}" "${W_BLOCKS:-?}" "${W_BAL:-?}" "${W_MS:-?}" "$WATCH_BUDGET_MS"    
        fi    
    fi    
    if [ "${W_HIDDEN:-0}" -gt 0 ]; then
        printf '%s: watch: %s hidden-type tx(s) (v3 type>5) expected missing from the P2P scan (Core drops them from every filtered block; ElectrumX catch-up / restore --fast covers them)' "$SUITE" "$W_HIDDEN"
    fi
    else
        # --only fast_restore: the fast_restore section compares against
        # the birthday P2P reference below, not the corpus scan — skip
        # the ~40-min full-history walk. The full suite and --only watch
        # / --only bloom keep it (WATCH_CORPUS stays 1 for them).
        printf '%s: watch: --only fast_restore: full-history corpus walk skipped — the fast_restore section compares against the birthday P2P reference below\n' "$SUITE"
        W_RC=0
        W_FIELDS='"corpus":"skipped (--only fast_restore)"'
    fi

    # Birthday restore of the test wallet's xpub (P3-B5-1's env file). Runs
    # only when the env exists and holds an xpub; an absent env is a recorded
    # note, not a section-level outcome. Its < 60 s target (PLAN §2.3) is
    # recorded, never enforced (soft target: the owner, 11-16).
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
                B_TIMEOUT=180   # 3x the 60 s target: hang guard (the target is soft)
                printf '%s: watch: birthday restore: scan_probe --xpub <test wallet xpub> --gap %s --from %s (target %s ms, recorded not enforced)\n' \
                    "$SUITE" "$BIRTH_GAP" "$B_FROM" "$BIRTH_BUDGET_MS"
                timeout "$B_TIMEOUT" "$BIN_SCAN" \
                    --xpub "$B_XPUB" --gap "$BIRTH_GAP" --from "$B_FROM" \
                    --seeds "$SEEDS_JSON" > "$WORK/birth.out" 2> "$WORK/birth.err"
                B_ST=$?
                if [ -s "$WORK/birth.out" ] && jq -e . "$WORK/birth.out" >/dev/null 2>&1; then
                    B_MATCH=$(jq -r '.electrum_match // empty' "$WORK/birth.out")
                    B_MS=$(jq -r '.ms // empty' "$WORK/birth.out")
                    B_ADS=$(jq -r '.addresses | length' "$WORK/birth.out")
                    if [ "$B_ST" -eq 0 ] && [ "$B_MATCH" = "true" ] && [ -n "$B_MS" ]; then
                        # Wall time is a soft target (PLAN §2.3, the owner, 11-16):
                        # recorded as over_budget / budget_enforced:false, never
                        # a FAIL (same shape as sync).
                        B_OVER=false
                        [ "$B_MS" -ge "$BIRTH_BUDGET_MS" ] && B_OVER=true
                        B_FIELDS="\"birthday\":{\"from\":$B_FROM,\"addresses\":$B_ADS,\"ms\":$B_MS,\"budget_ms\":$BIRTH_BUDGET_MS,\"over_budget\":$B_OVER,\"budget_enforced\":false}"
                        printf '%s: watch: birthday restore PASS — xpub derives %s address(es), %s ms (PLAN §2.3 target %s ms: %s; recorded, not enforced)\n' \
                            "$SUITE" "${B_ADS:-?}" "$B_MS" "$BIRTH_BUDGET_MS" "$( [ "$B_OVER" = "true" ] && printf over || printf met )"
                    else
                        B_RC=1
                        if [ "$B_ST" -eq 0 ] && [ "$B_MATCH" = "true" ]; then
                            printf '%s: watch: birthday restore FAIL — electrum_match=true but no wall time recorded (ms missing)\n' \
                                "$SUITE" >&2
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

# --- section 8: fast_restore --------------------------------------------------
# PLAN §5.11 oracle mode, timed (P4-A1-4). The xpub sub-check is the fast
# restore proper: a fresh-temp-dir `rl-cli restore --fast` (watch-only, the
# verified-Electrum fast path from P4-A1-3) of the test wallet's xpub must
# equal the section-6 P2P scan of the same xpub in the same run (the
# birthday restore's report). P4F-17 (finding 034): the oracle compares
# (1) the balance, (2) the TXID SETS — the restore's history txids vs the
# scan's delivered-minus-FP-plus-hidden set, both differences printed —
# and (3) the per-utxo spent state: every utxo row the restore persisted
# must agree with the scan's consumed-outpoint set (`utxos_consumed`).
# The derived count comparison is gone. The watch-set (corpus)
# addresses cannot be restored watch-only in v0 (rl-cli restore has no
# bare-address source; dump `script=1` lines are parsed then dropped — v0
# has no P2SH — and the corpus addresses are native P2PKH), so they are a
# recorded note, never a section-level outcome.

section_fast_restore() {
    printf '%s: fast_restore: rl-cli restore --fast (watch-only, fresh temp dir) vs the section-6 P2P scan\n' \
        "$SUITE"
    printf '%s: fast_restore: wall time recorded; PLAN §2.3 target %s ms is a soft target (recorded, never enforced)\n' \
        "$SUITE" "$FAST_BUDGET_MS"

    FR_BASE="${FR_WORK:-$WORK}"

    # P2P reference: section 6's verified report from this run (the
    # full-history corpus scan). Its absence, or a scan that did not
    # verify, means there is no trusted P2P view to compare against —
    # documented SKIP, the same precondition class as bloom. Under
    # --only fast_restore the corpus walk is skipped by design
    # (WATCH_CORPUS=0), so this precondition does not apply there —
    # the birthday report below is the reference.
    REPORT="$FR_BASE/watch-report.json"
    if [ "$WATCH_CORPUS" = 1 ]; then
        if [ ! -s "$REPORT" ]; then
            printf '%s: fast_restore: SKIP — no section-6 scan report to compare against (see the watch section)\n' "$SUITE"
            section_summary "fast_restore" "SKIP" "\"reason\":\"no section-6 scan report in this run\""
            return 0
        fi
        FR_MATCH=$(jq -r '.electrum_match // empty' "$REPORT")
        if [ "$FR_MATCH" != "true" ]; then
            printf '%s: fast_restore: SKIP — the section-6 scan did not verify (electrum_match=%s); no trusted P2P reference\n' \
                "$SUITE" "${FR_MATCH:-?}"
            section_summary "fast_restore" "SKIP" "\"reason\":\"section-6 scan not verified (electrum_match != true)\""
            return 0
        fi
    fi

    # Watch-set sub-check: recorded note (v0 limitation, see the section
    # header) — never a section-level outcome. The xpub sub-check below is
    # the oracle-mode comparison this section enforces.
    FR_FIELDS="\"watch_set\":\"v0 has no bare-address watch-only restore (dump script lines dropped; corpus is native P2PKH)\""
    printf '%s: fast_restore: watch-set addresses — recorded note: v0 rl-cli cannot restore a bare address watch-only; oracle mode is covered by the xpub sub-check\n' "$SUITE"

    if [ ! -f "$TEST_ENV" ]; then
        FR_FIELDS="$FR_FIELDS,\"xpub\":\"skipped: env file absent (written by P3-B5-1)\""
        printf '%s: fast_restore: xpub restore skipped — %s absent (written by P3-B5-1)\n' "$SUITE" "$TEST_ENV"
        section_summary "fast_restore" "PASS" "$FR_FIELDS"
        return 0
    fi
    FR_XPUB=$(env_val 'XPUB')
    if [ -z "$FR_XPUB" ]; then
        FR_FIELDS="$FR_FIELDS,\"xpub\":\"skipped: env file holds no *XPUB* key\""
        printf '%s: fast_restore: xpub restore skipped — %s holds no *XPUB* key\n' "$SUITE" "$TEST_ENV"
        section_summary "fast_restore" "PASS" "$FR_FIELDS"
        return 0
    fi

    # The xpub's P2P reference in this run: section 6's birthday restore
    # report — the section-6 P2P scan of the same xpub.
    BIRTH_OUT="$FR_BASE/birth.out"
    if [ ! -s "$BIRTH_OUT" ]; then
        FR_FIELDS="$FR_FIELDS,\"xpub\":\"skipped: no section-6 birthday P2P report in this run (the birthday sub-run produced none)\""
        printf '%s: fast_restore: xpub restore skipped — no section-6 birthday P2P report to compare against\n' "$SUITE"
        section_summary "fast_restore" "PASS" "$FR_FIELDS"
        return 0
    fi
    FR_B_MATCH=$(jq -r '.electrum_match // empty' "$BIRTH_OUT")
    if [ "$FR_B_MATCH" != "true" ]; then
        FR_FIELDS="$FR_FIELDS,\"xpub\":\"skipped: section-6 birthday scan not verified (electrum_match != true)\""
        printf '%s: fast_restore: xpub restore skipped — the section-6 birthday scan did not verify; no trusted P2P reference\n' "$SUITE"
        section_summary "fast_restore" "PASS" "$FR_FIELDS"
        return 0
    fi

    FR_REF_BAL=$(jq -r '.balance_sats // empty' "$BIRTH_OUT")
    # P4F-17 (finding 034): the oracle compares txid SETS, not a derived
    # count. The P2P reference's real txs = everything its bloom scan
    # delivered (`details.real_txs`) minus the false positives, plus the
    # hidden-type txs it structurally cannot deliver (the fast restore
    # includes them — P4-A1-F1). Both difference sets are printed on
    # disagreement.
    FR_TMP="$FR_BASE/frset.$$"
    jq -r '.details.real_txs // [] | .[]' "$BIRTH_OUT" | sort -u > "${FR_TMP}.real"
    jq -r '.details.fp_txs[]? | .txid' "$BIRTH_OUT" | sort -u > "${FR_TMP}.fp"
    jq -r '.details.hidden_expected[]? | .txid' "$BIRTH_OUT" | sort -u > "${FR_TMP}.hid"
    comm -23 "${FR_TMP}.real" "${FR_TMP}.fp" > "${FR_TMP}.rm"
    cat "${FR_TMP}.rm" "${FR_TMP}.hid" | sort -u > "${FR_TMP}.ref"
    FR_REF_FROM=$(jq -r '.details.range.from // empty' "$BIRTH_OUT")

    FR_DIR=$(mktemp -d "$FR_BASE/fast-restore.XXXXXX") || fail_top "mktemp for the fast-restore dir failed"
    # Throwaway vault password for the throwaway temp-dir wallet (random;
    # never printed — AGENTS rule 8). The real wallet's password is never
    # read or reused here.
    FR_PW=$(throwaway_pw)

    printf '%s: fast_restore: rl-cli restore --fast --xpub <test wallet xpub> (full history, fresh temp dir, hang guard %s s)\n' \
        "$SUITE" "$FR_TIMEOUT_S"
    FR_T0=$(date +%s%N)
    RL_VAULT_PASSWORD="$FR_PW" timeout "$FR_TIMEOUT_S" "$BIN_RLCLI_RELEASE" restore --fast \
        --xpub "$FR_XPUB" --data-dir "$FR_DIR" --json > "$FR_BASE/restore.out" 2> "$FR_BASE/restore.err"
    FR_ST=$?
    FR_MS=$(( ( $(date +%s%N) - FR_T0 ) / 1000000 ))

    if [ "$FR_ST" -ne 0 ] || ! jq -e . "$FR_BASE/restore.out" >/dev/null 2>&1; then
        if [ "$FR_ST" -eq 124 ]; then
            printf '%s: fast_restore: FAIL — outer timeout (%s s), no valid JSON\n' "$SUITE" "$FR_TIMEOUT_S" >&2
        else
            printf '%s: fast_restore: FAIL — hard error (exit %s), no valid JSON\n' "$SUITE" "$FR_ST" >&2
            err_tail "$FR_BASE/restore.err" 10
        fi
        section_summary "fast_restore" "FAIL" \
            "${FR_FIELDS},\"xpub\":{\"ms\":$FR_MS,\"budget_ms\":$FAST_BUDGET_MS,\"fail\":\"restore exit ${FR_ST}\"}"
        rm -f "${FR_TMP}".*
        return 1
    fi

    # Read the restored wallet back: store-only commands (no network, no
    # live side) — the balance and history the restore persisted.
    FR_BAL_JSON=$(RL_VAULT_PASSWORD="$FR_PW" "$BIN_RLCLI_RELEASE" balance --data-dir "$FR_DIR" --json 2>/dev/null)
    FR_HIST_JSON=$(RL_VAULT_PASSWORD="$FR_PW" "$BIN_RLCLI_RELEASE" history --data-dir "$FR_DIR" --json 2>/dev/null)
    if ! printf '%s' "$FR_BAL_JSON" | jq -e . >/dev/null 2>&1 || ! printf '%s' "$FR_HIST_JSON" | jq -e . >/dev/null 2>&1; then
        printf '%s: fast_restore: FAIL — balance/history readback failed (no valid JSON)\n' "$SUITE" >&2
        section_summary "fast_restore" "FAIL" \
            "${FR_FIELDS},\"xpub\":{\"ms\":$FR_MS,\"budget_ms\":$FAST_BUDGET_MS,\"fail\":\"readback failed\"}"
        rm -f "${FR_TMP}".*
        return 1
    fi

    FR_BAL=$(printf '%s' "$FR_BAL_JSON" | jq '[.confirmed_sats, .unconfirmed_sats] | add // 0')
    FR_N=$(printf '%s' "$FR_HIST_JSON" | jq '.transactions | length')
    FR_MIN=$(printf '%s' "$FR_HIST_JSON" | jq '[.transactions[].height] | if length == 0 then null else min end')

    FR_OK=1
    [ "$FR_BAL" = "$FR_REF_BAL" ] || FR_OK=0

    # The txid SET comparison (P4F-17, finding 034): the restore's history
    # txids vs the reference set; both differences are printed below.
    printf '%s' "$FR_HIST_JSON" | jq -r '.transactions[]?.txid' | sort -u > "${FR_TMP}.fast"
    # Fable 028 item 3 (P5-FX-016c): the section's set, persisted where the
    # p2p_restore section reads it — the Electrum fast restore's history
    # txids (oracle-verified against the section-6 P2P reference above).
    cp "${FR_TMP}.fast" "$FR_BASE/fast-restore.txids"
    # P5-FX-016h (RESTORE-Rb F1): the hidden-type txid set (v3 type>5) next
    # to it. Section 9 drops these from its reference: Core leaves hidden
    # types out of every filtered block, so a P2P filtered scan can never
    # deliver them — the product-path restore sees them only through the
    # 720-block full-block catch-up, and restore --fast covers them.
    cp "${FR_TMP}.hid" "$FR_BASE/fast-restore.hid"
    FR_MISSING=$(comm -23 "${FR_TMP}.ref" "${FR_TMP}.fast")
    FR_EXTRA=$(comm -13 "${FR_TMP}.ref" "${FR_TMP}.fast")
    FR_NREF=$(wc -l < "${FR_TMP}.ref")
    FR_NFAST=$(wc -l < "${FR_TMP}.fast")
    [ -z "$FR_MISSING" ] || FR_OK=0
    [ -z "$FR_EXTRA" ] || FR_OK=0

    # Per-utxo spent state (P4F-17, finding 034): every utxo row the
    # restored wallet persisted must agree with the scan's
    # consumed-outpoint set (`details.utxos_consumed`). Read-only sqlite
    # via python3 (the runner hosts have no sqlite3 CLI).
    # P4F-17-F1 (F3): the data-dir layout is <data>/main/wallets/<name>.sqlite
    # (Chain::Mainnet.name() is "main"; the default wallet name is "main" —
    # mainnet-spend.sh uses the same path). "mainnet" was never a real
    # directory, so the check skipped on every live run.
    FR_DB="$FR_DIR/main/wallets/main.sqlite"
    FR_UTXO_BAD=0
    FR_UTXO_OUT=""
    if [ -f "$FR_DB" ]; then
        if ! FR_UTXO_OUT=$(python3 - "$FR_DB" "$BIRTH_OUT" <<'PYUTXO'
import json
import sqlite3
import sys

db, birth = sys.argv[1], sys.argv[2]
try:
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
except sqlite3.Error as e:
    print(f"    (wallet db unreadable: {e})")
    sys.exit(0)
consumed = set()
with open(birth) as f:
    rep = json.load(f)
consumed = {(c["txid"], int(c["n"]))
            for c in rep.get("details", {}).get("utxos_consumed", [])}
hidden = {c["txid"] for c in rep.get("details", {}).get("hidden_expected", [])}
bad = 0
n = 0
n_hidden = 0
for txid_b, vout, spent_b in con.execute("SELECT txid, vout, spent_by_txid FROM utxos"):
    txid = bytes(reversed(txid_b)).hex()  # stored (internal) order -> display
    wallet_spent = spent_b is not None
    ref_spent = (txid, vout) in consumed
    n += 1
    if wallet_spent and not ref_spent and spent_b is not None:
        # Spent by a tx the P2P bloom scan structurally cannot deliver
        # (hidden type-7, P4-A1-F1): the fast restore covers it, so the
        # wallet's spent flag is correct and the scan's blindness is
        # expected — not a disagreement (P4F-17-F1, live run 11-09).
        if bytes(reversed(spent_b)).hex() in hidden:
            n_hidden += 1
            continue
    if wallet_spent != ref_spent:
        bad += 1
        print(f"    utxo {txid}:{vout} wallet={'spent' if wallet_spent else 'unspent'} scan={'spent' if ref_spent else 'unspent'}")
if bad:
    sys.exit(1)
if n_hidden:
    print(f"{n_hidden} utxo row(s) spent by a hidden-type tx (structurally invisible to the P2P scan) — expected, not a disagreement")
print(f"{n} utxo row(s) checked against the scan consumed set")
sys.exit(0)
PYUTXO
        ); then
            FR_UTXO_BAD=1
            FR_OK=0
        else
            # The check ran (db present at the real layout): one line so a
            # live run shows the spent-state pillar was exercised.
            printf '%s: fast_restore: utxo spent-state — %s\n' "$SUITE" "$FR_UTXO_OUT"
        fi
    else
        printf '%s: fast_restore: utxo spent-state — noted: no wallet db at %s (stub run); check skipped\n' "$SUITE" "$FR_DB"
        FR_FIELDS="${FR_FIELDS},\"utxos\":\"skipped: no wallet db (stub run)\""
    fi

    case "$FR_MIN" in
        null) [ "$FR_N" = "0" ] || FR_OK=0 ;;
        *) [ "$FR_MIN" -ge "$FR_REF_FROM" ] || FR_OK=0 ;;
    esac

    FR_MISS_JSON=$(printf '%s\n' "$FR_MISSING" | sed '/^$/d' | head -8 | sed 's/.*/"&"/' | paste -sd, -)
    FR_EXTRA_JSON=$(printf '%s\n' "$FR_EXTRA" | sed '/^$/d' | head -8 | sed 's/.*/"&"/' | paste -sd, -)

    if [ "$FR_OK" != 1 ]; then
        # Disagreement is a FAIL (PLAN §5.11 oracle mode): print both views.
        printf '%s: fast_restore: FAIL — fast restore disagrees with the section-6 P2P scan:\n' "$SUITE" >&2
        printf '  fast view: balance %s sats, %s history row(s) (%s unique txid(s)), min height %s, restore %s ms\n' \
            "$FR_BAL" "$FR_N" "$FR_NFAST" "${FR_MIN:-none}" "$FR_MS" >&2
        printf '  p2p view : balance %s sats, %s real+hidden txid(s) (%s delivered), scanned from height %s (section-6 birthday restore)\n' \
            "$FR_REF_BAL" "$FR_NREF" "$(wc -l < "${FR_TMP}.real")" "$FR_REF_FROM" >&2
        if [ -n "$FR_MISSING" ]; then
            printf '  missing from the restore (in the P2P reference, not restored):\n' >&2
            printf '%s\n' "$FR_MISSING" | sed 's/^/    /' >&2
        fi
        if [ -n "$FR_EXTRA" ]; then
            printf '  extra in the restore (restored, not in the P2P reference):\n' >&2
            printf '%s\n' "$FR_EXTRA" | sed 's/^/    /' >&2
        fi
        if [ -n "$FR_UTXO_OUT" ]; then
            printf '  utxo spent-state disagreements (wallet vs the scan consumed set):\n' >&2
            printf '%s\n' "$FR_UTXO_OUT" >&2
        fi
        printf '%s' "$FR_HIST_JSON" | jq -r '.transactions[:20][] | "    height=\(.height) net_sats=\(.net_sats) txid=\(.txid)"' >&2
        section_summary "fast_restore" "FAIL" \
            "${FR_FIELDS},\"xpub\":{\"ms\":$FR_MS,\"budget_ms\":$FAST_BUDGET_MS,\"balance_sats\":$FR_BAL,\"txs\":$FR_N,\"min_height\":${FR_MIN:-null},\"ref_balance_sats\":$FR_REF_BAL,\"ref_set\":$FR_NREF,\"missing\":[${FR_MISS_JSON}],\"extra\":[${FR_EXTRA_JSON}],\"utxo_bad\":$FR_UTXO_BAD,\"ref_from\":$FR_REF_FROM,\"fail\":\"disagreement\"}"
        rm -f "${FR_TMP}".*
        return 1
    fi

    # Wall time is a soft target (PLAN §2.3, the owner, 11-16): recorded as
    # over_budget / budget_enforced:false, never a FAIL (same shape as sync).
    FR_OVER=false
    [ "$FR_MS" -ge "$FAST_BUDGET_MS" ] && FR_OVER=true
    FR_XF="\"xpub\":{\"ms\":$FR_MS,\"budget_ms\":$FAST_BUDGET_MS,\"balance_sats\":$FR_BAL,\"txs\":$FR_N,\"ref_set\":$FR_NREF,\"ref_from\":$FR_REF_FROM,\"over_budget\":$FR_OVER,\"budget_enforced\":false}"
    if [ "$FR_OVER" = "true" ]; then
        printf '%s: fast_restore: PASS — fast restore equals the section-6 P2P scan (balance %s sats, %s txid(s) match the reference set of %s), %s ms (PLAN §2.3 target %s ms: over — recorded, not enforced)\n' \
            "$SUITE" "$FR_BAL" "$FR_NFAST" "$FR_NREF" "$FR_MS" "$FAST_BUDGET_MS"
    else
        printf '%s: fast_restore: PASS — fast restore equals the section-6 P2P scan (balance %s sats, %s txid(s) match the reference set of %s), %s ms (PLAN §2.3 target %s ms: met; recorded, not enforced)\n' \
            "$SUITE" "$FR_BAL" "$FR_NFAST" "$FR_NREF" "$FR_MS" "$FAST_BUDGET_MS"
    fi
    section_summary "fast_restore" "PASS" "$FR_FIELDS,$FR_XF"
    rm -f "${FR_TMP}".*
    return 0
}

# --- section: asset_resolve (P4F-5) -----------------------------------------
#
# Live read-only check (P4F-5 decision 7): in a FRESH temp wallet,
# `rl-cli asset resolve <suite asset>` runs the metadata ladder's Electrum
# rung once for RAPTOR_LITE. Rung 2 proves the payload against the wallet's
# held headers at the asset's height, so the section first runs a plain
# `sync`: a fresh wallet starts at the newest checkpoint (~8 k blocks from
# the tip), and the headers land in the chain store either way — if the
# sync hits its hang guard mid-scan the on-disk headers still stand. The
# resolve output is the oracle: source `verified` with the asset's true
# name and decimals. Nothing spends; only read-only P2P + Electrum
# (x1/x2.raptoreum.com) are contacted; the local node is not involved.

section_asset_resolve() {
    printf '%s: asset_resolve: rl-cli asset resolve %s in a fresh temp wallet (read-only; P4F-5 decision 7)\n' \
        "$SUITE" "$ASR_ASSET_ID"

    ASR_DIR="$WORK/asset-resolve"
    mkdir -p "$ASR_DIR"
    # Throwaway vault password for the throwaway temp-dir wallet (random;
    # never printed — AGENTS rule 8).
    ASR_PW=$(throwaway_pw)

    ASR_CREATE=$(RL_VAULT_PASSWORD="$ASR_PW" timeout 120 "$BIN_RLCLI" create \
        --data-dir "$ASR_DIR" --json 2> "$ASR_DIR/create.err")
    ASR_CREATE_ST=$?
    if [ "$ASR_CREATE_ST" -ne 0 ] || ! printf '%s' "$ASR_CREATE" | jq -e '.ok == true' >/dev/null 2>&1; then
        printf '%s: asset_resolve: FAIL — wallet create failed\n' "$SUITE" >&2
        err_tail "$ASR_DIR/create.err" 10
        section_summary "asset_resolve" "FAIL" "\"fail\":\"wallet create failed\""
        return 1
    fi

    printf '%s: asset_resolve: sync — fresh mainnet header download from the newest checkpoint (hang guard %s s)\n' \
        "$SUITE" "$ASR_SYNC_TIMEOUT_S"
    RL_VAULT_PASSWORD="$ASR_PW" timeout "$ASR_SYNC_TIMEOUT_S" "$BIN_RLCLI" sync \
        --data-dir "$ASR_DIR" --json > "$ASR_DIR/sync.out" 2> "$ASR_DIR/sync.err"
    ASR_SYNC_ST=$?
    # P6-A2l: a non-zero sync exit (the hang guard is exit 124) used to leave
    # the cause unknown — the EXIT trap rm -rf's $WORK, so sync.out/sync.err
    # died with the run (P5-G open issue 8). Keep them in $ASR_LOG_KEEP
    # (outside $WORK), print where, and print the last 30 lines of sync.err.
    # This is a log hook, not a failure: the resolve step still runs — it is
    # the oracle, and a sync that dies mid-scan leaves the on-disk headers
    # standing (the section's header note).
    if [ "$ASR_SYNC_ST" -ne 0 ]; then
        ASR_KEEP_DIR="$ASR_LOG_KEEP/$(date -u +%Y%m%dT%H%M%SZ)"
        if mkdir -p "$ASR_KEEP_DIR" 2>/dev/null; then
            cp "$ASR_DIR/sync.out" "$ASR_KEEP_DIR/sync.out" 2>/dev/null
            cp "$ASR_DIR/sync.err" "$ASR_KEEP_DIR/sync.err" 2>/dev/null
            printf '%s: asset_resolve: sync exited %s (non-zero) — sync.out/sync.err kept in %s\n' \
                "$SUITE" "$ASR_SYNC_ST" "$ASR_KEEP_DIR"
        else
            printf '%s: asset_resolve: sync exited %s (non-zero) — could not create the keep dir under %s\n' \
                "$SUITE" "$ASR_SYNC_ST" "$ASR_LOG_KEEP" >&2
        fi
        printf '%s: asset_resolve: last 30 lines of sync.err (empty if the default log level is quiet)\n' \
            "$SUITE"
        err_tail "$ASR_DIR/sync.err" 30
    fi
    ASR_SYNCED=$(jq -r '.synced // empty' "$ASR_DIR/sync.out" 2>/dev/null)
    ASR_TIP=$(jq -r '.tip_height // empty' "$ASR_DIR/sync.out" 2>/dev/null)

    printf '%s: asset_resolve: rl-cli asset resolve %s (one Electrum rung; hang guard %s s)\n' \
        "$SUITE" "$ASR_ASSET_ID" "$ASR_RESOLVE_TIMEOUT_S"
    RL_VAULT_PASSWORD="$ASR_PW" timeout "$ASR_RESOLVE_TIMEOUT_S" "$BIN_RLCLI" \
        asset resolve "$ASR_ASSET_ID" --data-dir "$ASR_DIR" --json \
        > "$ASR_DIR/resolve.out" 2> "$ASR_DIR/resolve.err"
    ASR_RES_ST=$?
    ASR_NAME=$(jq -r '.name // empty' "$ASR_DIR/resolve.out" 2>/dev/null)
    ASR_DEC=$(jq -r '.decimals // empty' "$ASR_DIR/resolve.out" 2>/dev/null)
    ASR_SRC=$(jq -r '.source // empty' "$ASR_DIR/resolve.out" 2>/dev/null)

    if [ "$ASR_SRC" = "verified" ] && [ "$ASR_NAME" = "$ASR_ASSET_NAME" ] && [ "$ASR_DEC" = "$ASR_ASSET_DECIMALS" ]; then
        printf '%s: asset_resolve: PASS — resolve returned verified %s (decimals %s) from the Electrum rung; sync: exit %s synced=%s tip %s (asset height %s)\n' \
            "$SUITE" "$ASR_NAME" "$ASR_DEC" "$ASR_SYNC_ST" "${ASR_SYNCED:-n/a}" "${ASR_TIP:-?}" "$ASR_ASSET_HEIGHT"
        section_summary "asset_resolve" "PASS" \
            "\"source\":\"$ASR_SRC\",\"name\":\"$ASR_NAME\",\"decimals\":$ASR_DEC,\"sync_exit\":$ASR_SYNC_ST,\"synced\":${ASR_SYNCED:-false},\"tip\":${ASR_TIP:-null},\"asset_height\":$ASR_ASSET_HEIGHT"
        return 0
    fi

    printf '%s: asset_resolve: FAIL — resolve returned source=%s name=%s decimals=%s (want verified/%s/%s); resolve exit %s; sync exit %s synced=%s tip %s\n' \
        "$SUITE" "${ASR_SRC:-none}" "${ASR_NAME:-none}" "${ASR_DEC:-none}" \
        "$ASR_ASSET_NAME" "$ASR_ASSET_DECIMALS" "$ASR_RES_ST" "$ASR_SYNC_ST" "${ASR_SYNCED:-n/a}" "${ASR_TIP:-?}" >&2
    err_tail "$ASR_DIR/resolve.err" 10
    section_summary "asset_resolve" "FAIL" \
        "\"fail\":\"resolve mismatch\",\"source\":\"${ASR_SRC:-none}\",\"name\":\"${ASR_NAME:-none}\",\"decimals\":${ASR_DEC:-null},\"resolve_exit\":$ASR_RES_ST,\"sync_exit\":$ASR_SYNC_ST,\"synced\":${ASR_SYNCED:-false},\"tip\":${ASR_TIP:-null}"
    return 1
}

# --- section 11: new_wallet (P6-A2p) ----------------------------------------
# The product path nobody measured: `rl-cli create` + `rl-cli sync` in a fresh
# data dir (a brand-new wallet). The `sync` section (2) is the sync_probe —
# headers only, no wallet, no scan — so its 13.7 s is not what a user's first
# sync costs (P6-A2n found 47.6/50.0 s, once 358 s, for this path).
#
# Verdict: synced=true is a PASS at any time; the wall is recorded against
# the PLAN §2.3 15 s target, never enforced (the owner, 11-07, same as sync).
# Also recorded: the blocks scanned (the wallet scans one batch, birthday
# height -> tip, P6-A2n) and the live peers.
#
# Every sync stderr line is timestamped EXTERNALLY — a background reader
# loop pulls the lines off a FIFO and prepends monotonic seconds from sync
# start. No product change: the phase lines (handshakes, batches, gates,
# audit slices, mempool) are the driver's unconditional stderr, and
# RL_SCAN_TRACE is the existing P3-A4-11 env knob that adds the per-batch
# scan lines the blocks-scanned count needs. The timestamped non-TRACE
# lines are printed at the end — the phase table, where the wall went.

section_new_wallet() {
    printf '%s: new_wallet: rl-cli create + rl-cli sync in a fresh data dir (the product path; PLAN §2.3 target %s ms, recorded not enforced)\n' \
        "$SUITE" "$NW_BUDGET_MS"

    NW_DIR=$(mktemp -d "$WORK/new-wallet.XXXXXX") || fail_top "mktemp for the new-wallet dir failed"
    # Throwaway vault password for the throwaway temp-dir wallet (random;
    # never printed — AGENTS rule 8).
    NW_PW=$(throwaway_pw)

    printf '%s: new_wallet: rl-cli create (fresh dir, hang guard 120 s)\n' "$SUITE"
    NW_T0=$(date +%s%N)
    RL_VAULT_PASSWORD="$NW_PW" timeout 120 "$BIN_RLCLI_RELEASE" create \
        --data-dir "$NW_DIR" --json > "$NW_DIR/create.out" 2> "$NW_DIR/create.err"
    NW_CREATE_ST=$?
    NW_CMS=$(( ( $(date +%s%N) - NW_T0 ) / 1000000 ))
    if [ "$NW_CREATE_ST" -ne 0 ] || ! jq -e '.ok == true' "$NW_DIR/create.out" >/dev/null 2>&1; then
        printf '%s: new_wallet: FAIL — wallet create failed\n' "$SUITE" >&2
        err_tail "$NW_DIR/create.err" 10
        section_summary "new_wallet" "FAIL" "\"fail\":\"wallet create failed\",\"create_ms\":$NW_CMS"
        return 1
    fi
    printf '%s: new_wallet: created in %s ms\n' "$SUITE" "$NW_CMS"

    printf '%s: new_wallet: rl-cli sync until steady (fresh wallet, hang guard %s s)\n' \
        "$SUITE" "$NW_SYNC_TIMEOUT_S"
    NW_FIFO="$NW_DIR/err.fifo"
    mkfifo "$NW_FIFO"
    NW_T0=$(date +%s%N)
    (
        while IFS= read -r line; do
            T=$(( ( $(date +%s%N) - NW_T0 ) / 1000000 ))
            printf '[%s.%03d] %s\n' "$(( T / 1000 ))" "$(( T % 1000 ))" "$line"
        done > "$NW_DIR/sync.trace"
    ) < "$NW_FIFO" &
    NW_READER=$!
    RL_SCAN_TRACE=1 RL_VAULT_PASSWORD="$NW_PW" timeout "$NW_SYNC_TIMEOUT_S" "$BIN_RLCLI_RELEASE" sync \
        --data-dir "$NW_DIR" --json > "$NW_DIR/sync.out" 2> "$NW_FIFO"
    NW_ST=$?
    NW_MS=$(( ( $(date +%s%N) - NW_T0 ) / 1000000 ))
    wait "$NW_READER" 2>/dev/null

    # JSON fields carry the verdict (the probe pattern from section 2); the
    # exit code only classifies a run that emitted none. has(), not
    # `// empty`: jq's `false // empty` swallows a synced=false object.
    NW_SYNCED=$(jq -r 'if has("synced") then .synced else empty end' "$NW_DIR/sync.out" 2>/dev/null)
    NW_TIP=$(jq -r '.tip_height // empty' "$NW_DIR/sync.out" 2>/dev/null)
    NW_SCANH=$(jq -r '.scanned_height // empty' "$NW_DIR/sync.out" 2>/dev/null)
    # Blocks scanned: the FIRST batch's n (the fresh wallet scans one batch,
    # birthday height -> tip, P6-A2n; the later second-pass batches are a few
    # blocks and come after it). Null when the scan emitted no batch line.
    NW_BLOCKS=$(grep -m1 'TRACE batch ' "$NW_DIR/sync.trace" 2>/dev/null | sed 's/.* n=\([0-9][0-9]*\) lo=.*/\1/')
    NW_PEERS=$(grep -c 'live scan: peer up ' "$NW_DIR/sync.trace" 2>/dev/null)
    [ -n "$NW_PEERS" ] || NW_PEERS=0

    # The phase table (every non-TRACE stderr line, timestamped): where the
    # wall went — handshakes, header batches, tip-window gates, audit slices,
    # SML/sporks/clsig, the scan, mempool settle, second pass, exit.
    grep -v 'TRACE ' "$NW_DIR/sync.trace" 2>/dev/null | sed 's/^/  /'

    if [ -n "$NW_SYNCED" ]; then
        if [ "$NW_SYNCED" = "true" ]; then
            if [ "$NW_MS" -ge "$NW_BUDGET_MS" ]; then
                TARGET_STATE=over
                NW_OVER=true
            else
                TARGET_STATE=met
                NW_OVER=false
            fi
            printf '%s: new_wallet: PASS — synced=true, tip %s, scanned through %s, %s block(s) scanned, %s live peer(s), sync %s ms (PLAN §2.3 target %s ms: %s; recorded, not enforced), create %s ms\n' \
                "$SUITE" "${NW_TIP:-?}" "${NW_SCANH:-?}" "${NW_BLOCKS:-0}" "$NW_PEERS" \
                "$NW_MS" "$NW_BUDGET_MS" "$TARGET_STATE" "$NW_CMS"
            section_summary "new_wallet" "PASS" \
                "\"synced\":true,\"tip\":${NW_TIP:-null},\"scanned_height\":${NW_SCANH:-null},\"blocks_scanned\":${NW_BLOCKS:-null},\"live_peers\":$NW_PEERS,\"time_ms\":$NW_MS,\"budget_ms\":$NW_BUDGET_MS,\"over_budget\":$NW_OVER,\"budget_enforced\":false,\"create_ms\":$NW_CMS"
            return 0
        fi
        printf '%s: new_wallet: FAIL — not synced (synced=false, tip %s, %s ms)\n' \
            "$SUITE" "${NW_TIP:-?}" "$NW_MS" >&2
        section_summary "new_wallet" "FAIL" \
            "\"synced\":false,\"reason\":\"not synced\",\"tip\":${NW_TIP:-null},\"time_ms\":$NW_MS,\"create_ms\":$NW_CMS"
        return 1
    fi

    REASON="hard error (exit $NW_ST, no JSON)"
    [ "$NW_ST" -eq 124 ] && REASON="outer timeout ($NW_SYNC_TIMEOUT_S s), no JSON"
    printf '%s: new_wallet: FAIL — %s\n' "$SUITE" "$REASON" >&2
    err_tail "$NW_DIR/sync.trace" 10 2>/dev/null
    section_summary "new_wallet" "FAIL" "\"reason\":\"$REASON\",\"time_ms\":$NW_MS,\"create_ms\":$NW_CMS"
    return 1
}

# --- section 9: p2p_restore (Fable 028 item 3, P5-FX-016c) -------------------
#
# The product-path restore a user runs, checked against Electrum. Section 6
# measures restores with scan_probe (the probe) — no suite ever ran the
# wallet's own restore over P2P, which is where finding 016 lived (a clamped
# scan reported "synced"). This section runs `rl-cli restore --xpub` (the
# suite's test-wallet xpub from P3-B5-1's env file, read but never printed;
# NO --fast — the P2P path) with --birthday a month before the wallet's
# first payment, so the header store must extend below the newest checkpoint
# (P5-FX-016a), into a fresh data dir on the suite's workdir (WSL disk); then
# `rl-cli sync` until synced. Asserts: (1) the restored history's txid set
# equals the section-8 fast_restore set with the hidden-type txs (v3
# type>5) dropped from the reference first — Core leaves them out of every
# filtered block, so the P2P restore delivers them only via the 720-block
# full-block catch-up (RESTORE-Rb F1); a hidden txid the restore did find
# is not an error. Both remaining difference sets are printed, and the
# dropped count is one line, (2) uncovered_below is unset in the final
# sync object, (3) no scan started below the stored headers (finding 016;
# the rl-spv refusal line, see the check below). The wall time is recorded
# only; correctness is enforced.

# The p2p_restore birthday month: a month before the wallet's first payment,
# from P3-B5-1's env (RL_TEST_BIRTH: the node height at wallet creation — the
# first payment lands at/after it, so a month earlier is safely below the
# first payment). A numeric height resolves to a month through the local
# node (getblockhash + getblockheader .time — Core has no getblocktime); a
# date value resolves by date(1) alone. Echoes YYYY-MM; on failure prints the
# reason on stderr and returns 1 (the caller records a documented note, the
# same precondition class as the watch birthday sub-run).
birthday_month() {
    BM_VAL=$(env_val 'BIRTH')
    case "$BM_VAL" in
        ''|*[!0-9]*)
            if [ -z "$BM_VAL" ]; then
                printf 'env file holds no usable *BIRTH* value (cannot date the first payment)\n' >&2
                return 1
            fi
            BM_TS=$(date -u -d "$BM_VAL" +%s 2>/dev/null) || {
                printf "birthday '%s' unresolvable by date(1)\n" "$BM_VAL" >&2
                return 1
            }
            ;;
        *)
            if [ ! -f "$RPC_COOKIE" ]; then
                printf 'birthday height->month needs the local node (cookie absent)\n' >&2
                return 1
            fi
            RPC_AUTH=$(tr -d '\n' < "$RPC_COOKIE")
            BM_TIP=$(rpc_call getblockcount '[]' | jq -r '.result // empty' 2>/dev/null)
            BM_H=$BM_VAL
            case "$BM_TIP" in
                ''|*[!0-9]*) : ;;
                *) [ "$BM_H" -gt "$BM_TIP" ] && BM_H=$BM_TIP ;;
            esac
            BM_HASH=$(rpc_call getblockhash "[$BM_H]" | jq -r '.result // empty' 2>/dev/null)
            if [ -z "$BM_HASH" ]; then
                printf 'node RPC getblockhash failed (height %s)\n' "$BM_H" >&2
                return 1
            fi
            BM_TS=$(rpc_call getblockheader "[\"$BM_HASH\"]" | jq -r '.result.time // empty' 2>/dev/null)
            case "$BM_TS" in
                ''|*[!0-9]*)
                    printf 'node RPC getblockheader failed (height %s)\n' "$BM_H" >&2
                    return 1
                    ;;
            esac
            ;;
    esac
    BM_D=$(date -u -d "@$BM_TS" +%Y-%m-%d 2>/dev/null) || BM_D=""
    if [ -z "$BM_D" ]; then
        printf 'date(1) failed for the birthday timestamp\n' >&2
        return 1
    fi
    BM_M=$(date -u -d "$BM_D -1 month" +%Y-%m 2>/dev/null) || BM_M=""
    if [ -z "$BM_M" ]; then
        printf 'date(1) failed to subtract a month from %s\n' "$BM_D" >&2
        return 1
    fi
    printf '%s\n' "$BM_M"
}

section_p2p_restore() {
    printf '%s: p2p_restore: rl-cli restore --xpub <test wallet xpub> (no --fast, --birthday a month before the first payment) + rl-cli sync until steady; checked against the fast_restore section set\n' \
        "$SUITE"
    printf '%s: p2p_restore: wall time recorded; correctness is enforced (no budget)\n' "$SUITE"

    PR_BASE="${PR_WORK:-$WORK}"

    # Prerequisites (recorded notes, never a section-level outcome — the
    # same class as fast_restore's xpub sub-check): the env file, its xpub,
    # and this run's fast_restore set to compare against.
    if [ ! -f "$TEST_ENV" ]; then
        printf '%s: p2p_restore: xpub restore skipped — %s absent (written by P3-B5-1)\n' "$SUITE" "$TEST_ENV"
        section_summary "p2p_restore" "PASS" "\"xpub\":\"skipped: env file absent (written by P3-B5-1)\""
        return 0
    fi
    PR_XPUB=$(env_val 'XPUB')
    if [ -z "$PR_XPUB" ]; then
        printf '%s: p2p_restore: xpub restore skipped — %s holds no *XPUB* key\n' "$SUITE" "$TEST_ENV"
        section_summary "p2p_restore" "PASS" "\"xpub\":\"skipped: env file holds no *XPUB* key\""
        return 0
    fi
    PR_REF="$PR_BASE/fast-restore.txids"
    if [ ! -s "$PR_REF" ]; then
        printf '%s: p2p_restore: xpub restore skipped — no fast_restore set in this run to compare against (see the fast_restore section)\n' "$SUITE"
        section_summary "p2p_restore" "PASS" "\"xpub\":\"skipped: no fast_restore set in this run\""
        return 0
    fi
    PR_NREF=$(wc -l < "$PR_REF" | tr -d ' ')
    # The hidden-type txid set (v3 type>5) section 8 persisted next to the
    # fast-restore txids (RESTORE-Rb F1). Absent/empty (no hidden txs, or a
    # run predating P5-FX-016h) -> /dev/null: nothing is dropped from the
    # reference.
    PR_HID="$PR_BASE/fast-restore.hid"
    [ -s "$PR_HID" ] || PR_HID=/dev/null

    # The birthday month. PR_BDAY may preset it (--selftest only; real runs
    # never set it — as with FAST_BUDGET_MS, the knob exists so the stub run
    # needs no node RPC).
    if [ -z "${PR_BDAY:-}" ]; then
        PR_BDAY=$(birthday_month 2> "$PR_BASE/bday.err") || PR_BDAY=""
        if [ -z "$PR_BDAY" ]; then
            PR_SKIP=$(sed -n '1p' "$PR_BASE/bday.err" 2>/dev/null)
            PR_SKIP=${PR_SKIP:-"birthday month unresolvable"}
            printf '%s: p2p_restore: xpub restore skipped — %s\n' "$SUITE" "$PR_SKIP"
            section_summary "p2p_restore" "PASS" "\"xpub\":\"skipped: $PR_SKIP\""
            return 0
        fi
    fi
    printf '%s: p2p_restore: birthday month %s (a month before the wallet'\''s first payment; the store must extend below the newest checkpoint)\n' \
        "$SUITE" "$PR_BDAY"

    PR_DIR=$(mktemp -d "$PR_BASE/p2p-restore.XXXXXX") || fail_top "mktemp for the p2p-restore dir failed"
    # Throwaway vault password for the throwaway temp-dir wallet (random;
    # never printed — AGENTS rule 8). The real wallet's password is never
    # read or reused here.
    PR_PW=$(throwaway_pw)

    printf '%s: p2p_restore: rl-cli restore --xpub <test wallet xpub> --birthday %s (no --fast; fresh data dir, hang guard %s s)\n' \
        "$SUITE" "$PR_BDAY" "$PR_RESTORE_TIMEOUT_S"
    PR_T0=$(date +%s%N)
    # env -u RL_SCAN_TRACE (P6-X67, P6-X58 review C2): a trace exported in
    # the caller's shell must not reach the product here (see the sync
    # below). The password stays a prefix assignment: environment, not argv.
    RL_VAULT_PASSWORD="$PR_PW" env -u RL_SCAN_TRACE timeout "$PR_RESTORE_TIMEOUT_S" "$BIN_RLCLI_RELEASE" restore \
        --xpub "$PR_XPUB" --birthday "$PR_BDAY" --data-dir "$PR_DIR" --json \
        > "$PR_BASE/restore.out" 2> "$PR_BASE/restore.err"
    PR_RST=$?
    PR_RMS=$(( ( $(date +%s%N) - PR_T0 ) / 1000000 ))
    if [ "$PR_RST" -ne 0 ] || ! jq -e . "$PR_BASE/restore.out" >/dev/null 2>&1; then
        if [ "$PR_RST" -eq 124 ]; then
            printf '%s: p2p_restore: FAIL — restore outer timeout (%s s), no valid JSON\n' "$SUITE" "$PR_RESTORE_TIMEOUT_S" >&2
        else
            printf '%s: p2p_restore: FAIL — restore hard error (exit %s), no valid JSON\n' "$SUITE" "$PR_RST" >&2
            err_tail "$PR_BASE/restore.err" 10
        fi
        section_summary "p2p_restore" "FAIL" "\"birthday\":\"$PR_BDAY\",\"fail\":\"restore exit ${PR_RST}\""
        return 1
    fi

    printf '%s: p2p_restore: rl-cli sync until steady (hang guard %s s; the time is recorded, not enforced)\n' \
        "$SUITE" "$PR_SYNC_TIMEOUT_S"
    PR_T0=$(date +%s%N)
    # Phase table (finding 017 item 4): a FIFO reader that timestamps every
    # stderr line (the new_wallet pattern) — where the restore's time went.
    # NO RL_SCAN_TRACE here (P6-X58, 11-27): over a month-plus range the
    # scanner prints ~165k TRACE lines per pass, this fork-per-line reader
    # drains ~450/s, the pipe fills and the blocked writes throttle the whole
    # scan (P6-G run 1: 24.8 min; without the trace 3.6 min on 11-27).
    # The product (GUI, plain rl-cli sync) never sets the trace, and the
    # sync runs under env -u RL_SCAN_TRACE so a trace exported in the
    # caller's shell cannot bring the slowdown back (P6-X67, X58 review C2).
    PR_FIFO="$PR_DIR/sync.fifo"
    mkfifo "$PR_FIFO"
    (
        while IFS= read -r line; do
            T=$(( ( $(date +%s%N) - PR_T0 ) / 1000000 ))
            printf '[%s.%03d] %s\n' "$(( T / 1000 ))" "$(( T % 1000 ))" "$line"
        done > "$PR_DIR/sync.trace"
    ) < "$PR_FIFO" &
    PR_READER=$!
    RL_VAULT_PASSWORD="$PR_PW" env -u RL_SCAN_TRACE timeout "$PR_SYNC_TIMEOUT_S" "$BIN_RLCLI_RELEASE" sync \
        --data-dir "$PR_DIR" --json > "$PR_BASE/sync.out" 2> "$PR_FIFO"
    PR_ST=$?
    PR_MS=$(( ( $(date +%s%N) - PR_T0 ) / 1000000 ))
    wait "$PR_READER" 2>/dev/null

    # The phase table (every non-TRACE stderr line, timestamped): where the
    # wall went — handshakes, header batches, the coverage gate, the scan,
    # mempool settle, exit.
    grep -v 'TRACE ' "$PR_DIR/sync.trace" 2>/dev/null | sed 's/^/  /'
    if [ "$PR_ST" -ne 0 ] || ! jq -e . "$PR_BASE/sync.out" >/dev/null 2>&1; then
        if [ "$PR_ST" -eq 124 ]; then
            printf '%s: p2p_restore: FAIL — sync outer timeout (%s s), not synced in time\n' "$SUITE" "$PR_SYNC_TIMEOUT_S" >&2
        else
            printf '%s: p2p_restore: FAIL — sync hard error (exit %s), no valid JSON\n' "$SUITE" "$PR_ST" >&2
            err_tail "$PR_DIR/sync.trace" 10
        fi
        section_summary "p2p_restore" "FAIL" "\"birthday\":\"$PR_BDAY\",\"fail\":\"sync exit ${PR_ST}\",\"restore_ms\":${PR_RMS},\"sync_ms\":${PR_MS}"
        return 1
    fi

    PR_SYNCED=$(jq -r '.synced // empty' "$PR_BASE/sync.out")
    PR_UNC=$(jq -r '.uncovered_below // empty' "$PR_BASE/sync.out")
    PR_TIP=$(jq -r '.tip_height // empty' "$PR_BASE/sync.out")

    # Read the restored wallet back: store-only commands (no network) — the
    # history the restore+sync persisted.
    PR_HIST_JSON=$(RL_VAULT_PASSWORD="$PR_PW" "$BIN_RLCLI_RELEASE" history --data-dir "$PR_DIR" --json 2>/dev/null)
    if ! printf '%s' "$PR_HIST_JSON" | jq -e . >/dev/null 2>&1; then
        printf '%s: p2p_restore: FAIL — history readback failed (no valid JSON)\n' "$SUITE" >&2
        section_summary "p2p_restore" "FAIL" "\"birthday\":\"$PR_BDAY\",\"fail\":\"history readback failed\",\"restore_ms\":${PR_RMS},\"sync_ms\":${PR_MS}"
        return 1
    fi

    # The txid SET comparison: the restored history's txids vs the section-8
    # set, with the hidden-type txs (v3 type>5) dropped from the reference
    # first (RESTORE-Rb F1): Core leaves them out of every filtered block,
    # so the P2P restore delivers them only via the 720-block full-block
    # catch-up — expected missing, not a failure. A hidden txid the restore
    # DID find is not an error either (it may have come over the catch-up).
    # Both remaining differences are printed below.
    PR_TMP="$PR_BASE/prset.$$"
    printf '%s' "$PR_HIST_JSON" | jq -r '.transactions[]?.txid' | sort -u > "${PR_TMP}.got"
    comm -23 "$PR_REF" "$PR_HID" > "${PR_TMP}.ref"
    PR_NHID=$(comm -12 "$PR_REF" "$PR_HID" | wc -l | tr -d ' ')
    PR_MISSING=$(comm -23 "${PR_TMP}.ref" "${PR_TMP}.got")
    comm -13 "${PR_TMP}.ref" "${PR_TMP}.got" > "${PR_TMP}.xtra"
    PR_EXTRA=$(comm -23 "${PR_TMP}.xtra" "$PR_HID")
    PR_N=$(wc -l < "${PR_TMP}.got" | tr -d ' ')
    if [ "$PR_NHID" -gt 0 ]; then
        printf '%s: p2p_restore: %s hidden-type tx(s) (v3 type>5) expected missing from the P2P restore (720-block catch-up only; restore --fast covers them)\n' \
            "$SUITE" "$PR_NHID"
    fi

    # The below-the-store signature (finding 016). A live scan that started
    # below the header store's base used to clamp and silently skip the
    # range below it. Since P6-X34 rl-spv refuses such a start instead
    # (crates/rl-spv/src/live/mod.rs refuse_below_base: "scan start S is
    # below the stored headers (base B): history below B is not scanned
    # yet"), and rl-core's coverage gate (P5-FX-016b) holds the scan while
    # the store is extended down, logging the same words plus "the store is
    # being extended down first" (crates/rl-core/src/spv.rs). The hold is
    # the gate working: counted, not a failure. The refusal means a scan got
    # past the gate, so it must never appear in either process. (P6-X67:
    # this grepped "predates the stored chain", which the product no longer
    # printed, so the check could never fire — P6-X58 review C1.)
    PR_BELOW=$(grep -h "is below the stored headers" "$PR_BASE/restore.err" "$PR_DIR/sync.trace" 2>/dev/null)
    PR_CLAMP=$(printf '%s\n' "$PR_BELOW" | grep -v "extended down first" | sed '/^$/d')
    PR_HOLDS=$(printf '%s\n' "$PR_BELOW" | grep -c "extended down first")
    PR_CLAMPED=false
    [ -n "$PR_CLAMP" ] && PR_CLAMPED=true
    if [ "$PR_HOLDS" -gt 0 ]; then
        printf '%s: p2p_restore: the coverage gate held the scan %s time(s) while the store was extended down (expected when the birthday is below the stored headers; not a failure)\n' \
            "$SUITE" "$PR_HOLDS"
    fi

    PR_OK=1
    [ "$PR_SYNCED" = "true" ] || PR_OK=0
    [ -z "$PR_UNC" ] || PR_OK=0
    [ -z "$PR_MISSING" ] || PR_OK=0
    [ -z "$PR_EXTRA" ] || PR_OK=0
    [ "$PR_CLAMPED" = false ] || PR_OK=0

    if [ "$PR_OK" != 1 ]; then
        # Disagreement is a FAIL (PLAN §5.11 oracle mode): print both views.
        printf '%s: p2p_restore: FAIL — the product-path P2P restore disagrees with the Electrum view:\n' "$SUITE" >&2
        printf '  p2p view : synced=%s uncovered_below=%s tip=%s, %s unique history txid(s); restore %s ms, sync %s ms\n' \
            "${PR_SYNCED:-none}" "${PR_UNC:-null}" "${PR_TIP:-?}" "$PR_N" "$PR_RMS" "$PR_MS" >&2
        printf '  electrum view: %s txid(s) (the fast_restore section set, oracle-verified against the section-6 P2P scan)\n' \
            "$PR_NREF" >&2
        if [ "$PR_SYNCED" != "true" ]; then
            printf '  sync did not reach steady state (uncovered_below=%s)\n' "${PR_UNC:-null}" >&2
        fi
        if [ -n "$PR_UNC" ]; then
            printf '  uncovered_below=%s stands at the end — the store never covered below it\n' "$PR_UNC" >&2
        fi
        if [ -n "$PR_MISSING" ]; then
            printf '  missing from the restore (in the Electrum set, not restored):\n' >&2
            printf '%s\n' "$PR_MISSING" | sed 's/^/    /' >&2
        fi
        if [ -n "$PR_EXTRA" ]; then
            printf '  extra in the restore (restored, not in the Electrum set):\n' >&2
            printf '%s\n' "$PR_EXTRA" | sed 's/^/    /' >&2
        fi
        if [ "$PR_CLAMPED" = true ]; then
            printf '  a scan started below the stored headers (finding 016; refused, not clamped, since P6-X34) — the line(s):\n' >&2
            printf '%s\n' "$PR_CLAMP" | sed 's/^/    /' >&2
        fi
        PR_MISS_JSON=$(printf '%s\n' "$PR_MISSING" | sed '/^$/d' | head -8 | sed 's/.*/"&"/' | paste -sd, -)
        PR_EXTRA_JSON=$(printf '%s\n' "$PR_EXTRA" | sed '/^$/d' | head -8 | sed 's/.*/"&"/' | paste -sd, -)
        section_summary "p2p_restore" "FAIL" \
            "\"birthday\":\"$PR_BDAY\",\"synced\":${PR_SYNCED:-false},\"uncovered_below\":${PR_UNC:-null},\"clamped\":${PR_CLAMPED},\"txs\":$PR_N,\"ref_set\":$PR_NREF,\"hidden\":$PR_NHID,\"missing\":[${PR_MISS_JSON}],\"extra\":[${PR_EXTRA_JSON}],\"restore_ms\":${PR_RMS},\"sync_ms\":${PR_MS},\"fail\":\"disagreement\""
        rm -f "${PR_TMP}".*
        return 1
    fi

    printf '%s: p2p_restore: PASS — the product-path P2P restore (restore --xpub --birthday %s + sync) equals the fast_restore Electrum set (%s txid(s)); synced=true, uncovered_below unset, no scan below the stored headers; restore %s ms, sync %s ms (recorded)\n' \
        "$SUITE" "$PR_BDAY" "$PR_N" "$PR_RMS" "$PR_MS"
    section_summary "p2p_restore" "PASS" \
        "\"birthday\":\"$PR_BDAY\",\"tip\":${PR_TIP:-null},\"txs\":$PR_N,\"ref_set\":$PR_NREF,\"hidden\":$PR_NHID,\"uncovered_below\":null,\"clamped\":false,\"restore_ms\":${PR_RMS},\"sync_ms\":${PR_MS}"
    rm -f "${PR_TMP}".*
    return 0
}

# --- selftest: fast_restore against a stub rl-cli (no network, no build) ----
# Card P4-A1-4 decision 4 (the pattern from mainnet-spend's selftest): the
# stub rl-cli (python3) answers restore/balance/history from STUB_* env
# vars; the section's fixtures are a verified section-6 report and a
# verified birthday P2P reference (1,000,000 sats, real_txs 5 = 3 real +
# 2 bloom FPs -> a 3-txid reference set, from 1,464,000). P4F-17: the
# stub restore also persists a throwaway wallet db so the per-utxo
# spent-state check runs; STUB_UTXOS_SPENT marks rows as spent.
# P4F-17-F1: the stub persists under main/wallets (the real
# Chain::Mainnet layout the section reads), case 13 pins the
# set-gated verdict with an equal-count substitution, and case 14
# pins the spent-by-hidden-tx expectation the live run found.

selftest_fast_restore() {
    if ! command -v python3 >/dev/null 2>&1; then
        fail_top "--selftest requires python3 (for the stub rl-cli)"
    fi
    printf '%s: selftest: fast_restore section against a stub rl-cli (no network, no build)\n' "$SUITE"

    ST="$WORK/selftest"
    mkdir -p "$ST"

    # 64-hex display-order txids (the stub writes them to its wallet db in
    # stored/internal byte order, which the section's checker reverses).
    SA="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    SB="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    SC="cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
    SD="dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
    SX="eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
    SY="ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
    SH="8d17616744fc3e1f3ac4b93693806630739c0898882345bd356da65141ca9c07"

    printf '{"electrum_match":true,"addresses":["Rstub"],"balance_sats":1000000,"txs_found":3,"details":{"range":{"from":1464000,"to":1465000}}}' \
        > "$ST/watch-report.json"
    printf '{"electrum_match":true,"balance_sats":1000000,"txs_found":5,"bloom":{"fp_observed":2},"details":{"range":{"from":1464000,"to":1465000},"real_txs":["%s","%s","%s","%s","%s"],"fp_txs":[{"txid":"%s"},{"txid":"%s"}],"utxos_consumed":[]}}' \
        "$SA" "$SB" "$SC" "$SX" "$SY" "$SX" "$SY" > "$ST/birth.out"
    printf '{"electrum_match":true,"balance_sats":1000000,"txs_found":5,"bloom":{"fp_observed":2},"details":{"range":{"from":1464000,"to":1465000},"real_txs":["%s","%s","%s","%s","%s"],"fp_txs":[{"txid":"%s"},{"txid":"%s"}],"hidden_expected":[{"txid":"%s","height":1466251,"type":7}],"utxos_consumed":[]}}' \
        "$SA" "$SB" "$SC" "$SX" "$SY" "$SX" "$SY" "$SH" > "$ST/birth_hidden.json"
    printf '{"electrum_match":true,"balance_sats":1000000,"txs_found":5,"bloom":{"fp_observed":2},"details":{"range":{"from":1464000,"to":1465000},"real_txs":["%s","%s","%s","%s","%s"],"fp_txs":[{"txid":"%s"},{"txid":"%s"}],"utxos_consumed":[{"txid":"%s","n":0}]}}' \
        "$SA" "$SB" "$SC" "$SX" "$SY" "$SX" "$SY" "$SA" > "$ST/birth_consumed.json"
    printf '{"ok":true,"transactions":[{"txid":"%s","height":1464100,"timestamp":0,"status":"confirmed","net_sats":100},{"txid":"%s","height":1464200,"timestamp":0,"status":"confirmed","net_sats":200},{"txid":"%s","height":1464300,"timestamp":0,"status":"confirmed","net_sats":700000}]}' \
        "$SA" "$SB" "$SC" > "$ST/hist.json"
    printf '{"ok":true,"transactions":[{"txid":"%s","height":1464100,"timestamp":0,"status":"confirmed","net_sats":100},{"txid":"%s","height":1464200,"timestamp":0,"status":"confirmed","net_sats":200},{"txid":"%s","height":1464300,"timestamp":0,"status":"confirmed","net_sats":700000},{"txid":"%s","height":1464400,"timestamp":0,"status":"confirmed","net_sats":-100}]}' \
        "$SA" "$SB" "$SC" "$SD" > "$ST/hist4.json"
    printf '{"ok":true,"transactions":[{"txid":"%s","height":1464100,"timestamp":0,"status":"confirmed","net_sats":100},{"txid":"%s","height":1464200,"timestamp":0,"status":"confirmed","net_sats":200},{"txid":"%s","height":1464300,"timestamp":0,"status":"confirmed","net_sats":700000},{"txid":"%s","height":1464500,"timestamp":0,"status":"confirmed","net_sats":-100}]}' \
        "$SA" "$SB" "$SC" "$SH" > "$ST/hist_hidden.json"
    # P4F-17-F1 (F1): the equal-count substitution — SA, SB kept, SC
    # replaced by SD (same 3 rows, same net total as hist.json's 1000000).
    printf '{"ok":true,"transactions":[{"txid":"%s","height":1464100,"timestamp":0,"status":"confirmed","net_sats":100},{"txid":"%s","height":1464200,"timestamp":0,"status":"confirmed","net_sats":200},{"txid":"%s","height":1464300,"timestamp":0,"status":"confirmed","net_sats":999700}]}' \
        "$SA" "$SB" "$SD" > "$ST/hist_sub.json"

    cat > "$ST/rl-cli" <<'STUB'
#!/usr/bin/env python3
"""Selftest stub rl-cli: scripted restore/balance/history/create/asset,
no network (P6-A2l added create/asset for asset_resolve).
restore also persists a throwaway wallet db (P4F-17: the section's
per-utxo spent-state check reads it); rows come from the history file,
and STUB_UTXOS_SPENT ("TXID:N ..." space-separated) marks rows spent."""
import json
import os
import sqlite3
import sys
import time

a = sys.argv[1:]
# P6-X67 (P6-X58 review C2): with STUB_TRACE_SEEN set, every restore or
# sync that sees RL_SCAN_TRACE in its environment is written down there;
# the p2p_restore selftest exports the trace and asserts nothing was.
if os.environ.get("STUB_TRACE_SEEN") and "RL_SCAN_TRACE" in os.environ:
    for _sub in ("restore", "sync"):
        if _sub in a:
            with open(os.environ["STUB_TRACE_SEEN"], "a") as _fh:
                _fh.write(_sub + "\n")
# P6-X32: the real rl-cli (rl-core, P6-V09) refuses a create or restore
# whose RL_VAULT_PASSWORD breaks the new-password rule (12+ characters with
# upper case, lower case, a digit and a special character). The stub
# enforces the same checklist, so a non-compliant throwaway_pw goes red in
# this selftest instead of at the live gate (the P6-G preflight, 11-26,
# found the old lower-case hex passwords refused).
if "create" in a or "restore" in a:
    pw = os.environ.get("RL_VAULT_PASSWORD", "")
    if not (len(pw) >= 12
            and any(c.isupper() for c in pw)
            and any(c.islower() for c in pw)
            and any(c.isdigit() for c in pw)
            and any(not (c.isalnum() or c.isspace()) for c in pw)):
        print("stub rl-cli: weak password (the P6-V09 new-password rule)",
              file=sys.stderr)
        sys.exit(1)
if "restore" in a:
    time.sleep(int(os.environ.get("STUB_RESTORE_MS", "0")) / 1000.0)
    if os.environ.get("STUB_RESTORE_EXIT", "0") != "0":
        sys.exit(int(os.environ["STUB_RESTORE_EXIT"]))
    print(json.dumps({"ok": True, "name": "main", "warnings": []}))
    if "--data-dir" in a:
        dd = a[a.index("--data-dir") + 1]
        # P4F-17-F1 (F3): the real mainnet layout is <data>/main/wallets/
        # <name>.sqlite (Chain::Mainnet.name() == "main"); the stub mirrors
        # the section's FR_DB, which reads the same path.
        wallets = os.path.join(dd, "main", "wallets")
        os.makedirs(wallets, exist_ok=True)
        con = sqlite3.connect(os.path.join(wallets, "main.sqlite"))
        con.execute("CREATE TABLE IF NOT EXISTS utxos ("
                    "txid BLOB NOT NULL, vout INTEGER NOT NULL, "
                    "spent_by_txid BLOB, PRIMARY KEY (txid, vout))")
        con.execute("DELETE FROM utxos")
        spent = set()
        for tok in os.environ.get("STUB_UTXOS_SPENT", "").split():
            t, _, n = tok.partition(":")
            spent.add((t, int(n or 0)))
        # P4F-17-F1: "OUTTX:N:HIDDENTX" — outpoint OUTTX:N is spent by the
        # hidden-type tx HIDDENTX (the spent_by_txid blob carries its real
        # txid, stored/internal byte order).
        hidden_spent = {}
        for tok in os.environ.get("STUB_HIDDEN_SPENT", "").split():
            o, _, rest = tok.partition(":")
            v, _, h = rest.partition(":")
            hidden_spent[(o, int(v or 0))] = h
        hist_file = os.environ.get("STUB_HIST_FILE")
        if hist_file and os.path.exists(hist_file):
            with open(hist_file) as hf:
                for row in json.load(hf)["transactions"]:
                    txid = row["txid"]
                    if len(txid) != 64:
                        continue
                    blob = bytes.fromhex(txid)[::-1]  # stored/internal order
                    if (txid, 0) in hidden_spent:
                        spender = bytes.fromhex(hidden_spent[(txid, 0)])[::-1]
                        con.execute("INSERT INTO utxos VALUES (?, 0, ?)",
                                    (blob, spender))
                    elif (txid, 0) in spent:
                        con.execute("INSERT INTO utxos VALUES (?, 0, ?)",
                                    (blob, b"\x01" * 32))
                    else:
                        con.execute("INSERT INTO utxos VALUES (?, 0, NULL)",
                                    (blob,))
        con.commit()
        con.close()
elif "balance" in a:
    b = int(os.environ.get("STUB_BAL_SATS", "0"))
    print(json.dumps({"ok": True, "confirmed_sats": b, "unconfirmed_sats": 0,
                      "future_locked_sats": 0}))
elif "sync" in a:
    # p2p_restore's sync (P5-FX-016c): steady by default; STUB_SYNC_MS
    # simulates the wall time (the section records it), STUB_SYNC_EXIT != 0
    # simulates a hard error (no JSON — the hang-guard shape; one stderr
    # line so the kept sync.err, P6-A2l, is non-empty). P6-A2p:
    # STUB_SYNC_NOTSYNCED=1 emits a synced=false object, and
    # STUB_SYNC_TRACE=1 prints the stderr phase lines the new_wallet
    # section parses (gated, so the other sections' stub runs are
    # unchanged).
    time.sleep(int(os.environ.get("STUB_SYNC_MS", "0")) / 1000.0)
    if os.environ.get("STUB_SYNC_EXIT", "0") != "0":
        print("stub sync: simulated failure, exit %s"
              % os.environ["STUB_SYNC_EXIT"], file=sys.stderr)
        sys.exit(int(os.environ["STUB_SYNC_EXIT"]))
    if os.environ.get("STUB_SYNC_NOTSYNCED") == "1":
        print(json.dumps({"ok": True, "synced": False, "phase": "DownloadingHeaders",
                          "height": 1460000, "target_height": 1465000, "peers": 3,
                          "eta_secs": None, "uncovered_below": None,
                          "tip_height": 1465000, "tip_hash": "00" * 32,
                          "tip_chainlocked": True, "assets_resolved": 0,
                          "scanned_height": None, "tip_agreed": False,
                          "phase_error": None}))
        sys.exit(0)
    if os.environ.get("STUB_SYNC_TRACE") == "1":
        for _l in (
            "live: pass 1: handshaking 2 peers",
            "live scan: peer up 10.1.2.3:10226",
            "live scan: peer up 10.4.5.6:10226",
            "TRACE batch peer=0 phase=0 b=0 n=58 lo=1464942 hi=1465000",
            "mempool: quiet after 3.0s — confirming rescan",
            "live mempool: settled after 6.0s, 0 events",
        ):
            print(_l, file=sys.stderr)
    # P6-X67: p2p_restore's below-the-store cases print one product line
    # (the rl-spv refusal or the rl-core gate hold) on stderr.
    if os.environ.get("STUB_SYNC_STDERR"):
        print(os.environ["STUB_SYNC_STDERR"], file=sys.stderr)
    print(json.dumps({"ok": True, "synced": True, "phase": "SteadyState",
                      "height": 1465000, "target_height": 1465000, "peers": 3,
                      "eta_secs": None, "uncovered_below": None,
                      "tip_height": 1465000, "tip_hash": "00" * 32,
                      "tip_chainlocked": True, "assets_resolved": 0,
                      "scanned_height": 1465000, "tip_agreed": True,
                      "phase_error": None}))
elif "create" in a:
    # asset_resolve's throwaway wallet (P6-A2l): --json .ok == true.
    if os.environ.get("STUB_CREATE_EXIT", "0") != "0":
        sys.exit(int(os.environ["STUB_CREATE_EXIT"]))
    print(json.dumps({"ok": True, "name": "main", "warnings": []}))
elif "asset" in a:
    # asset_resolve's Electrum rung (P6-A2l): the source/name/decimals the
    # section asserts come from STUB_ASSET_* (default = the suite asset,
    # verified).
    if os.environ.get("STUB_ASSET_EXIT", "0") != "0":
        sys.exit(int(os.environ["STUB_ASSET_EXIT"]))
    print(json.dumps({"ok": True,
                      "name": os.environ.get("STUB_ASSET_NAME", "RAPTOR_LITE"),
                      "decimals": int(os.environ.get("STUB_ASSET_DEC", "8")),
                      "source": os.environ.get("STUB_ASSET_SRC", "verified"),
                      "height": 1464619}))
elif "history" in a:
    with open(os.environ["STUB_HIST_FILE"]) as f:
        sys.stdout.write(f.read() + "\n")
elif "create" in a:
    # P6-A2p: the new_wallet section's wallet create. STUB_CREATE_EXIT != 0
    # simulates a hard error (no JSON).
    if os.environ.get("STUB_CREATE_EXIT", "0") != "0":
        sys.exit(int(os.environ["STUB_CREATE_EXIT"]))
    print(json.dumps({"ok": True, "name": "main", "warnings": []}))
else:
    print("stub rl-cli: unknown command", file=sys.stderr)
    sys.exit(2)
STUB
    chmod +x "$ST/rl-cli"

    printf 'RL_TEST_WALLET=stub\nRL_TEST_PASSWORD=stub\nRL_TEST_XPUB=xpubSTUB00000000000000000000000000000000000000000000\nRL_TEST_BIRTH=1464000\n' \
        > "$ST/mainnet.env"

    # Point the section at the fixtures (same-shell globals; a real run
    # never reaches this code).
    BIN_RLCLI="$ST/rl-cli"
    BIN_RLCLI_RELEASE="$ST/rl-cli"
    TEST_ENV="$ST/mainnet.env"
    STUB_HIST_FILE="$ST/hist.json"
    STUB_BAL_SATS=1000000
    STUB_RESTORE_MS=0
    STUB_RESTORE_EXIT=0
    export STUB_HIST_FILE STUB_BAL_SATS STUB_RESTORE_MS STUB_RESTORE_EXIT STUB_UTXOS_SPENT STUB_HIDDEN_SPENT

    FR_FAILS=0
    STUB_UTXOS_SPENT=""
    STUB_HIDDEN_SPENT=""
    st_ok() {
        # $1 = case name, $2 = actual rc, $3 = expected rc, $4 = grep
        # pattern (empty = none), $5 = output file
        if [ "$2" != "$3" ]; then
            printf '%s: selftest: FAIL — %s (rc %s, want %s)\n' "$SUITE" "$1" "$2" "$3" >&2
            FR_FAILS=$(( FR_FAILS + 1 ))
            return
        fi
        if [ -n "$4" ] && ! grep -q -- "$4" "$5"; then
            printf '%s: selftest: FAIL — %s (pattern %s not in output)\n' "$SUITE" "$1" "$4" >&2
            sed 's/^/  /' "$5" >&2
            FR_FAILS=$(( FR_FAILS + 1 ))
        fi
    }

    # 1. match -> PASS, time recorded in the JSON summary
    FR_WORK="$ST/c1"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "match -> PASS" "$?" 0 '"status":"PASS"' "$FR_WORK/out"

    # 2. disagreement (balance differs) -> FAIL, both views printed
    FR_WORK="$ST/c2"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    STUB_BAL_SATS=999999
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "disagreement -> FAIL" "$?" 1 'disagrees' "$FR_WORK/out"
    st_ok "disagreement prints both views" 0 0 '999999' "$FR_WORK/out"
    st_ok "disagreement prints the P2P view" 0 0 'p2p view' "$FR_WORK/out"
    STUB_BAL_SATS=1000000

    # 3. over the target under --nightly -> PASS with over_budget:true (soft
    #    target: --nightly no longer changes pass or fail)
    FR_WORK="$ST/c3"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    FAST_BUDGET_MS=2000
    NIGHTLY=1
    STUB_RESTORE_MS=4000
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "over the target under --nightly -> PASS (recorded)" "$?" 0 '"over_budget":true' "$FR_WORK/out"

    # 4. over the target WITHOUT --nightly -> PASS (the same recorded shape,
    #    soft target either way)
    FR_WORK="$ST/c4"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    FAST_BUDGET_MS=2000
    NIGHTLY=0
    STUB_RESTORE_MS=4000
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "over the target without --nightly -> PASS" "$?" 0 'not enforced' "$FR_WORK/out"
    FAST_BUDGET_MS=30000
    STUB_RESTORE_MS=0

    # 5. no section-6 report -> documented SKIP
    FR_WORK="$ST/c5"
    mkdir -p "$FR_WORK"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "no section-6 report -> SKIP" "$?" 0 'SKIP' "$FR_WORK/out"

    # 6. env file absent -> recorded note, PASS (the birthday pattern)
    FR_WORK="$ST/c6"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    TEST_ENV="$ST/absent.env"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "env file absent -> note, PASS" "$?" 0 'env file absent' "$FR_WORK/out"
    TEST_ENV="$ST/mainnet.env"

    # 7. restore hard error -> FAIL
    FR_WORK="$ST/c7"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    STUB_RESTORE_EXIT=7
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "restore hard error -> FAIL" "$?" 1 'hard error' "$FR_WORK/out"
    STUB_RESTORE_EXIT=0

    # 8. txid-set disagreement: the reference set is real_txs minus the
    #    FPs (3 txids); hist4 carries a 4th (SD) -> extra in the restore
    #    -> FAIL (a regression to the old count comparison would also
    #    fail this case, so the set semantics are pinned)
    FR_WORK="$ST/c8"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist4.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist4.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "txid-set extra (fp arithmetic) -> FAIL" "$?" 1 'extra in the restore' "$FR_WORK/out"
    STUB_HIST_FILE="$ST/hist.json"

    # 9. hidden tx in the reference set: the P2P reference has 1 hidden tx
    #    (found 5 - FP 2 + hidden 1 = 4-txid set); a history carrying the
    #    hidden txid matches -> PASS (a regression dropping the hidden set
    #    term would fail this case)
    FR_WORK="$ST/c9"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$FR_WORK/"
    cp "$ST/birth_hidden.json" "$FR_WORK/birth.out"
    cp "$ST/hist_hidden.json" "$FR_WORK/hist.json"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "hidden-tx set (match) -> PASS" "$?" 0 '"status":"PASS"' "$FR_WORK/out"

    # 10. hidden tx missing: same 4-txid reference set, but the history
    #     lacks the hidden txid -> missing from the restore -> FAIL
    FR_WORK="$ST/c10"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$FR_WORK/"
    cp "$ST/birth_hidden.json" "$FR_WORK/birth.out"
    cp "$ST/hist.json" "$FR_WORK/hist.json"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "hidden tx missing -> FAIL" "$?" 1 'missing from the restore' "$FR_WORK/out"
    STUB_HIST_FILE="$ST/hist.json"

    # 11. per-utxo spent state agrees: the scan consumed utxo SA:0 (in
    #     utxos_consumed) and the restored wallet persists SA as spent ->
    #     PASS (a regression leaving the spent flag stale would fail this)
    FR_WORK="$ST/c11"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth_consumed.json" "$ST/hist.json" "$FR_WORK/"
    cp "$ST/birth_consumed.json" "$FR_WORK/birth.out"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    STUB_UTXOS_SPENT="$SA:0"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "utxo spent state (match) -> PASS" "$?" 0 '"status":"PASS"' "$FR_WORK/out"
    STUB_UTXOS_SPENT=""

    # 12. per-utxo spent state disagrees: the scan consumed utxo SA:0 but
    #     the wallet persists SA as unspent -> FAIL naming the utxo
    FR_WORK="$ST/c12"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth_consumed.json" "$ST/hist.json" "$FR_WORK/"
    cp "$ST/birth_consumed.json" "$FR_WORK/birth.out"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "utxo spent state (mismatch) -> FAIL" "$?" 1 'utxo spent-state disagreements' "$FR_WORK/out"

    # 13. txid-set substitution at EQUAL counts (finding 034's exact case,
    #     P4F-17-F1 F1): history {SA, SB, SD} vs reference {SA, SB, SC} —
    #     3 history rows vs 3 ref txids, equal balance. A regression to the
    #     old count comparison passes this; only the set diff names SD as
    #     extra and SC as missing. Case 8 fails under both oracles; this
    #     one fails only under the set oracle, so the set-gated verdict is
    #     pinned.
    FR_WORK="$ST/c13"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$ST/birth.out" "$ST/hist_sub.json" "$FR_WORK/"
    STUB_HIST_FILE="$FR_WORK/hist_sub.json"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "txid-set substitution (equal counts) -> FAIL" "$?" 1 'extra in the restore' "$FR_WORK/out"
    if ! grep -A1 -- 'extra in the restore' "$FR_WORK/out" | grep -q "$SD"; then
        printf '%s: selftest: FAIL — substitution: SD not named as extra in the restore\n' "$SUITE" >&2
        FR_FAILS=$(( FR_FAILS + 1 ))
    fi
    if ! grep -A1 -- 'missing from the restore' "$FR_WORK/out" | grep -q "$SC"; then
        printf '%s: selftest: FAIL — substitution: SC not named as missing from the restore\n' "$SUITE" >&2
        FR_FAILS=$(( FR_FAILS + 1 ))
    fi
    STUB_HIST_FILE="$ST/hist.json"

    # 14. per-utxo spent state via a HIDDEN-type tx (P4F-17-F1, live run
    #     11-09 found the real case): the wallet marks SA:0 spent by SH
    #     (the hidden txid in birth_hidden's reference set); the P2P scan
    #     structurally cannot deliver type-7, so SA:0 is NOT in
    #     utxos_consumed — expected divergence, PASS. A regression treating
    #     every wallet-spent/scan-unconsumed row as a disagreement would
    #     FAIL this case.
    FR_WORK="$ST/c14"
    mkdir -p "$FR_WORK"
    cp "$ST/watch-report.json" "$FR_WORK/"
    cp "$ST/birth_hidden.json" "$FR_WORK/birth.out"
    cp "$ST/hist_hidden.json" "$FR_WORK/hist.json"
    STUB_HIST_FILE="$FR_WORK/hist.json"
    STUB_HIDDEN_SPENT="$SA:0:$SH"
    section_fast_restore > "$FR_WORK/out" 2>&1
    st_ok "utxo spent by hidden tx (expected) -> PASS" "$?" 0 'hidden-type tx' "$FR_WORK/out"
    STUB_HIDDEN_SPENT=""

    if [ "$FR_FAILS" -gt 0 ]; then
        printf '%s: selftest: FAIL — %s check(s) failed\n' "$SUITE" "$FR_FAILS" >&2
        return 1
    fi
    printf '%s: selftest: PASS — fast_restore section (14 cases: match, balance disagreement, txid-set extra, txid-set substitution (equal counts), hidden-tx set (match + missing), utxo spent state (match + mismatch + spent-by-hidden), over-target recorded ±nightly, no report, no env, hard error)\n' "$SUITE"
    return 0
}

# --- selftest: p2p_restore against the same stub (no network, no build) ----
# Fable 028 item 3 (P5-FX-016c), the two card scenarios: the restored
# history's txid set equals the fast_restore set -> PASS; a missing txid ->
# FAIL. P5-FX-016h (RESTORE-Rb F1) adds a third: the reference holds a
# hidden-type txid (v3 type>5) the restore lacks -> PASS with the
# expected-missing line. P6-X67 adds four: a caller's RL_SCAN_TRACE never
# reaches the restore/sync; rl-spv's below-the-store refusal -> FAIL; the
# coverage gate's hold line -> PASS (counted); and both product texts are
# pinned in the sources. The stub rl-cli (built by selftest_fast_restore
# above) answers sync/history from STUB_* env; PR_BDAY presets the birthday
# month so the section needs no node RPC.
selftest_p2p_restore() {
    STP=
    RC=
    PR_FAILS=0

    # stp_ok NAME GOT_RC WANT_RC: the exit code must match.
    stp_ok() {
        STP_NAME=$1; STP_RCV=$2; STP_WNT=$3
        if [ "$STP_RCV" != "$STP_WNT" ]; then
            printf '%s: selftest p2p_restore: %s — exit %s, want %s\n' "$SUITE" "$STP_NAME" "$STP_RCV" "$STP_WNT" >&2
            PR_FAILS=$((PR_FAILS+1))
            return 1
        fi
        return 0
    }
    # stp_grep NAME PATTERN OUT: the marker line must appear in the output.
    stp_grep() {
        STP_NAME=$1; STP_PAT=$2; STP_OUT=$3
        if ! grep -q "$STP_PAT" "$STP_OUT"; then
            printf '%s: selftest p2p_restore: %s — missing marker: %s\n' "$SUITE" "$STP_NAME" "$STP_PAT" >&2
            PR_FAILS=$((PR_FAILS+1))
            return 1
        fi
        return 0
    }

    if [ ! -x "$ST/rl-cli" ] || [ ! -f "$ST/mainnet.env" ]; then
        printf '%s: selftest p2p_restore: FAIL — the fast_restore stub is missing (selftest_fast_restore did not run?)\n' "$SUITE" >&2
        return 1
    fi

    STP="$WORK/selftest-pr"
    mkdir -p "$STP"
    TXA=9f86d081884c7d659a2feaa0c257d256963659cf01fcd0b6223a26dac4f174c4
    TXB=55544433221100ffeeddccbbaa9988776655443322110099887766554433221100
    TXC=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    # The reference set, sorted (comm requires sorted inputs).
    printf '%s\n%s\n%s\n' "$TXA" "$TXB" "$TXC" | sort > "$STP/ref.txt"
    # The restore's history: the full set (matching) and the set with TXC
    # missing (the failing case).
    printf '{"transactions":[{"txid":"%s","amount":1000},{"txid":"%s","amount":2000},{"txid":"%s","amount":3000}]}\n' \
        "$TXA" "$TXB" "$TXC" > "$STP/hist-full.json"
    printf '{"transactions":[{"txid":"%s","amount":1000},{"txid":"%s","amount":2000}]}\n' \
        "$TXA" "$TXB" > "$STP/hist-missing.json"
    # Case 3 (RESTORE-Rb F1): one hidden-type txid in the reference, named
    # in the section-8 hidden set — the section drops it from the reference
    # before the comparison.
    TXH=deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef
    printf '%s\n%s\n%s\n%s\n' "$TXA" "$TXB" "$TXC" "$TXH" | sort > "$STP/ref-hid.txt"
    printf '%s\n' "$TXH" > "$STP/hid.txt"

    # Point the section at the stub + fixtures (same-shell globals; a real
    # run never reaches this code). PR_BDAY presets the birthday month so no
    # node RPC is needed.
    BIN_RLCLI="$ST/rl-cli"
    BIN_RLCLI_RELEASE="$ST/rl-cli"
    TEST_ENV="$ST/mainnet.env"
    PR_BDAY="2024-01"
    export PR_BDAY
    STUB_SYNC_MS=0
    STUB_SYNC_EXIT=0
    export STUB_SYNC_MS STUB_SYNC_EXIT
    STUB_HIST_FILE="$STP/hist-full.json"
    export STUB_HIST_FILE

    # Case 1: the restored set equals the fast_restore set -> PASS.
    PR_WORK="$STP/c1"
    mkdir -p "$PR_WORK"
    cp "$STP/ref.txt" "$PR_WORK/fast-restore.txids"
    section_p2p_restore > "$STP/c1.out" 2>&1
    RC=$?
    stp_ok "matching sets -> PASS" "$RC" 0
    stp_grep "matching sets -> PASS" '"status":"PASS"' "$STP/c1.out"
    stp_grep "matching sets -> PASS" 'no scan below the stored headers;' "$STP/c1.out"

    # Case 2: a txid missing from the restore -> FAIL.
    STUB_HIST_FILE="$STP/hist-missing.json"
    export STUB_HIST_FILE
    PR_WORK="$STP/c2"
    mkdir -p "$PR_WORK"
    cp "$STP/ref.txt" "$PR_WORK/fast-restore.txids"
    section_p2p_restore > "$STP/c2.out" 2>&1
    RC=$?
    stp_ok "missing txid -> FAIL" "$RC" 1
    stp_grep "missing txid -> FAIL" 'missing from the restore' "$STP/c2.out"

    # Case 3 (RESTORE-Rb F1): the reference holds a hidden-type txid the
    # restore lacks -> PASS with the expected-missing line (the section-8
    # hidden set names it; the restored history is the full A/B/C set).
    STUB_HIST_FILE="$STP/hist-full.json"
    export STUB_HIST_FILE
    PR_WORK="$STP/c3"
    mkdir -p "$PR_WORK"
    cp "$STP/ref-hid.txt" "$PR_WORK/fast-restore.txids"
    cp "$STP/hid.txt" "$PR_WORK/fast-restore.hid"
    section_p2p_restore > "$STP/c3.out" 2>&1
    RC=$?
    stp_ok "hidden-type tx expected missing -> PASS" "$RC" 0
    stp_grep "hidden-type tx expected missing -> PASS" '"status":"PASS"' "$STP/c3.out"
    stp_grep "hidden-type tx expected missing -> PASS" \
        'hidden-type tx(s) (v3 type>5) expected missing' "$STP/c3.out"

    # Case 4 (P6-X67, P6-X58 review C2): an RL_SCAN_TRACE exported by the
    # caller never reaches the restore or the sync (env -u). First a control
    # that the stub does write it down when the trace reaches it, so the
    # empty file below is not vacuous.
    rm -f "$STP/trace-ctl" "$STP/trace-seen"
    RL_SCAN_TRACE=1 STUB_TRACE_SEEN="$STP/trace-ctl" "$ST/rl-cli" sync --json > /dev/null 2>&1
    if ! grep -qx 'sync' "$STP/trace-ctl" 2>/dev/null; then
        printf '%s: selftest p2p_restore: caller trace -> not passed on — control: the stub did not record a trace it saw\n' "$SUITE" >&2
        PR_FAILS=$((PR_FAILS+1))
    fi
    RL_SCAN_TRACE=1
    STUB_TRACE_SEEN="$STP/trace-seen"
    export RL_SCAN_TRACE STUB_TRACE_SEEN
    PR_WORK="$STP/c4"
    mkdir -p "$PR_WORK"
    cp "$STP/ref.txt" "$PR_WORK/fast-restore.txids"
    section_p2p_restore > "$STP/c4.out" 2>&1
    RC=$?
    unset RL_SCAN_TRACE STUB_TRACE_SEEN
    stp_ok "caller trace -> not passed on" "$RC" 0
    if [ -s "$STP/trace-seen" ]; then
        printf '%s: selftest p2p_restore: caller trace -> not passed on — RL_SCAN_TRACE reached: %s\n' \
            "$SUITE" "$(tr '\n' ' ' < "$STP/trace-seen")" >&2
        PR_FAILS=$((PR_FAILS+1))
    fi

    # Case 5 (P6-X67, P6-X58 review C1): rl-spv's refusal of a scan start
    # below the stored headers (the finding-016 class since P6-X34) in the
    # sync's stderr -> FAIL, "clamped":true, the line printed.
    STUB_SYNC_STDERR="live scan: scan: scan start 1440000 is below the stored headers (base 1460000): history below 1460000 is not scanned yet"
    export STUB_SYNC_STDERR
    PR_WORK="$STP/c5"
    mkdir -p "$PR_WORK"
    cp "$STP/ref.txt" "$PR_WORK/fast-restore.txids"
    section_p2p_restore > "$STP/c5.out" 2>&1
    RC=$?
    stp_ok "scan refused below the stored headers -> FAIL" "$RC" 1
    stp_grep "scan refused below the stored headers -> FAIL" \
        'a scan started below the stored headers (finding 016' "$STP/c5.out"
    stp_grep "scan refused below the stored headers -> FAIL" '"clamped":true' "$STP/c5.out"

    # Case 6 (P6-X67): the coverage gate's hold line (the store is being
    # extended down first) is the gate working -> PASS, counted.
    STUB_SYNC_STDERR="spv: scan start 1440000 is below the stored headers (base 1460000): the store is being extended down first — history below 1460000 is not scanned yet"
    export STUB_SYNC_STDERR
    PR_WORK="$STP/c6"
    mkdir -p "$PR_WORK"
    cp "$STP/ref.txt" "$PR_WORK/fast-restore.txids"
    section_p2p_restore > "$STP/c6.out" 2>&1
    RC=$?
    unset STUB_SYNC_STDERR
    stp_ok "coverage-gate hold -> PASS" "$RC" 0
    stp_grep "coverage-gate hold -> PASS" '"status":"PASS"' "$STP/c6.out"
    stp_grep "coverage-gate hold -> PASS" 'the coverage gate held the scan 1 time(s)' "$STP/c6.out"

    # Case 7 (P6-X67): the two product texts cases 5-6 stand for are still
    # the product's words, so the check cannot go blind again the way
    # "predates the stored chain" did (P6-X58 review C1: pin the string).
    STP_SPV_LIVE="crates/rl-spv/src/live/mod.rs"
    STP_CORE_SPV="crates/rl-core/src/spv.rs"
    if grep 'scan start {start} is below the stored headers (base {base}): ' "$STP_SPV_LIVE" 2>/dev/null \
            | grep -qv 'extended down first' \
        && grep -q 'history below {base} is not scanned yet' "$STP_SPV_LIVE" 2>/dev/null \
        && grep -q 'is below the stored headers (base {base}): the store is being extended down first' "$STP_CORE_SPV" 2>/dev/null; then
        :
    else
        printf '%s: selftest p2p_restore: product texts pinned — %s no longer prints the refusal "scan start {start} is below the stored headers (base {base}): … history below {base} is not scanned yet", or %s no longer marks its hold "the store is being extended down first": update the below-the-store check in section_p2p_restore\n' \
            "$SUITE" "$STP_SPV_LIVE" "$STP_CORE_SPV" >&2
        PR_FAILS=$((PR_FAILS+1))
    fi

    if [ "$PR_FAILS" -gt 0 ]; then
        printf '%s: selftest: p2p_restore scenarios FAILED (%s case(s))\n' "$SUITE" "$PR_FAILS" >&2
        return 1
    fi
    printf '%s: selftest: p2p_restore scenarios PASS\n' "$SUITE"
}

# --- selftest: asset_resolve against the same stub (no network, no build) --
# P6-A2l: the log-keep behaviour on a non-zero sync exit (P5-G: the 1800 s
# hang guard left sync.err deleted and the cause unknown). Three cases:
# (1) sync ok + resolve verified -> PASS, the keep dir stays empty;
# (2) sync exit 124 (the hang-guard shape) + resolve verified -> PASS
#     (resolve is the oracle) AND sync.out/sync.err are kept in a printed
#     subdir of ASR_LOG_KEEP, with the stderr tail printed;
# (3) sync ok + resolve source unverified -> FAIL (oracle mismatch).
# The keep dir is redirected into $WORK for the selftest (ASR_LOG_KEEP is
# re-pointed at the section) — it must never touch the real $HOME/.cache
# location.
selftest_asset_resolve() {
    SAR="$WORK/selftest-asr"
    mkdir -p "$SAR"
    printf '%s: selftest: asset_resolve section against the stub rl-cli (no network, no build)\n' "$SUITE"

    if [ ! -x "$ST/rl-cli" ]; then
        printf '%s: selftest asset_resolve: FAIL — the fast_restore stub is missing (selftest_fast_restore did not run?)\n' "$SUITE" >&2
        return 1
    fi

    # Point the section at the stub + a WORK-local keep dir (same-shell
    # globals; a real run never reaches this code).
    BIN_RLCLI="$ST/rl-cli"
    ASR_LOG_KEEP="$SAR/keep"
    mkdir -p "$ASR_LOG_KEEP"

    SAR_FAILS=0
    # sar_ok NAME GOT_RC WANT_RC: the exit code must match.
    sar_ok() {
        if [ "$2" != "$3" ]; then
            printf '%s: selftest asset_resolve: %s — exit %s, want %s\n' "$SUITE" "$1" "$2" "$3" >&2
            SAR_FAILS=$((SAR_FAILS+1))
            return 1
        fi
        return 0
    }
    # sar_grep NAME PATTERN OUT: the marker line must appear in the output.
    sar_grep() {
        if ! grep -q "$2" "$3"; then
            printf '%s: selftest asset_resolve: %s — missing marker: %s\n' "$SUITE" "$1" "$2" >&2
            SAR_FAILS=$((SAR_FAILS+1))
            return 1
        fi
        return 0
    }

    # Case 1: sync ok + resolve verified -> PASS; a clean sync must not
    # create any keep entry.
    STUB_SYNC_EXIT=0
    STUB_ASSET_SRC=verified STUB_ASSET_NAME=RAPTOR_LITE STUB_ASSET_DEC=8
    export STUB_SYNC_EXIT STUB_ASSET_SRC STUB_ASSET_NAME STUB_ASSET_DEC
    section_asset_resolve > "$SAR/c1.out" 2>&1
    RC=$?
    sar_ok "clean sync + verified -> PASS" "$RC" 0
    sar_grep "clean sync + verified -> PASS" '"status":"PASS"' "$SAR/c1.out"
    sar_grep "clean sync + verified -> PASS" 'sync: exit 0 synced=true tip 1465000' "$SAR/c1.out"
    NKEPT=$(find "$ASR_LOG_KEEP" -mindepth 1 | wc -l | tr -d ' ')
    if [ "$NKEPT" != "0" ]; then
        printf '%s: selftest asset_resolve: clean sync must not create keep entries (found %s)\n' "$SUITE" "$NKEPT" >&2
        SAR_FAILS=$((SAR_FAILS+1))
    fi

    # Case 2: sync exit 124 (the hang guard) + resolve verified -> PASS,
    # and the keep dir gets both files (the stderr one non-empty), with the
    # dir named and the tail printed.
    STUB_SYNC_EXIT=124
    export STUB_SYNC_EXIT
    section_asset_resolve > "$SAR/c2.out" 2>&1
    RC=$?
    sar_ok "hang guard + verified -> PASS" "$RC" 0
    sar_grep "hang guard + verified -> PASS" '"status":"PASS"' "$SAR/c2.out"
    sar_grep "hang guard + verified -> PASS" '"sync_exit":124' "$SAR/c2.out"
    sar_grep "hang guard + verified -> PASS" 'sync.out/sync.err kept in' "$SAR/c2.out"
    sar_grep "hang guard + verified -> PASS" 'last 30 lines of sync.err' "$SAR/c2.out"
    sar_grep "hang guard + verified -> PASS" 'stub sync: simulated failure, exit 124' "$SAR/c2.out"
    KEPT_ERR=$(find "$ASR_LOG_KEEP" -name sync.err | head -1)
    if [ -z "$KEPT_ERR" ] || [ ! -s "$KEPT_ERR" ]; then
        printf '%s: selftest asset_resolve: hang guard -> kept sync.err missing or empty (%s)\n' \
            "$SUITE" "${KEPT_ERR:-none}" >&2
        SAR_FAILS=$((SAR_FAILS+1))
    fi
    KEPT_OUT=$(find "$ASR_LOG_KEEP" -name sync.out | head -1)
    if [ -z "$KEPT_OUT" ] || [ ! -f "$KEPT_OUT" ]; then
        printf '%s: selftest asset_resolve: hang guard -> kept sync.out missing (%s)\n' \
            "$SUITE" "${KEPT_OUT:-none}" >&2
        SAR_FAILS=$((SAR_FAILS+1))
    fi

    # Case 3: sync ok + resolve source unverified -> FAIL (oracle mismatch).
    STUB_SYNC_EXIT=0
    STUB_ASSET_SRC=unverified
    export STUB_SYNC_EXIT STUB_ASSET_SRC
    section_asset_resolve > "$SAR/c3.out" 2>&1
    RC=$?
    sar_ok "unverified -> FAIL" "$RC" 1
    sar_grep "unverified -> FAIL" '"status":"FAIL"' "$SAR/c3.out"
    sar_grep "unverified -> FAIL" '"fail":"resolve mismatch"' "$SAR/c3.out"

    if [ "$SAR_FAILS" -gt 0 ]; then
        printf '%s: selftest: asset_resolve scenarios FAILED (%s check(s))\n' "$SUITE" "$SAR_FAILS" >&2
        return 1
    fi
    printf '%s: selftest: asset_resolve scenarios PASS (clean sync keeps nothing; hang guard keeps sync.out/sync.err; unverified -> FAIL)\n' "$SUITE"
}

# --- selftest: new_wallet against the same stub (no network, no build) ----
# P6-A2p: the section's parsing — the create+sync flow, the recorded-never-
# enforced budget verdict (NW_BUDGET_MS shrinks the target so the over-budget
# case needs a 0.4 s sleep, not 15 — the FAST_BUDGET_MS precedent), the
# blocks-scanned count (the first TRACE batch's n), the live-peer count, and
# the failure classifications (create hard error, sync hard error, not
# synced). The stub's sync emits its stderr phase lines only when
# STUB_SYNC_TRACE=1, so the other sections' stub runs are unchanged.
selftest_new_wallet() {
    if [ ! -x "$ST/rl-cli" ]; then
        printf '%s: selftest new_wallet: FAIL — the fast_restore stub is missing (selftest_fast_restore did not run?)\n' "$SUITE" >&2
        return 1
    fi
    printf '%s: selftest: new_wallet section against the stub rl-cli (no network, no build)\n' "$SUITE"
    NWST="$WORK/selftest-nw"
    mkdir -p "$NWST"
    NW_FAILS=0
    # nw_ok NAME GOT_RC WANT_RC / nw_grep NAME PATTERN OUT
    nw_ok() {
        if [ "$2" != "$3" ]; then
            printf '%s: selftest new_wallet: %s — exit %s, want %s\n' "$SUITE" "$1" "$2" "$3" >&2
            NW_FAILS=$((NW_FAILS+1))
        fi
    }
    nw_grep() {
        if ! grep -q -- "$2" "$3"; then
            printf '%s: selftest new_wallet: %s — missing marker: %s\n' "$SUITE" "$1" "$2" >&2
            sed 's/^/  /' "$3" >&2
            NW_FAILS=$((NW_FAILS+1))
        fi
    }

    # Point the section at the stub + the shrunk budget (same-shell globals;
    # a real run never reaches this code).
    BIN_RLCLI_RELEASE="$ST/rl-cli"
    NW_BUDGET_MS=100
    export NW_BUDGET_MS
    STUB_CREATE_EXIT=0
    STUB_SYNC_MS=0
    STUB_SYNC_EXIT=0
    STUB_SYNC_NOTSYNCED=0
    STUB_SYNC_TRACE=1
    export STUB_CREATE_EXIT STUB_SYNC_MS STUB_SYNC_EXIT STUB_SYNC_NOTSYNCED STUB_SYNC_TRACE

    # 1. happy path -> PASS; wall recorded; blocks scanned + live peers
    #    parsed from the stderr lines; over_budget false (0 ms < 100 ms).
    NWST_WORK="$NWST/c1"
    mkdir -p "$NWST_WORK"
    section_new_wallet > "$NWST_WORK/out" 2>&1
    nw_ok "happy path -> PASS" "$?" 0
    nw_grep "happy path -> PASS" '"status":"PASS"' "$NWST_WORK/out"
    nw_grep "happy path parses blocks_scanned" '"blocks_scanned":58' "$NWST_WORK/out"
    nw_grep "happy path parses live_peers" '"live_peers":2' "$NWST_WORK/out"
    nw_grep "happy path under target" '"over_budget":false' "$NWST_WORK/out"
    nw_grep "happy path prints the phase table" 'live scan: peer up 10.1.2.3:10226' "$NWST_WORK/out"

    # 2. over the (shrunk) target -> PASS with over_budget true: recorded,
    #    never enforced (the PLAN §2.3 sync rule, the owner, 11-07).
    NWST_WORK="$NWST/c2"
    mkdir -p "$NWST_WORK"
    STUB_SYNC_MS=400
    section_new_wallet > "$NWST_WORK/out" 2>&1
    nw_ok "over target -> PASS (not enforced)" "$?" 0
    nw_grep "over target -> PASS (not enforced)" '"over_budget":true' "$NWST_WORK/out"
    nw_grep "over target -> PASS (not enforced)" '"budget_enforced":false' "$NWST_WORK/out"
    STUB_SYNC_MS=0

    # 3. create hard error -> FAIL (no sync attempted).
    NWST_WORK="$NWST/c3"
    mkdir -p "$NWST_WORK"
    STUB_CREATE_EXIT=7
    section_new_wallet > "$NWST_WORK/out" 2>&1
    nw_ok "create hard error -> FAIL" "$?" 1
    nw_grep "create hard error -> FAIL" 'wallet create failed' "$NWST_WORK/out"
    STUB_CREATE_EXIT=0

    # 4. sync hard error (exit 7, no JSON) -> FAIL.
    NWST_WORK="$NWST/c4"
    mkdir -p "$NWST_WORK"
    STUB_SYNC_EXIT=7
    section_new_wallet > "$NWST_WORK/out" 2>&1
    nw_ok "sync hard error -> FAIL" "$?" 1
    nw_grep "sync hard error -> FAIL" 'hard error (exit 7, no JSON)' "$NWST_WORK/out"
    STUB_SYNC_EXIT=0

    # 5. not synced (valid JSON, synced=false) -> FAIL, not a hard error.
    NWST_WORK="$NWST/c5"
    mkdir -p "$NWST_WORK"
    STUB_SYNC_NOTSYNCED=1
    section_new_wallet > "$NWST_WORK/out" 2>&1
    nw_ok "not synced -> FAIL" "$?" 1
    nw_grep "not synced -> FAIL" '"reason":"not synced"' "$NWST_WORK/out"
    STUB_SYNC_NOTSYNCED=0

    if [ "$NW_FAILS" -gt 0 ]; then
        printf '%s: selftest: new_wallet scenarios FAILED (%s case(s))\n' "$SUITE" "$NW_FAILS" >&2
        return 1
    fi
    printf '%s: selftest: new_wallet scenarios PASS (5 cases: happy path + parsing, over target recorded-not-enforced, create hard error, sync hard error, not synced)\n' "$SUITE"
}

# --- selftest: sml ------------------------------------------------------------
# P6-W5a: the sml section's two sub-runs against a stub sml_probe (no
# network). The stub prints the JSON scripted via STUB_SML_FULL_JSON /
# STUB_SML_SNAP_JSON (selected by --from-snapshot) and exits with the
# scripted code. Covers: both sub-runs green (walk arithmetic asserted),
# a walk count that disagrees with height - walk_start, a fixture not
# below the target, the snapshot sub-run's roots failing, a missing
# fixture, and the full-list sub-run's roots failing.

selftest_sml() {
    SML_ST_DIR="$WORK/selftest-sml"
    mkdir -p "$SML_ST_DIR"
    cat > "$SML_ST_DIR/stub-sml" <<'PYEOF'
#!/usr/bin/env python3
"""Selftest stub sml_probe (P6-W5a): prints the scripted JSON for this
invocation (--from-snapshot selects the snapshot-sub-run pair) and exits
with the scripted code. No network."""
import os
import sys

a = sys.argv[1:]
if "--from-snapshot" in a:
    body = os.environ.get("STUB_SML_SNAP_JSON", "")
    code = int(os.environ.get("STUB_SML_SNAP_EXIT", "0"))
else:
    body = os.environ.get("STUB_SML_FULL_JSON", "")
    code = int(os.environ.get("STUB_SML_FULL_EXIT", "0"))
if body:
    print(body)
sys.exit(code)
PYEOF
    chmod +x "$SML_ST_DIR/stub-sml"

    SML_FAILS=0
    st_ok() {
        # $1 = case name, $2 = actual rc, $3 = expected rc, $4 = grep
        # pattern (empty = none), $5 = output file
        if [ "$2" != "$3" ]; then
            printf '%s: selftest: FAIL — %s (rc %s, want %s)\n' "$SUITE" "$1" "$2" "$3" >&2
            SML_FAILS=$(( SML_FAILS + 1 ))
            return
        fi
        if [ -n "$4" ] && ! grep -q -- "$4" "$5"; then
            printf '%s: selftest: FAIL — %s (pattern %s not in output)\n' "$SUITE" "$1" "$4" >&2
            sed 's/^/  /' "$5" >&2
            SML_FAILS=$(( SML_FAILS + 1 ))
        fi
    }

    # Scripted outputs. The fixture file itself is opaque to the stub — its
    # name just has to exist exactly once under SML_FIXTURE_DIR.
    SML_FULL_OK='{"height":1475000,"entries":1020,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":true,"quorum_root_ok":true,"ms":1000}'
    SML_SNAP_OK='{"height":1475000,"entries":1023,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":true,"quorum_root_ok":true,"snapshot_height":1460256,"walk_start":1474950,"walked":50,"ms":2000}'
    SML_SNAP_BADWALK='{"height":1475000,"entries":1023,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":true,"quorum_root_ok":true,"snapshot_height":1460256,"walk_start":1474950,"walked":49,"ms":2000}'
    SML_SNAP_STALE='{"height":1475000,"entries":1023,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":true,"quorum_root_ok":true,"snapshot_height":1475000,"walk_start":1474950,"walked":50,"ms":2000}'
    SML_SNAP_ROOTS='{"height":1475000,"entries":1023,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":false,"quorum_root_ok":true,"snapshot_height":1460256,"walk_start":1474950,"walked":50,"ms":2000}'
    SML_FULL_ROOTS='{"height":1475000,"entries":1020,"quorums_by_type":{"1":14,"2":14},"mn_root_ok":true,"quorum_root_ok":false,"ms":1000}'
    mkdir -p "$SML_ST_DIR/fixtures" "$SML_ST_DIR/fixtures-empty"
    echo x > "$SML_ST_DIR/fixtures/snapshot-1460256.bin"
    SML_FIXTURE_DIR="$SML_ST_DIR/fixtures"
    export SML_FIXTURE_DIR
    BIN_SML="$SML_ST_DIR/stub-sml"
    STUB_SML_SNAP_EXIT=0
    STUB_SML_FULL_EXIT=0
    export STUB_SML_FULL_JSON STUB_SML_SNAP_JSON STUB_SML_FULL_EXIT STUB_SML_SNAP_EXIT

    # 1. Both sub-runs green: section PASSes and records the walk arithmetic.
    SML_WORK="$SML_ST_DIR/c1"
    mkdir -p "$SML_WORK"
    STUB_SML_FULL_JSON="$SML_FULL_OK"
    STUB_SML_SNAP_JSON="$SML_SNAP_OK"
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "both sub-runs green -> PASS" "$?" 0 '"status":"PASS"' "$SML_WORK/out"
    st_ok "PASS records the walked blocks" 0 0 '"walked":50' "$SML_WORK/out"
    st_ok "PASS records the fixture height" 0 0 '"snapshot_height":1460256' "$SML_WORK/out"

    # 2. Walk arithmetic broken: walked != height - walk_start.
    SML_WORK="$SML_ST_DIR/c2"
    mkdir -p "$SML_WORK"
    STUB_SML_FULL_JSON="$SML_FULL_OK"
    STUB_SML_SNAP_JSON="$SML_SNAP_BADWALK"
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "walked 49 != height - walk_start -> FAIL" "$?" 1 'walk arithmetic' "$SML_WORK/out"

    # 3. Fixture not below the target (stale fixture).
    SML_WORK="$SML_ST_DIR/c3"
    mkdir -p "$SML_WORK"
    STUB_SML_SNAP_JSON="$SML_SNAP_STALE"
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "fixture at/above target -> FAIL" "$?" 1 'not below target' "$SML_WORK/out"

    # 4. Snapshot sub-run roots not verified (probe exits non-zero).
    SML_WORK="$SML_ST_DIR/c4"
    mkdir -p "$SML_WORK"
    STUB_SML_SNAP_JSON="$SML_SNAP_ROOTS"
    STUB_SML_SNAP_EXIT=1
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "snapshot roots false -> FAIL" "$?" 1 'roots not both verified' "$SML_WORK/out"
    STUB_SML_SNAP_EXIT=0
    STUB_SML_SNAP_JSON="$SML_SNAP_OK"

    # 5. Missing fixture (empty SML_FIXTURE_DIR).
    SML_WORK="$SML_ST_DIR/c5"
    mkdir -p "$SML_WORK"
    SML_FIXTURE_DIR="$SML_ST_DIR/fixtures-empty"
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "missing fixture -> FAIL" "$?" 1 'expected exactly one fixture' "$SML_WORK/out"
    SML_FIXTURE_DIR="$SML_ST_DIR/fixtures"

    # 6. Full-list sub-run roots not verified (probe exits non-zero).
    SML_WORK="$SML_ST_DIR/c6"
    mkdir -p "$SML_WORK"
    STUB_SML_FULL_JSON="$SML_FULL_ROOTS"
    STUB_SML_FULL_EXIT=1
    section_sml > "$SML_WORK/out" 2>&1
    st_ok "full-list roots false -> FAIL" "$?" 1 'full-list sub-run' "$SML_WORK/out"
    st_ok "full-list failure names the root check" 0 0 'roots not both verified' "$SML_WORK/out"

    if [ "$SML_FAILS" -ne 0 ]; then
        printf '%s: selftest: sml scenarios FAIL (%s case(s))\n' "$SUITE" "$SML_FAILS" >&2
        return 1
    fi
    printf '%s: selftest: sml scenarios PASS (6 cases: happy path + walk arithmetic, walk mismatch, stale fixture, snapshot roots fail, missing fixture, full-list roots fail)\n' "$SUITE"
}

# --- selftest: gap drift — BIRTH_GAP must track rl-wallet's DEFAULT_GAP ----
# P4-G-F13: fast_restore compares rl-cli's restore (rl-wallet's DEFAULT_GAP)
# against the section-6 birthday scan (BIRTH_GAP). A silent drift between the
# two gaps changes how far each side derives past the last used address, so
# the history row counts diverge and the comparison FAILs even though both
# runs are correct (gap 20 -> 33 rows vs the wallet's 34; P4-G-F10). Reading
# the constant straight out of gap.rs keeps this an assertion, not a copy —
# it also catches a signature change in gap.rs loudly instead of silently
# comparing against nothing.

selftest_gap_drift() {
    GAP_RS="crates/rl-wallet/src/keys/gap.rs"
    if [ ! -f "$GAP_RS" ]; then
        fail_top "--selftest gap drift: $GAP_RS not found (run the suite from the repo root)"
    fi
    DEFAULT_GAP=$(awk '$1=="pub" && $2=="const" && $3=="DEFAULT_GAP:" {gsub(/;/,"",$6); print $6}' "$GAP_RS")
    if [ -z "$DEFAULT_GAP" ]; then
        fail_top "--selftest gap drift: could not read DEFAULT_GAP from $GAP_RS (signature changed?)"
    fi
    if [ "$BIRTH_GAP" != "$DEFAULT_GAP" ]; then
        fail_top "--selftest gap drift: BIRTH_GAP=$BIRTH_GAP != rl-wallet DEFAULT_GAP=$DEFAULT_GAP ($GAP_RS) — the birthday scan must use the same gap as rl-cli's restore, or fast_restore compares different derivation windows"
    fi
    printf '%s: selftest: gap drift: BIRTH_GAP=%s == rl-wallet DEFAULT_GAP=%s — PASS\n' \
        "$SUITE" "$BIRTH_GAP" "$DEFAULT_GAP"
}

# --- selftest entry ------------------------------------------------------------

if [ "$SELFTEST" = 1 ]; then
    ST_RC=0
    selftest_gap_drift || ST_RC=1
    selftest_fast_restore || ST_RC=1
    selftest_p2p_restore || ST_RC=1
    selftest_asset_resolve || ST_RC=1
    selftest_new_wallet || ST_RC=1
    selftest_sml || ST_RC=1
    exit "$ST_RC"
fi

# --- run ----------------------------------------------------------------------
# With --only NAME: run NAME plus its prerequisites — bloom reads the
# section-6 scan report and fast_restore reads the section-6 birthday P2P
# reference, so watch runs for both; p2p_restore reads the section-8 set (the
# birthday reference feeds it), so watch + fast_restore run for it; under
# --only fast_restore / --only p2p_restore the watch section skips its
# full-history corpus walk (WATCH_CORPUS=0 above).

sel() {
    # Does section $1 run in this invocation?
    [ -n "$ONLY" ] || return 0
    [ "$ONLY" = "$1" ] && return 0
    case "$1" in
        watch) [ "$ONLY" = bloom ] || [ "$ONLY" = fast_restore ] || [ "$ONLY" = p2p_restore ] ;;
        fast_restore) [ "$ONLY" = p2p_restore ] ;;
        *) return 1 ;;
    esac
}

if sel p2p; then section_p2p || RC=1; fi
if sel sync; then section_sync || RC=1; fi
if sel checkpoints; then section_checkpoints || RC=1; fi
if sel sml; then section_sml || RC=1; fi
if sel chainlock; then section_chainlock || RC=1; fi
if sel is; then section_is || RC=1; fi
if sel watch; then section_watch || RC=1; fi
if sel bloom; then section_bloom || RC=1; fi
if sel fast_restore; then section_fast_restore || RC=1; fi
if sel p2p_restore; then section_p2p_restore || RC=1; fi
if sel asset_resolve; then section_asset_resolve || RC=1; fi
if sel new_wallet; then section_new_wallet || RC=1; fi

if [ "$RC" -eq 0 ]; then
    printf '%s: PASS — all sections PASS or documented SKIP\n' "$SUITE"
else
    printf '%s: FAIL — one or more sections failed\n' "$SUITE" >&2
fi
exit "$RC"
