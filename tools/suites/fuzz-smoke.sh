#!/bin/sh
# fuzz-smoke — G2 phase-gate suite (PLAN §9.5): 60 s smoke per fuzz target.
#
# Targets in scope for the phase 1 profile:
#   rl-primitives: header, pmt, tx, uri   (P1-A1 harness + P6-A1a,
#                                          crates/rl-primitives/fuzz)
#   rl-p2p:        p2p_frame, mnlistdiff  (P1-A3 harness + P6-A1a,
#                                          crates/rl-p2p/fuzz)
#   rl-wallet:     dumpwallet             (P2-B3 harness, crates/rl-wallet/fuzz)
#
# Semantics: a crash inside the window is a gate FAILURE; surviving the window
# is a pass (timeout exit 124), as is corpus exhaustion (exit 0). If
# `cargo +nightly fuzz` is unavailable in the environment this is a
# DOCUMENTED SKIP (exit 0) — missing nightly tooling is a report note, never
# a blocker (P1-A1 card note; PLAN §9.5).
#
# Env: FUZZ_SMOKE_SECONDS overrides the per-target window (default 60).

set -u

SMOKE_SECONDS="${FUZZ_SMOKE_SECONDS:-60}"

if ! command -v timeout >/dev/null 2>&1; then
    echo "fuzz-smoke: FAIL — coreutils timeout(1) is required" >&2
    exit 1
fi

if ! cargo +nightly fuzz --version >/dev/null 2>&1; then
    echo "fuzz-smoke: SKIP — cargo +nightly fuzz not available (nightly toolchain or cargo-fuzz missing)"
    echo "fuzz-smoke: recorded as a documented skip in the phase report (PLAN §9.5)"
    exit 0
fi

run_target() {
    # $1 = crate dir, $2 = fuzz target name
    echo "fuzz-smoke: $1::$2 — building (cargo fuzz build, all targets of the crate)"
    if ! ( cd "$1" && cargo +nightly fuzz build ); then
        echo "fuzz-smoke: FAIL $1::build — cargo fuzz build failed" >&2
        return 1
    fi
    echo "fuzz-smoke: $1::$2 — running (${SMOKE_SECONDS}s window)"
    ( cd "$1" && timeout "$SMOKE_SECONDS" cargo +nightly fuzz run "$2" )
    st=$?
    case "$st" in
        0) echo "fuzz-smoke: PASS $1::$2 — corpus exhausted, no crash" ;;
        124) echo "fuzz-smoke: PASS $1::$2 — ${SMOKE_SECONDS}s elapsed, no crash" ;;
        *)
            echo "fuzz-smoke: FAIL $1::$2 — exit ${st} (crash or runner error)" >&2
            return 1
            ;;
    esac
    return 0
}

rc=0
run_target crates/rl-primitives header || rc=1
run_target crates/rl-primitives pmt || rc=1
run_target crates/rl-primitives tx || rc=1
run_target crates/rl-primitives uri || rc=1
run_target crates/rl-p2p p2p_frame || rc=1
run_target crates/rl-p2p mnlistdiff || rc=1
run_target crates/rl-wallet dumpwallet || rc=1

if [ "$rc" -eq 0 ]; then
    echo "fuzz-smoke: PASS — 7 targets x ${SMOKE_SECONDS}s"
fi
exit "$rc"
