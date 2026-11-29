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
#      the one-shot words of any wallet it creates go to
#      ~/.config/raptor-lite-tests/rl-test.words (chmod 600) instead of being
#      discarded (P4-S1 recovery: the pre-existing rl-test's words were never
#      kept — its backup plus the env password recovers it); every later run
#      reuses the env file and never rewrites the words;
#   3. receive test: the node sends 1 RTM to the test wallet (sendtoaddress);
#      the CLI is polled (`sync` then `history`, sync is one-shot) until the
#      tx is in a block in the CLI history (rl-cli's P6-BADGE-2 words:
#      `unconfirmed n/6` with n >= 1, or `confirmed`) AND the node's
#      gettransaction reports >= SUCCESS_CONFS (2) confirmations — success
#      at 2 confirmations (the owner, 11-02, for testing purposes and time
#      management); the CLI's Final (`confirmed`) is recorded if seen, never
#      waited for;
#   4. send test: the test wallet sends 0.5 RTM to a fresh node address
#      (rl-cli send); the same success rule applies, and the node's
#      gettransaction must show the 0.5 RTM receipt (amount check);
#   5. future step (P4-S1; the owner, 11-02: "feel free to test it a couple
#      times"): the faucet tops the wallet up to at least 102 RTM (one 102
#      RTM sendtoaddress — the 5 RTM cap below does NOT cover this step;
#      the run moves more than 5 RTM by design), then the wallet locks
#      1 RTM in a future to its own fresh address (rl-cli future send,
#      --after-blocks 2): the special network fee comes from spork 22
#      (100 RTM live on mainnet) and is paid/burned by the tx. Success: the
#      future is seen at 2 confirmations — the wallet's `future list`
#      (confirmed height + tip; the tx is never in the node wallet, both
#      ends are the test wallet) — then the coin turns spendable once the
#      trigger fires, and a send of it to a fresh node address confirms:
#      the spend sends the wallet's confirmed balance less 0.5 RTM, so the
#      selection cannot leave the lock out (S2 run 4: a 1 RTM send took a
#      bigger coin instead; rl-cli send has no coin pinning), and the draft
#      must include the future coin. The special fee and the spend amount
#      are recorded in the JSON output.
#      P4-S1-F2 (the owner approved S2 run 3 this way, 11-05): with
#      RL_SPEND_RESUME_FUTURE=<txid> an earlier run's lock is REUSED
#      instead — the run verifies the txid is an unspent lock in the
#      wallet's `future list` BEFORE any RPC that moves funds, then skips
#      the 102 RTM topup and the future send (no new lock, no special fee)
#      and runs the same ready/spendable waits and 1 RTM spend. The JSON
#      line reports which mode ran (future_mode);
#      S2 run 5 (11-05): with RL_SPEND_FUTURE_DONE=<spend txid> and
#      RL_SPEND_FUTURE_DONE_LOCK=<lock txid> an earlier run's COMPLETED
#      future step is reused: before any RPC that moves funds, the node must
#      show the spend paid the node wallet with >= 2 confirmations and took
#      the lock as an input, and the lock must be a future tx (type 7). The
#      run then skips the step (future_mode done);
#   6. asset step (P4-S1): if the faucet wallet holds any asset (read-only
#      listunspentassets), then for EACH held asset: the faucet sends a
#      small amount to the test wallet with sendasset (INODEZ, decimals 0:
#      1 unit; RAPTOR_LITE, decimals 8: 0.12345678 units — both sent to the
#      faucet by the owner on 11-02; any other held asset: 1 unit, or 1 coin
#      named by its unique id when unique), waits 2 confirmations, and the
#      wallet self-transfers that amount with rl-cli asset send (success at
#      2 confirmations). Both waits read `rl-cli history --asset <id>`: the
#      base view never lists a tx that touches an asset (S2 run 6). The verified-metadata gate (spec 06 §6.8) refuses
#      the send unless the wallet DB carries a `verified` asset_meta row;
#      the resolver's network rungs are not wired into the shipped CLI yet,
#      so the suite seeds the row itself, exactly as the regtest e2e does
#      (e2e_assets.rs), with name/decimals/unique read from the node's
#      getassetdetailsbyid — on-chain facts from the trusted local node.
#      With no asset held the step is SKIP, not FAIL;
#   7. after a COMPLETED run the wallet file ($DATA_DIR/main/wallets/
#      rl-test.sqlite, named after the wallet) is backed up to
#      ~/.config/raptor-lite-tests/backups/rl-test-<stamp>.sqlite (chmod 600);
#   8. prints one JSON line:
#        {"recv_txid":…,"send_txid":…,…,"fees_sats":…,"future_txid":…,"future_mode":"fresh"|"resume"|"done","future_spend_txid":…,"future_topup_sats":…,"future_special_fee_sats":…,"assets":[{…}]}
#      pending_s = seconds since run start when the received tx first showed
#      `unconfirmed 0/6` in the CLI history, confirmed_s = when it was first
#      seen in a block (`unconfirmed n/6` or `confirmed`), final_s = when the
#      CLI first printed `confirmed` (rl-cli's Final word: six blocks deep, a
#      ChainLock, or an InstantSend lock once in a block), null when unseen;
#      send_final_s/send_final_height carry the SEND tx's depth-Final in the
#      nightly profile (P6-W5b: set once the CLI shows `confirmed` for the
#      send AND the node reports >= FINAL_CONFS confirmations; null in the
#      normal profile);
#      recv_success_s/send_success_s = seconds since run start when each tx
#      succeeded (CLI success level + node >= 2 confs);
#      future_* cover step 5 (the topup sats moved, the spork-22 special fee
#      the draft reported; a done run reports the earlier run's txids and
#      spend amount, and null for the step's times); assets is one entry per
#      asset moved (the SKIP path leaves it []).
#
# Caps: at most 5 RTM moved per run BY THE RECEIVE+SEND CYCLE (1 + 0.5;
# guarded before any send) and a 90-minute run budget (checked at every
# poll). The future step deliberately moves ~102 RTM — the 100 RTM spork-22
# special fee is burned by the future tx (operator-approved, 11-02); the
# asset step moves only small asset amounts (0 RTM beyond the fees).
#
# Secrets (the password, the one-shot words) are never printed: the CLI
# stdout is captured, parsed and discarded; mainnet.env holds only password
# + xpub + birth height; the words file and the backup sqlite hold the
# recoverable state (both chmod 600) — neither file is ever printed or
# copied anywhere else.
#
# --dry-run: after the RL_ALLOW_MAINNET_SPEND check it prints the plan and
# exits 0 WITHOUT any wallet RPC (no node call, no rl-cli call, no env file
# read) — nothing is sent, nothing is created.
#
# --nightly: the nightly profile (P6-W5b, Fable P5 028 item 4). The normal
# run stops at SUCCESS_CONFS by design (the owner, 11-02, for testing purposes
# and time management). With mainnet ChainLocks dead, depth-Final (FINAL_CONFS
# PoW-verified confirmations) is the only Final mainnet has, and only regtest
# covers it — so under --nightly, once the send has reached 2 confirmations
# the run keeps polling (sync + history) until the CLI shows its Final word,
# `confirmed` (P6-BADGE-2: six blocks deep, a ChainLock, or an InstantSend
# lock once in a block; the met line and the waiting lines log
# `instant_locked`) AND the node reports FINAL_CONFS confirmations, for the
# send tx (cap FINAL_WAIT_S = 30 minutes from the wait's start; a cap hit
# fails the run, naming the last status and the node's last depth) and
# records the Final status and its event in the JSON line
# (send_final_s / send_final_height — null in the normal profile). No new
# coins move: the send already succeeded at 2 confirmations.
#
# --selftest: runs the card's tests against a stub node RPC (python3 HTTP
# server) and a stub rl-cli (python3 argv shim): refuses without the
# variable (twice: unset, =0), refuses on an unfunded faucet, the
# wallet-wide faucet floor (P3-G-F3: label addresses hold nothing but the
# wallet holds 50 RTM -> passes; wallet 5 RTM -> aborts), --dry-run before
# any wallet RPC, a full receive+send happy path (success at 2
# confirmations: the CLI showing the tx in a block (`unconfirmed n/6` or
# `confirmed`) plus the node's gettransaction at >= 2; a CLI `confirmed` is
# recorded, never waited for), the CLI capped at `unconfirmed 5/6` so Final
# is never seen (PASS with final_s null),
# the node reporting 1 confirmation for the first polls then 2 (success
# only after it reads 2), and a reuse-path run from a pre-seeded env file
# (the password must reach the CLI as RL_VAULT_PASSWORD). P4-S1 adds: the
# recovery files — the words written with mode 600 (and never printed) and
# the end-of-run wallet backup (mode 600); the future happy path (topup,
# the future seen at 2 confirmations via `future list`, the coin spendable
# after the trigger, the future coin spent — the draft input checked); the
# asset step with assets held (per-asset sendasset + asset send, verified
# rows seeded); and the asset-absent SKIP. P4-S1-F2 adds: a resume run
# (RL_SPEND_RESUME_FUTURE reuses a pre-seeded prior-run lock — no topup
# sendtoaddress, no future send, the spend picks that lock, the JSON says
# future_mode resume) and a resume with an unknown txid (fails before any
# RPC that moves funds). S2 run 4 adds: the future spend sends the balance
# less 0.5 RTM (scenarios K/N; the stub knows no other amount), and a
# balance that does not cover the lock fails before the spend (scenario Q).
# S2 run 5 adds: the stub's sendasset returns Core's {"txid"} object
# (scenario L reads it), a done run (scenario R: the earlier future step
# checked on the node, then skipped) and its refusals before any RPC that
# moves funds (scenario S: the spend did not take the lock, the lock is not
# a future tx, done and resume both set). S2 run 6 adds: the stub's history
# filters by asset like rl-core (an asset tx only under --asset), and scenario
# L checks that every asset wait reads it that way. S2 run 7 adds: the stub
# names the wallet file after the wallet, like rl-core (rl-test.sqlite, not
# main.sqlite), and scenario L checks the seeded rows land there. Fable 028a
# (P5-FX-028a) adds: every non-zero sync poll prints the last 5 lines of
# sync.err, and 10 consecutive polls ending in the same phase with the same
# error fail the run (scenarios W1/W2: every poll errors -> the run dies
# within 10 polls; the errors stop after a few polls -> the run carries on).
# P6-W5b adds: the --nightly profile (scenario T: the send reaches 2
# confirmations, then the run waits for its Final once and the JSON asserts
# the Final status and its event via send_final_s/send_final_height;
# scenario U: the CLI is capped at unconfirmed 5/6 so the Final never comes —
# the run fails at the wait's cap, before the future step) and the
# --dry-run's nightly step (scenario C). The normal profile is unchanged
# (scenario D now pins send_final_s null).
# It never touches the network or a real wallet.
#
# Prerequisites for a REAL run (operator, P3 gate): the local mainnet node
# (RPC 127.0.0.1:18776) with an address labeled rl-test-faucet and >= 10 RTM
# of confirmed spendable UTXOs in the wallet (wallet-wide — the label's own
# balance may sit lower, change included, see step 1); the wallet must also
# be able to pay the future step's 102 RTM topup on top (the floor check
# only guarantees the floor; a shortfall aborts at the topup with the node's
# error); rl-cli built and on PATH (or RL_SPEND_CLI pointing at it).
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
#                          ~/.config/raptor-lite-tests/mainnet.env); the
#                          words file (<dir>/rl-test.words) and the backup
#                          dir (<dir>/backups) sit under the same directory
#   RL_SPEND_POLL_SECS      poll interval in the wait loops (default 5)
#   RL_SPEND_FINAL_WAIT_S   the nightly Final wait's cap in seconds (default
#                          1800 = 30 minutes, the constant FINAL_WAIT_S;
#                          the selftest shortens it so scenario U's timeout
#                          path runs in seconds)
#   RL_SPEND_RESUME_FUTURE  opt-in (P4-S1-F2): the txid of a future lock an
#                          earlier run already paid for (100 RTM spork-22
#                          fee). When set, the run verifies after a sync —
#                          BEFORE any RPC that moves funds — that the txid
#                          is an unspent lock in the wallet's `future list`
#                          (absent = unknown or already spent -> abort),
#                          skips the 102 RTM topup and the future send,
#                          and then runs the same ready/spendable waits
#                          and 1 RTM spend as a fresh run. Unset = fresh
#                          run (the default; the selftest covers both).
#   RL_SPEND_FUTURE_DONE    opt-in (S2 run 5): the txid of an earlier run's
#                          confirmed future spend, which paid the node
#                          wallet; RL_SPEND_FUTURE_DONE_LOCK = the lock it
#                          spent. Set both or neither, and not with
#                          RL_SPEND_RESUME_FUTURE. Before any RPC that moves
#                          funds the run checks on the node: the spend has
#                          >= 2 confirmations and a positive receipt, one
#                          of its inputs is the lock, and the lock (its
#                          block from the wallet's history; the node has no
#                          -txindex) is a future tx, type 7. Then it skips
#                          the future step: no topup, no new lock, no
#                          special fee, no future spend.

set -u

SUITE="mainnet-spend"

WALLET_NAME="rl-test"
FAUCET_LABEL="rl-test-faucet"
FAUCET_FLOOR_SATS=1000000000   # 10 RTM
RECV_SATS=100000000            # 1 RTM receive test
SEND_SATS=50000000             # 0.5 RTM send test
MAX_MOVED_SATS=500000000       # <= 5 RTM moved per run by the receive+send cycle (PLAN §8.4);
                               # the future step (step 5) moves ~102 RTM by design, and its spend
                               # returns the balance less 0.5 RTM to the node
TOPUP_SATS=10200000000         # 102 RTM topup (P4-S1: the wallet ends with >= 102 RTM)
FUTURE_AMOUNT_SATS=100000000   # 1 RTM locked by the future
FUTURE_AFTER_BLOCKS=2          # the maturity trigger (the owner, 11-02)
FUTSPEND_KEEP_SATS=50000000    # the future spend sends the confirmed balance less this 0.5 RTM (kept
                               # for the asset step's fees): the lock is worth more than it, so no
                               # selection can leave the lock out (S2 run 4, 11-05)
# The two assets the owner sent the faucet on 11-02 (id, decimals, units per
# run). Any OTHER asset the faucet holds moves 1 unit (1 coin named by its
# unique id when unique).
INODEZ_ID="e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936"
INODEZ_UNITS="1"               # decimals 0
RAPTOR_LITE_ID="5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352"
RAPTOR_LITE_UNITS="0.12345678" # decimals 8 — exercises all 8 decimals
RUN_DEADLINE_S=5400            # 90-minute run budget
SYNC_STEP_S=20                 # per-`sync` timeout cap (exit 5 tolerated)
SYNC_CATCHUP_S=600             # the one long catch-up sync per run (P5-G-PF2, 11-15): a 20 s poll
                               # can't catch up a stale wallet — rl-spv saves scanned_height only per
                               # full SCAN_BATCH_BLOCKS (2000) batch or at the tip, so the whole tail
                               # must scan inside ONE sync (run 902: ~1,800 blocks behind; an uncapped
                               # sync on a copy reached synced in 97 s). Called once per run, after the
                               # preflight guards and before the first faucet send.
SYNC_FUTURE_STEP_S=600         # the future wait's per-`sync` cap: the hidden-tx catch-up that books a
                               # future runs only after steady state (rl-cli steady_round), and on
                               # mainnet a 20 s one-shot sync can end before it (S2 run 3, 11-05)
FINAL_CONFS=6                  # the CLI's Final rule: 6 confirmations (PLAN §9.4); the normal profile
                               # records it if seen and never waits for it; --nightly waits once for the
                               # send to reach it on the node (depth-Final, cap FINAL_WAIT_S)
SUCCESS_CONFS=2                # success at 2 confirmations (the owner, 11-02: for testing purposes and time
                               # management)
FINAL_WAIT_S="${RL_SPEND_FINAL_WAIT_S:-1800}"   # the nightly Final wait's cap: 30 minutes (P6-W5b, Fable P5
                               # 028 item 4); the selftest shortens it via RL_SPEND_FINAL_WAIT_S so the
                               # timeout path (scenario U) runs in seconds


RPC_URL="${RL_RPC_URL:-http://127.0.0.1:18776}"
RPC_COOKIE="${RL_RPC_COOKIE:-$HOME/.cache/raptor-lite/p0-04-node/.cookie}"
CLI="${RL_SPEND_CLI:-rl-cli}"
DATA_DIR="${RL_SPEND_DATA_DIR:-$HOME/.local/share/raptor-lite-tests/mainnet}"
ENV_FILE="${RL_SPEND_ENV_FILE:-$HOME/.config/raptor-lite-tests/mainnet.env}"
# Recovery files (P4-S1), under the env file's directory: the one-shot words
# of any wallet this suite creates, and the end-of-run wallet backups.
TESTS_DIR=$(dirname -- "$ENV_FILE")
WORDS_FILE="$TESTS_DIR/$WALLET_NAME.words"
BACKUP_DIR="$TESTS_DIR/backups"
WALLET_DB="$DATA_DIR/main/wallets/$WALLET_NAME.sqlite"   # the wallet file: rl-core names it after the wallet
                               # (wallet_runtime.rs, wallets_dir/<name>.sqlite; S2 run 7 met main.sqlite)
POLL_SECS="${RL_SPEND_POLL_SECS:-5}"
# P4-S1-F2: resume an earlier run's future lock (its 100 RTM special fee is
# already burned); empty = fresh run. See the Env section above.
RESUME_FUTURE="${RL_SPEND_RESUME_FUTURE:-}"
# S2 run 5: reuse an earlier run's completed future step (spend + lock);
# both empty = run the step. See the Env section above.
FUTURE_DONE="${RL_SPEND_FUTURE_DONE:-}"
FUTURE_DONE_LOCK="${RL_SPEND_FUTURE_DONE_LOCK:-}"
FUTURE_MODE="fresh"            # "resume" once resume_check verifies the lock, "done" once
                               # future_done_check verifies the earlier spend
RPC_URL=${RPC_URL%/}           # the node answers JSON-RPC on the root path only

# ---------------------------------------------------------------------------
# helpers

fail_top() {
    printf '%s: FAIL — %s\n' "$SUITE" "$1" >&2
    exit 1
}

usage() {
    printf 'usage: %s [--dry-run] [--selftest] [--nightly]\n' "$0" >&2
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

# 0 when $1 is a txid: 64 lowercase hex characters.
is_txid() {
    case "$1" in
        ''|*[!0-9a-f]*) return 1 ;;
    esac
    [ "${#1}" -eq 64 ]
}

# ---------------------------------------------------------------------------
# selftest (card P3-B5-1 tests) — stubbed node RPC + stubbed rl-cli

# Scenario Q (S2 run 4) lives in its own function: inline, it grows the
# selftest past the size shellcheck 0.11 analyzes for SC2319, and the
# selftest's `[ ]; check $?` lines get flagged. It uses the selftest's
# WORK, COOK, SUITE_ABS and check.
selftest_q() {
    printf 'mainnet-spend: selftest — scenario Q (S2 run 4: resume run whose confirmed balance does not cover the lock — FAIL before the spend)\n'
    start_node "$WORK/node-Q.pid" 18808 25 0 "$WORK/Q-state" "$WORK/Q-rpc.log"
    wait_port 18808 || fail_top "stub node (port 18808) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/Q-env" 1464000 \
        "$WORK/Q-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/Q-state" \
        RL_RPC_URL="http://127.0.0.1:18808" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/Q-data" \
        RL_SPEND_ENV_FILE="$WORK/Q-env" STUB_CLI_LOG="$WORK/Q-cli.log" \
        STUB_CLI_PRESEEDED_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_RESUME_FUTURE="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        STUB_CLI_BALANCE_SATS=60000000 \
        sh "$SUITE_ABS" > "$WORK/Q.out" 2> "$WORK/Q.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then QRC=0; else QRC=1; fi
    check "Q: run exits non-zero (rc=$RC)" "$QRC"
    if grep -q 'does not cover the lock' "$WORK/Q.err"; then QRC=0; else QRC=1; fi
    check "Q: the short balance was refused before the spend" "$QRC"
    if [ "$(grep -c '^send$' "$WORK/Q-cli.log")" = "1" ]; then RC=0; else RC=1; fi
    check "Q: only the send test's rl-cli send ran (no future spend)" "$RC"
    stop_node "$WORK/node-Q.pid"
}

# Scenarios R and S (S2 run 5): RL_SPEND_FUTURE_DONE. Own functions for the
# same reason as Q. The stub node knows the done spend d4… (block d5…,
# 34 confirmations, 107.4999531 RTM to the node wallet); its inputs carry
# STUB_NODE_DONE_VIN_LOCK (default f3…), and the stub CLI's history gives
# STUB_CLI_DONE_LOCK a height.
selftest_r() {
    printf 'mainnet-spend: selftest — scenario R (S2 run 5: a done run — the earlier future step is checked on the node, then skipped; the assets move)\n'
    start_node "$WORK/node-R.pid" 18809 25 0 "$WORK/R-state" "$WORK/R-rpc.log" \
        "e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936:5,5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352:123456780"
    wait_port 18809 || fail_top "stub node (port 18809) did not come up"
    # no preseed: the create path makes the wallet DB the asset step seeds
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/R-state" \
        RL_RPC_URL="http://127.0.0.1:18809" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/R-data" \
        RL_SPEND_ENV_FILE="$WORK/R-env" STUB_CLI_LOG="$WORK/R-cli.log" \
        STUB_CLI_DONE_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_FUTURE_DONE="d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4" \
        RL_SPEND_FUTURE_DONE_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        sh "$SUITE_ABS" > "$WORK/R.out" 2> "$WORK/R.err"
    RC=$?
    if [ "$RC" -eq 0 ]; then RRC=0; else RRC=1; fi
    check "R: run exits 0 (rc=$RC)" "$RRC"
    if [ "$RC" -ne 0 ]; then
        sed 's/^/  /' "$WORK/R.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL R: skipping detail checks (run failed)\n' >&2
        stop_node "$WORK/node-R.pid"
        return
    fi
    if grep -q 'done verified — f3f3.* (a future tx, block 98) was spent by d4d4.* (34 confirmations, 10749995310 sats' "$WORK/R.out"; then RRC=0; else RRC=1; fi
    check "R: the earlier spend and lock were verified on the node" "$RRC"
    if grep -q 'future: SKIP — proven by an earlier run' "$WORK/R.out"; then RRC=0; else RRC=1; fi
    check "R: the future step was skipped" "$RRC"
    if [ "$(grep -c '^sendtoaddress$' "$WORK/R-rpc.log")" = "1" ]; then RRC=0; else RRC=1; fi
    check "R: exactly one sendtoaddress (the 1 RTM receive; no topup)" "$RRC"
    if [ "$(grep -c '^send$' "$WORK/R-cli.log")" = "1" ]; then RRC=0; else RRC=1; fi
    check "R: only the send test's rl-cli send ran (no future spend)" "$RRC"
    if grep -Eq '^(future send|future list|balance)$' "$WORK/R-cli.log"; then RRC=1; else RRC=0; fi
    check "R: no future send, future list or balance (the step never ran)" "$RRC"
    if [ "$(grep -c '^getrawtransaction$' "$WORK/R-rpc.log")" = "2" ]; then RRC=0; else RRC=1; fi
    check "R: getrawtransaction read the spend and the lock" "$RRC"
    if [ "$(grep -c '^asset send$' "$WORK/R-cli.log")" = "2" ]; then RRC=0; else RRC=1; fi
    check "R: both assets were self-transferred" "$RRC"
    if grep -q 'future(done)' "$WORK/R.out"; then RRC=0; else RRC=1; fi
    check "R: the run report says the future step was done earlier" "$RRC"
    if grep '^{"recv_txid":' "$WORK/R.out" | tail -n1 | jq -e \
        '(.future_mode == "done")
         and (.future_txid == "f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3")
         and (.future_spend_txid == "d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4")
         and (.future_spend_sats == 10749995310)
         and (.future_topup_sats == 0) and (.future_special_fee_sats == 0)
         and (.future_ready_s == null) and (.futspend_success_s == null)
         and (.assets | length == 2)
         and ([.assets[].recv_txid | test("^[0-9a-f]{64}$")] | all)' >/dev/null 2>&1; then
        RRC=0
    else
        RRC=1
    fi
    check "R: JSON reports future_mode done with the earlier txids and amount" "$RRC"
    stop_node "$WORK/node-R.pid"
}

# $1 = sub-scenario letter, $2 = port, $3 = the expected refusal (grep -E),
# then extra env assignments for the suite run. The stub node takes
# STUB_NODE_DONE_VIN_LOCK / STUB_NODE_LOCK_TYPE from the caller's env.
selftest_s_one() {
    SL="$1"; SP="$2"; SX="$3"
    shift 3
    start_node "$WORK/node-S$SL.pid" "$SP" 25 0 "$WORK/S$SL-state" "$WORK/S$SL-rpc.log"
    wait_port "$SP" || fail_top "stub node (port $SP) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/S$SL-env" 1464000 \
        "$WORK/S$SL-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/S$SL-state" \
        RL_RPC_URL="http://127.0.0.1:$SP" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/S$SL-data" \
        RL_SPEND_ENV_FILE="$WORK/S$SL-env" STUB_CLI_LOG="$WORK/S$SL-cli.log" \
        STUB_CLI_DONE_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_FUTURE_DONE="d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4" \
        RL_SPEND_FUTURE_DONE_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        "$@" sh "$SUITE_ABS" > "$WORK/S$SL.out" 2> "$WORK/S$SL.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then SRC=0; else SRC=1; fi
    check "S$SL: run exits non-zero (rc=$RC)" "$SRC"
    if grep -Eq "$SX" "$WORK/S$SL.err"; then SRC=0; else SRC=1; fi
    check "S$SL: refused — $SX" "$SRC"
    if grep -q '^sendtoaddress$' "$WORK/S$SL-rpc.log"; then SRC=1; else SRC=0; fi
    check "S$SL: no sendtoaddress (nothing moved before the abort)" "$SRC"
    if grep -Eq '^(receive|send)$' "$WORK/S$SL-cli.log"; then SRC=1; else SRC=0; fi
    check "S$SL: no rl-cli receive or send" "$SRC"
    stop_node "$WORK/node-S$SL.pid"
}

selftest_s() {
    printf 'mainnet-spend: selftest — scenario S (S2 run 5: done-run refusals before any RPC that moves funds)\n'
    # Each refusal comes before the next one's check, so a prefix assignment
    # that outlived its call (POSIX leaves that open) cannot mask a later one.
    STUB_NODE_LOCK_TYPE=0 selftest_s_one a 18810 'is not a future tx'
    STUB_NODE_DONE_VIN_LOCK="abababababababababababababababababababababababababababababababab" \
        selftest_s_one b 18811 'does not spend the lock'
    selftest_s_one c 18812 'exclude each other' \
        RL_SPEND_RESUME_FUTURE="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3"
}

# Scenarios W1/W2 (Fable 028a, P5-FX-028a): the sync fail-fast. Own
# functions for the same reason as Q (the shellcheck 0.11 SC2319 size
# limit on selftest). They use the selftest's WORK, COOK, SUITE_ABS
# and check. The stub CLI scripts the failure via STUB_CLI_SYNC_FAIL_N:
# the first N sync calls exit 5 carrying the new phase_error field
# ("all" = every poll, the stuck shape that must kill the run).
selftest_w1() {
    printf 'mainnet-spend: selftest — scenario W1 (Fable 028a: every sync poll ends in the same phase error — the run fails within 10 polls)\n'
    start_node "$WORK/node-W1.pid" 18813 25 0 "$WORK/W1-state" "$WORK/W1-rpc.log"
    wait_port 18813 || fail_top "stub node (port 18813) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/W1-state" \
        RL_RPC_URL="http://127.0.0.1:18813" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/W1-data" \
        RL_SPEND_ENV_FILE="$WORK/W1-env" STUB_CLI_LOG="$WORK/W1-cli.log" \
        STUB_CLI_SYNC_FAIL_N=all STUB_CLI_SYNC_FAIL_PHASE=sml \
        STUB_CLI_SYNC_FAIL_ERROR="asset metadata fetch failed: timeout (stub)" \
        sh "$SUITE_ABS" > "$WORK/W1.out" 2> "$WORK/W1.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then R=0; else R=1; fi
    check "W1: the stuck run exits non-zero (rc=$RC)" "$R"
    grep -q "sync stuck: 10 consecutive polls ended in phase 'sml'" "$WORK/W1.err"; \
        check "W1: the run failed on 10 identical phase errors" $?
    grep -q 'phase sml reported an error (1 of 10 identical in a row)' "$WORK/W1.err"; \
        check "W1: the first erroring poll was reported, not hidden" $?
    NSYNC=$(grep -c '^sync$' "$WORK/W1-cli.log")
    if [ "$NSYNC" = "10" ]; then RC=0; else RC=1; fi
    check "W1: exactly 10 sync polls, saw $NSYNC (no 11th poll after the fail-fast)" "$RC"
    if grep -q '^{"recv_txid":' "$WORK/W1.out"; then RC=1; else RC=0; fi
    check "W1: no final result line (the run never completed a spend)" "$RC"
    stop_node "$WORK/node-W1.pid"
}

selftest_w2() {
    printf 'mainnet-spend: selftest — scenario W2 (Fable 028a: the phase errors stop after a few polls — the run carries on)\n'
    start_node "$WORK/node-W2.pid" 18814 25 0 "$WORK/W2-state" "$WORK/W2-rpc.log"
    wait_port 18814 || fail_top "stub node (port 18814) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/W2-state" \
        RL_RPC_URL="http://127.0.0.1:18814" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/W2-data" \
        RL_SPEND_ENV_FILE="$WORK/W2-env" STUB_CLI_LOG="$WORK/W2-cli.log" \
        STUB_CLI_SYNC_FAIL_N=3 STUB_CLI_SYNC_FAIL_PHASE=sml \
        STUB_CLI_SYNC_FAIL_ERROR="asset metadata fetch failed: timeout (stub)" \
        sh "$SUITE_ABS" > "$WORK/W2.out" 2> "$WORK/W2.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "W2: the recovered run exits 0 (rc=$RC)" $?
    if [ "$RC" -eq 0 ]; then
        grep '^{\"recv_txid\":' "$WORK/W2.out" | tail -n1 | jq -e \
            '(.send_txid | test("^[0-9a-f]{64}$")) and (.success_confs == 2)' >/dev/null 2>&1
        check "W2: the full spend completed at 2 confirmations (the errors were transient)" $?
        grep -q 'phase sml reported an error (3 of 10 identical in a row)' "$WORK/W2.err"; \
            check "W2: the transient errors were reported as they came" $?
        NSYNC=$(grep -c '^sync$' "$WORK/W2-cli.log")
        if [ "$NSYNC" -gt 10 ]; then RC=0; else RC=1; fi
        check "W2: the polling kept going past the erroring polls (saw $NSYNC sync calls)" "$RC"
    else
        sed 's/^/  /' "$WORK/W2.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL W2: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-W2.pid"
}

# Scenario T (P6-W5b, Fable P5 028 item 4): the nightly profile — the send
# reaches 2 confirmations, then the run waits for its Final once. The stub
# CLI promotes a tx to `confirmed` on its third history read and the stub
# node adds a confirmation on every call, so the wait resolves quickly once
# the node reads FINAL_CONFS (depth-Final, Fable P6-X57 C1); the JSON must
# carry the Final's event. A second run with the send InstantSend-locked
# (the CLI prints `confirmed` at one block) must still wait for the node's
# depth. Own function for the same reason as Q.
selftest_t() {
    printf 'mainnet-spend: selftest — scenario T (P6-W5b: the nightly profile — after the send reaches 2 confirmations the run waits for its Final once; the JSON asserts the Final status and its event)\n'
    start_node "$WORK/node-T.pid" 18815 25 0 "$WORK/T-state" "$WORK/T-rpc.log"
    wait_port 18815 || fail_top "stub node (port 18815) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/T-state" \
        RL_RPC_URL="http://127.0.0.1:18815" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/T-data" \
        RL_SPEND_ENV_FILE="$WORK/T-env" STUB_CLI_LOG="$WORK/T-cli.log" \
        sh "$SUITE_ABS" --nightly > "$WORK/T.out" 2> "$WORK/T.err"
    RC=$?
    if [ "$RC" -eq 0 ]; then TRC=0; else TRC=1; fi
    check "T: the nightly run exits 0 (rc=$RC)" "$TRC"
    if [ "$RC" -ne 0 ]; then
        sed 's/^/  /' "$WORK/T.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL T: skipping detail checks (run failed)\n' >&2
        stop_node "$WORK/node-T.pid"
        return
    fi
    if grep -q 'nightly: the send reached 2 confirmations' "$WORK/T.out"; then TRC=0; else TRC=1; fi
    check "T: the nightly wait started only after the send's 2 confirmations" "$TRC"
    if [ "$(grep -c 'the nightly Final assert is met' "$WORK/T.out")" = "1" ]; then TRC=0; else TRC=1; fi
    check "T: the Final was reached exactly once and the assert was met" "$TRC"
    if grep '^{\"recv_txid\":' "$WORK/T.out" | tail -n1 | jq -e \
        '(.send_final_s != null)
         and (.send_final_s >= .send_success_s)
         and (.send_final_height == 101)
         and (.success_confs == 2)
         and (.future_topup_sats == 10200000000)' >/dev/null 2>&1; then
        TRC=0
    else
        TRC=1
    fi
    check "T: the JSON asserts the Final status and its event (send_final_s/send_final_height)" "$TRC"
    TN=$(sed -n 's/.*instant_locked false, node: \([0-9]*\) confirmations) — the nightly Final assert is met.*/\1/p' "$WORK/T.out" | head -n1)
    if [ -n "$TN" ] && [ "$TN" -ge 6 ]; then TRC=0; else TRC=1; fi
    check "T: the Final was met only at node depth >= 6 with instant_locked false logged (node: ${TN:-none})" "$TRC"
    # P6-X67 (P6-X57 review C2): the run banner tells a nightly run that
    # the send's Final IS waited for — never "never waited for".
    if grep -q "success at 2 confirmations; --nightly: then the send's Final is waited for (the CLI shows confirmed and the node reports >= 6 confirmations, cap 1800 s)" "$WORK/T.out" \
        && ! grep -q 'never waited for' "$WORK/T.out"; then TRC=0; else TRC=1; fi
    check "T: the nightly banner says the send's Final is waited for (depth 6, cap 1800 s), not \"never waited for\"" "$TRC"
    stop_node "$WORK/node-T.pid"
    # T2 (Fable P6-X57 C1): the send InstantSend-locked — the CLI prints
    # `confirmed` at one block, but the nightly Final still needs the depth.
    start_node "$WORK/node-T2.pid" 18817 25 0 "$WORK/T2-state" "$WORK/T2-rpc.log"
    wait_port 18817 || fail_top "stub node (port 18817) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/T2-state" \
        RL_RPC_URL="http://127.0.0.1:18817" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/T2-data" \
        RL_SPEND_ENV_FILE="$WORK/T2-env" STUB_CLI_LOG="$WORK/T2-cli.log" \
        STUB_CLI_SEND_INSTANT=1 \
        sh "$SUITE_ABS" --nightly > "$WORK/T2.out" 2> "$WORK/T2.err"
    RC=$?
    if [ "$RC" -eq 0 ]; then TRC=0; else TRC=1; fi
    check "T2: the nightly run with an InstantSend-locked send exits 0 (rc=$RC)" "$TRC"
    TN=$(sed -n 's/.*instant_locked true, node: \([0-9]*\) confirmations) — the nightly Final assert is met.*/\1/p' "$WORK/T2.out" | head -n1)
    if [ -n "$TN" ] && [ "$TN" -ge 6 ]; then TRC=0; else TRC=1; fi
    check "T2: an IS-locked confirmed send met the Final only at node depth >= 6 (node: ${TN:-none})" "$TRC"
    # P6-X67 (P6-X57 review C1): T2 models the IS shape — the CLI reads
    # the send `confirmed` from its first block, so the node was first
    # asked while the CLI already showed confirmed (T's send reads
    # `unconfirmed 2/6` there) ...
    T2_SEND=b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2  # the stub's SEND_TXID
    if grep -q "$T2_SEND: the CLI shows confirmed — asking the node for confirmations" "$WORK/T2.out"; then TRC=0; else TRC=1; fi
    check "T2: the CLI showed the IS-locked send confirmed from its first block (before the node had any depth)" "$TRC"
    # ... and the nightly wait saw `confirmed` (instant_locked true) while
    # the node read < 6, and kept waiting instead of passing.
    TW=$(sed -n 's/.*shows confirmed in the CLI (instant_locked true) but the node reports \([0-9]*\) confirmation(s), < 6 (depth-Final).*/\1/p' "$WORK/T2.out" | head -n1)
    if [ -n "$TW" ] && [ "$TW" -lt 6 ]; then TRC=0; else TRC=1; fi
    check "T2: the nightly wait saw confirmed (instant_locked true) at node depth < 6 and kept waiting (first: ${TW:-none})" "$TRC"
    stop_node "$WORK/node-T2.pid"
}

# Scenario U (P6-W5b): the nightly profile's timeout — the CLI is capped at
# unconfirmed 5/6 (never confirmed, its Final), so the send's Final never comes and the run must
# fail at the wait's cap (3 s in the selftest), before the future step. Own
# function for the same reason as Q.
selftest_u() {
    printf 'mainnet-spend: selftest — scenario U (P6-W5b: the nightly profile times out — the send never reaches final; the cap fails the run before the future step)\n'
    start_node "$WORK/node-U.pid" 18816 25 0 "$WORK/U-state" "$WORK/U-rpc.log"
    wait_port 18816 || fail_top "stub node (port 18816) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/U-state" \
        RL_RPC_URL="http://127.0.0.1:18816" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/U-data" \
        RL_SPEND_ENV_FILE="$WORK/U-env" STUB_CLI_LOG="$WORK/U-cli.log" \
        STUB_CLI_MAX_STATUS="unconfirmed 5/6" RL_SPEND_FINAL_WAIT_S=3 \
        sh "$SUITE_ABS" --nightly > "$WORK/U.out" 2> "$WORK/U.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then URC=0; else URC=1; fi
    check "U: the timed-out nightly run exits non-zero (rc=$RC)" "$URC"
    if grep -q 'did not reach final within 3 s' "$WORK/U.err"; then URC=0; else URC=1; fi
    check "U: the run failed at the Final wait's cap" "$URC"
    if grep -q '^{\"recv_txid\":' "$WORK/U.out"; then URC=1; else URC=0; fi
    check "U: no final result line (the run never completed)" "$URC"
    if [ "$(grep -c '^sendtoaddress$' "$WORK/U-rpc.log")" = "1" ]; then URC=0; else URC=1; fi
    check "U: exactly one sendtoaddress (the 1 RTM receive; nothing moved after the abort)" "$URC"
    if grep -q '^future send$' "$WORK/U-cli.log"; then URC=1; else URC=0; fi
    check "U: no future send (the abort is before the future step)" "$URC"
    # P6-X67: the CLI never showed confirmed in this wait, so the node's
    # depth was never read — the cap message says so.
    if grep -q 'did not reach final within 3 s (last status: unconfirmed 5/6, last node depth: not read' "$WORK/U.err"; then URC=0; else URC=1; fi
    check "U: the cap message names the last status and that the node depth was not read" "$URC"
    stop_node "$WORK/node-U.pid"
}

# Scenario V (P6-X67, P6-X57 review C3 + its missing test): the nightly
# `confirmed` arm fails closed when the node stops giving the send's depth
# after its success — an RPC error (-5) or a reply without `confirmations`
# — and when the depth stalls below FINAL_CONFS: each run ends at the cap
# (3 s), never in a pass, before the future step, and the cap message names
# the node's last depth. The stub node switches mode once it has reported
# the send's 2 confirmations (STUB_NODE_SEND_AFTER_SUCCESS).
selftest_v_one() {
    # $1 = tag, $2 = port, $3 = stub node mode, $4 = the cap message's depth text
    VT=$1
    STUB_NODE_SEND_AFTER_SUCCESS=$3 start_node "$WORK/node-V$VT.pid" "$2" 25 0 "$WORK/V$VT-state" "$WORK/V$VT-rpc.log"
    wait_port "$2" || fail_top "stub node (port $2) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/V$VT-state" \
        RL_RPC_URL="http://127.0.0.1:$2" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/V$VT-data" \
        RL_SPEND_ENV_FILE="$WORK/V$VT-env" STUB_CLI_LOG="$WORK/V$VT-cli.log" \
        RL_SPEND_FINAL_WAIT_S=3 \
        sh "$SUITE_ABS" --nightly > "$WORK/V$VT.out" 2> "$WORK/V$VT.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then VRC=0; else VRC=1; fi
    check "V$VT ($3): the nightly run exits non-zero (rc=$RC)" "$VRC"
    if grep -q 'nightly: the send reached 2 confirmations' "$WORK/V$VT.out"; then VRC=0; else VRC=1; fi
    check "V$VT ($3): the send succeeded at 2 confirmations first (the node answered until then)" "$VRC"
    if grep -qF "did not reach final within 3 s (last status: confirmed, last node depth: $4" "$WORK/V$VT.err"; then VRC=0; else VRC=1; fi
    check "V$VT ($3): the run failed at the cap with the CLI at confirmed and the node's last depth named ($4)" "$VRC"
    if grep -q 'the nightly Final assert is met' "$WORK/V$VT.out" || grep -q '^{\"recv_txid\":' "$WORK/V$VT.out"; then VRC=1; else VRC=0; fi
    check "V$VT ($3): no Final met and no result line" "$VRC"
    if grep -q '^future send$' "$WORK/V$VT-cli.log"; then VRC=1; else VRC=0; fi
    check "V$VT ($3): no future send (the abort is before the future step)" "$VRC"
    stop_node "$WORK/node-V$VT.pid"
}

selftest_v() {
    printf 'mainnet-spend: selftest — scenario V (P6-X67: the nightly confirmed arm fails closed — the node errors, gives no confirmations, or stalls below 6 after the send'\''s success; each run ends at the cap, naming the last node depth)\n'
    selftest_v_one 1 18818 error 'no answer'
    selftest_v_one 2 18819 noconf 'no answer'
    selftest_v_one 3 18820 stall '2 confirmation(s), < 6'
}

# Scenario X (P6-X67): the stub CLI's status words are rl-cli's real words.
# P6-G run 1 went red when the stub and the suite kept words the real CLI
# no longer printed (P6-BADGE-2 → P6-X57). (1) The literal words of
# status_word in crates/rl-cli/src/cli.rs must be exactly the set this
# suite's waits handle, and the depth in them is FINAL_CONFS (rl-wallet's
# FINALITY_DEPTH, which rl-core's api.rs FINALITY_DEPTH re-exports and
# cli.rs's FINAL_DEPTH names: all three links are read); (2) every status word
# the stub printed in this selftest (STUB_CLI_WORDS_LOG, all scenarios)
# must be one of the real words. A change to the real words fails (1): the
# waits' case arms and this stub then need the same change.
selftest_x() {
    printf 'mainnet-spend: selftest — scenario X (P6-X67: the stub CLI'\''s status words are the words of rl-cli'\''s status_word in crates/rl-cli/src/cli.rs)\n'
    XROOT=$(dirname -- "$SUITE_ABS")/../..
    XCLI="$XROOT/crates/rl-cli/src/cli.rs"
    XLEDGER="$XROOT/crates/rl-wallet/src/ledger/mod.rs"
    XAPI="$XROOT/crates/rl-core/src/api.rs"
    if [ ! -f "$XCLI" ] || [ ! -f "$XLEDGER" ] || [ ! -f "$XAPI" ]; then
        check "X: crates/rl-cli/src/cli.rs, crates/rl-core/src/api.rs and crates/rl-wallet/src/ledger/mod.rs are readable (run the selftest from the repo)" 1
        return
    fi
    # The string literals in status_word's body, sorted, '|'-joined.
    XWORDS=$(sed -n '/^fn status_word(/,/^}/p' "$XCLI" | grep -o '"[^"]*"' | tr -d '"' | LC_ALL=C sort -u | tr '\n' '|')
    XWANT='confirmed|conflicted|dropped|unconfirmed|unconfirmed 0/6|unconfirmed {c}/{FINAL_DEPTH}|unverified|'
    if [ "$XWORDS" = "$XWANT" ]; then XRC=0; else XRC=1; fi
    check "X: rl-cli's status_word prints exactly the words this suite handles (got: ${XWORDS:-none})" "$XRC"
    XDEPTH=$(sed -n 's/^pub const FINALITY_DEPTH: u64 = \([0-9][0-9]*\);.*/\1/p' "$XLEDGER" | head -n1)
    if [ "${XDEPTH:-}" = "$FINAL_CONFS" ] \
        && grep -q '^pub const FINALITY_DEPTH: u64 = rl_wallet::ledger::FINALITY_DEPTH;' "$XAPI" \
        && grep -q '^const FINAL_DEPTH: u64 = rl_core::api::FINALITY_DEPTH;' "$XCLI"; then XRC=0; else XRC=1; fi
    check "X: the depth in the words (cli.rs FINAL_DEPTH = rl-core api.rs FINALITY_DEPTH = rl-wallet FINALITY_DEPTH = ${XDEPTH:-?}) is FINAL_CONFS ($FINAL_CONFS)" "$XRC"
    XBAD=""
    XN=0
    if [ -s "$STUB_CLI_WORDS_LOG" ]; then
        while IFS= read -r XW; do
            XN=$((XN + 1))
            case "$XW" in
                confirmed | conflicted | dropped | unconfirmed | unverified | "unconfirmed "[0-5]/6) : ;;
                *) XBAD="$XBAD '$XW'" ;;
            esac
        done < "$STUB_CLI_WORDS_LOG"
    fi
    if [ "$XN" -gt 0 ] && [ -z "$XBAD" ]; then XRC=0; else XRC=1; fi
    check "X: every status word the stub printed ($XN rows, all scenarios) is a real rl-cli word${XBAD:+ — not real:$XBAD}" "$XRC"
}

selftest() {
    if ! command -v python3 >/dev/null 2>&1; then
        fail_top "--selftest requires python3 (for the stub node + stub CLI)"
    fi
    for tool in curl jq timeout mktemp python3; do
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
    # P6-X67 (scenario X): every stub CLI run of every scenario logs the
    # status words it printed here; selftest_x checks them at the end.
    STUB_CLI_WORDS_LOG="$WORK/stub-words.log"
    export STUB_CLI_WORDS_LOG

    # --- stub node: one JSON-RPC HTTP server, scripted faucet balance ------
    cat > "$WORK/stub_node.py" <<'STUB_NODE_PY'
import json, os, sys, threading, zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
FAUCET_RTM = float(sys.argv[2])
CHANGE_RTM = float(sys.argv[3])
STATE_DIR = sys.argv[4]
LOG_FILE = sys.argv[5]
# ASSET_SPEC: "id:base[,id:base[:uniqueId]]..." — what the faucet wallet
# holds (scenario L). Empty = no asset held (the SKIP path, scenarios D/E/H).
ASSET_SPEC = sys.argv[6] if len(sys.argv) > 6 else ""

RECV_TXID = "a1" * 32
SEND_TXID = "b2" * 32
TOPUP_TXID = "e2" * 32
FUTSPEND_TXID = "c3" * 32
# S2 run 5 (scenarios R/S): an earlier run's confirmed future spend, which
# paid the node wallet; its block has this hash.
DONE_SPEND_TXID = "d4" * 32
DONE_BLOCKHASH = "d5" * 32
FAUCET_ADDR = "RSTUBFaucetAddr0000000000000000000000000"
CHANGE_ADDR = "RSTUBChangeAddr0000000000000000000000000"
DEST_ADDR = "RSTUBDestAddr0000000000000000000000000"

# The stub's miner fee (RTM). gettransaction signs from the node wallet's
# side, exactly like Core: a tx the faucet SENT (the 1 RTM receive, the
# 102 RTM topup, the asset receipts) reports amount = the signed payment and
# fee = -FAUCET_FEE_RTM; a tx paid to a node address (the 0.5 send, the 1 RTM
# future spend, the asset return) reports amount = the positive payment and
# fee 0. The asset receipt moves 0 RTM, so its amount is just the fee.
FAUCET_FEE_RTM = 0.00001234

# The two mainnet assets the owner sent the faucet on 11-02 (name, decimals);
# any other id reports a generic name and decimals 0.
KNOWN_ASSETS = {
    "e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936": ("INODEZ", 0),
    "5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352": ("RAPTOR_LITE", 8),
}

# The faucet's asset holdings parsed from ASSET_SPEC:
# id -> {"base": int, "uid": int-or-None}
ASSETS = {}
for _part in (p.strip() for p in ASSET_SPEC.split(",")):
    if not _part:
        continue
    _bits = _part.split(":")
    ASSETS[_bits[0]] = {
        "base": int(_bits[1]),
        "uid": int(_bits[2]) if len(_bits) > 2 else None,
    }

def asset_name_dec(aid):
    return KNOWN_ASSETS.get(aid, (aid[:8].upper(), 0))

def asset_recv_txid(aid):
    # deterministic per asset, disjoint from the fixed a1/b2/e2/f3/c3 txids.
    # A crc32 is 8 hex digits: "016x"[:8] was all zeros, so every asset tx
    # shared one txid (S2 run 6 found it).
    return format(zlib.crc32(("recv:" + aid).encode()), "08x") * 8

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

def get_tx(txid, amount, marker, block, state_dir, require_marker=True,
           fee=0.0):
    # the birth-height pattern: confirmations grow with every subsequent
    # node call; the marker must exist before the tx is known (the CLI stub
    # writes it when it "broadcasts"). amount/fee are the SIGNED values Core
    # reports for the node wallet (positive = paid to a node address,
    # negative = the faucet sent the tx; see FAUCET_FEE_RTM).
    if require_marker and not os.path.exists(os.path.join(state_dir, marker)):
        return err(-5, "Invalid or non-wallet transaction id")
    seen = os.path.join(state_dir, marker + "_birth")
    if not os.path.exists(seen):
        with open(seen, "w") as fh:
            fh.write(str(block))
        birth = block
    else:
        with open(seen) as fh:
            birth = int(fh.read() or block)
    return {"amount": amount, "fee": fee,
            "confirmations": max(0, block - birth), "blockhash": "cc" * 32}

def asset_txids(state_dir):
    # lazy-read the asset tx logs so gettransaction knows their txids and
    # signs each from the node wallet's side: the asset receipts (written by
    # sendasset below) are the faucet's sends — 0 RTM moved, so the amount is
    # just the negative fee; the asset returns (the stub CLI's
    # asset_spend_log) pay a node address — 0 RTM, fee 0.
    out = {}
    for name, amount, fee in (("asset_recv_log", -FAUCET_FEE_RTM,
                               -FAUCET_FEE_RTM),
                              ("asset_spend_log", 0.0, 0.0)):
        p = os.path.join(state_dir, name)
        if not os.path.exists(p):
            continue
        with open(p) as fh:
            for line in fh:
                try:
                    rec = json.loads(line)
                except ValueError:
                    continue
                out[rec.get("txid")] = (amount, fee)
    return out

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
        # The stub distinguishes the 1 RTM receive from the 102 RTM future
        # topup by amount (the suite sends exactly one of each).
        amount = params[1] if len(params) > 1 else None
        if amount == 1.0:
            return RECV_TXID
        if amount == 102.0:
            with open(os.path.join(state_dir, "topup"), "w") as fh:
                fh.write("1\n")
            return TOPUP_TXID
        return err(-32, "stub: unexpected sendtoaddress amount %r" % (amount,))
    if method == "getnewaddress":
        return DEST_ADDR
    if method == "listunspentassets":
        # Core's listunspentassets entries (rpcassets.cpp): amount is the
        # raw base-unit integer; uniqueId only on unique assets.
        out = []
        for aid, h in ASSETS.items():
            entry = {"txid": asset_recv_txid(aid), "vout": 0,
                     "address": FAUCET_ADDR, "assetId": aid,
                     "amount": h["base"], "scriptPubKey": "",
                     "confirmations": 100, "spendable": True,
                     "solvable": True, "future": False,
                     "futureSpendable": False, "safe": True}
            if h["uid"] is not None:
                entry["uniqueId"] = h["uid"]
            out.append(entry)
        return out
    if method == "getassetdetailsbyid":
        aid = params[0] if params else ""
        if aid not in ASSETS:
            return err(-5, "Invalid asset id")
        name, dec = asset_name_dec(aid)
        return {"Asset_id": aid, "Asset_name": name,
                "Circulating_supply": 0, "MintCount": 0, "maxMintCount": 0,
                "owner": FAUCET_ADDR,
                "Isunique": ASSETS[aid]["uid"] is not None,
                "Updatable": False, "Decimalpoint": dec,
                "ReferenceHash": ""}
    if method == "sendasset":
        aid = params[0] if params else ""
        qty = params[1] if len(params) > 1 else None
        if aid not in ASSETS or qty is None:
            return err(-32, "stub: sendasset on an asset the faucet does not hold")
        _, dec = asset_name_dec(aid)
        amt = int(round(float(qty) * (10 ** dec)))   # units -> base units
        if amt <= 0 or amt > ASSETS[aid]["base"]:
            return err(-3, "stub: Invalid amount for asset")
        ASSETS[aid]["base"] -= amt
        txid = asset_recv_txid(aid)
        with open(os.path.join(state_dir, "asset_recv_log"), "a") as fh:
            fh.write(json.dumps({"txid": txid, "asset_id": aid,
                                 "units": str(qty)}) + "\n")
        # Core returns an object, not the bare string sendtoaddress returns
        # (rpcassets.cpp: result.pushKV("txid", ...)); S2 run 5 met it.
        return {"txid": txid}
    if method == "getblockhash":
        # P4-S1-R3: the resumed lock's block (the suite pins its address).
        return "bb" * 32
    if method == "getrawtransaction":
        if params and params[0] == DONE_SPEND_TXID:
            # S2 run 5: the done spend, looked up in its own block. Its
            # inputs: another coin plus STUB_NODE_DONE_VIN_LOCK (default the
            # stub CLI's lock; scenario S names a different tx).
            if len(params) < 3 or params[1] is not True or params[2] != DONE_BLOCKHASH:
                return err(-5, "No such mempool transaction. Use -txindex or provide a block hash")
            lock = os.environ.get("STUB_NODE_DONE_VIN_LOCK") or "f3" * 32
            return {"txid": DONE_SPEND_TXID, "version": 3, "type": 0,
                    "vin": [{"txid": "f1" * 32, "vout": 1},
                            {"txid": lock, "vout": 0}],
                    "vout": [{"value": 107.4999531, "valueSat": 10749995310, "n": 0,
                              "scriptPubKey": {"type": "pubkeyhash",
                                               "addresses": [DEST_ADDR]}}]}
        # P4-S1-R3: a verbose lookup WITH that block hash (the node has no
        # -txindex) returns a future-shaped tx: the 1 RTM lock to the stub
        # CLI's future address, plus change. STUB_NODE_LOCK_TYPE overrides
        # its type 7 (scenario S: a lock that is not a future tx).
        if len(params) < 3 or params[1] is not True or params[2] != "bb" * 32:
            return err(-5, "No such mempool transaction. Use -txindex or provide a block hash")
        ltype = int(os.environ.get("STUB_NODE_LOCK_TYPE") or "7")
        return {"txid": params[0], "version": 3, "type": ltype, "vout": [
            {"value": 1.0, "valueSat": 100000000, "n": 0,
             "scriptPubKey": {"type": "pubkeyhash",
                              "addresses": ["RSTUBFutureAddr000000000000000000000000000"]}},
            {"value": 0.99998766, "valueSat": 99998766, "n": 1,
             "scriptPubKey": {"type": "pubkeyhash", "addresses": [CHANGE_ADDR]}}]}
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
            return {"amount": -1.0, "fee": -FAUCET_FEE_RTM,
                    "confirmations": confs, "blockhash": "cc" * 32}
        if txid == SEND_TXID:
            # the node RECEIVED the 0.5 RTM from the test wallet: positive.
            r = get_tx(SEND_TXID, 0.5, "sent", block, state_dir)
            # Scenario V (P6-X67): once the node has reported the send's 2
            # confirmations (the suite's success), later reads fail the
            # nightly confirmed arm's way: "error" = an RPC error (-5),
            # "noconf" = a reply without `confirmations`, "stall" = the
            # depth stays at 2. Unset = the normal growing depth.
            mode = os.environ.get("STUB_NODE_SEND_AFTER_SUCCESS", "")
            if mode and "error" not in r:
                mark = os.path.join(state_dir, "send_success_seen")
                if os.path.exists(mark):
                    if mode == "error":
                        return err(-5, "Invalid or non-wallet transaction id")
                    if mode == "noconf":
                        del r["confirmations"]
                    elif mode == "stall":
                        r["confirmations"] = 2
                elif r["confirmations"] >= 2:
                    with open(mark, "w") as fh:
                        fh.write("1")
            return r
        if txid == TOPUP_TXID:
            # the faucet SENT the 102 RTM topup: negative (S2 saw Core
            # report -10200000000), the fee separate and negative too.
            return get_tx(TOPUP_TXID, -102.0, "topup", block, state_dir,
                          fee=-FAUCET_FEE_RTM)
        if txid == FUTSPEND_TXID:
            # the node RECEIVED the future-coin spend: positive, the stub
            # CLI's 2.5 RTM balance less the suite's 0.5 RTM keep.
            return get_tx(FUTSPEND_TXID, 2.0, "futspent", block, state_dir)
        if txid == DONE_SPEND_TXID:
            # S2 run 5: the earlier run's spend, long confirmed, paid the
            # node wallet (positive).
            return {"amount": 107.4999531, "fee": 0.0, "confirmations": 34,
                    "blockhash": DONE_BLOCKHASH}
        amounts = asset_txids(state_dir)
        if txid in amounts:
            # the asset log file IS the "broadcast" marker; the sign comes
            # from which log holds the txid (receipt: sent, return: paid)
            amt, fee = amounts[txid]
            return get_tx(txid, amt, "asset_tx_" + txid[:8],
                          block, state_dir, require_marker=False, fee=fee)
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
import json, os, sqlite3, sys, zlib

RECV_TXID = "a1" * 32
SEND_TXID = "b2" * 32
TOPUP_TXID = "e2" * 32
FUTURE_TXID = "f3" * 32
FUTSPEND_TXID = "c3" * 32
RECV_ADDR = "RSTUBReceiveAddr0000000000000000000000000"
TOPUP_ADDR = "RSTUBTopupAddr000000000000000000000000000"
FUTURE_ADDR = "RSTUBFutureAddr000000000000000000000000000"
XPUB = "xprubSTUB00000000000000000000000000000000000000000000"
MNEMONIC = "STUB-not-a-real-mnemonic"
MINER_FEE_SATS = 1234
FUTURE_SPECIAL_FEE_SATS = 10000000000   # spork 22's live value (100 RTM)
# the confirmed balance `balance` reports (scenario Q overrides it with
# STUB_CLI_BALANCE_SATS): the 1 RTM lock plus 1.5 RTM of other coins
BALANCE_SATS = 250000000
# rl-cli send amounts this stub knows: 0.5 RTM to the node (the send test)
# and the future spend, the balance less the suite's 0.5 RTM keep (S2 run 4).
SEND_AMOUNTS = {50000000: SEND_TXID, 200000000: FUTSPEND_TXID}

def log_cmd(sub):
    path = os.environ.get("STUB_CLI_LOG")
    if path:
        with open(path, "a") as fh:
            fh.write(sub + "\n")

def log_words(rows):
    # P6-X67 (scenario X): every status word this stub prints, one per
    # line, across every scenario; the selftest checks each against
    # rl-cli's status_word in crates/rl-cli/src/cli.rs.
    path = os.environ.get("STUB_CLI_WORDS_LOG")
    if path:
        with open(path, "a") as fh:
            for row in rows:
                fh.write("%s\n" % row.get("status"))

def emit(obj, code=0):
    print(json.dumps(obj))
    if code:
        sys.exit(code)

def state_path(data_dir):
    return os.path.join(data_dir, ".stub-cli.json")

def load_state(data_dir):
    p = state_path(data_dir)
    if os.path.exists(p):
        with open(p) as fh:
            return json.load(fh)
    return {"history_calls": 0, "send_history_calls": 0, "sent": False,
            "created": False, "receives": 0}

def save_state(data_dir, st):
    os.makedirs(data_dir, exist_ok=True)
    with open(state_path(data_dir), "w") as fh:
        json.dump(st, fh)

def node_state():
    return os.environ.get("STUB_NODE_STATE")

def opt(r, name):
    if name in r:
        return r[r.index(name) + 1]
    return None

def asset_spend_txid(n):
    # deterministic per spend number, disjoint from the recv txids (crc32 of
    # "recv:<id>") and the fixed a1/b2/e2/f3/c3 txids ("08x": see the stub
    # node's asset_recv_txid)
    return format(zlib.crc32(("spend:%d" % n).encode()), "08x") * 8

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
        # the wallet file (per-network layout) — a prior real create leaves
        # it there, and the end-of-run backup copies it. It is a real SQLite
        # DB carrying the asset_meta table (the rl-store v4 DDL, verbatim):
        # the suite's asset step seeds its verified row there.
        # Named after the wallet, like rl-core (wallet_runtime.rs:
        # wallets_dir/<name>.sqlite); S2 run 7 met the old main.sqlite.
        dbdir = os.path.join(data_dir, "main", "wallets")
        os.makedirs(dbdir, exist_ok=True)
        conn = sqlite3.connect(os.path.join(dbdir, (opt(rest, "--name") or "rl-test") + ".sqlite"))
        conn.execute(
            "CREATE TABLE IF NOT EXISTS asset_meta (\n"
            "    asset_id     TEXT    PRIMARY KEY,\n"
            "    name         TEXT    NOT NULL DEFAULT '',\n"
            "    decimals     INTEGER CHECK (decimals IS NULL OR (decimals >= 0 AND decimals <= 8)),\n"
            "    is_unique    INTEGER NOT NULL DEFAULT 0,\n"
            "    reference_hash TEXT  NOT NULL DEFAULT '',\n"
            "    source       TEXT    NOT NULL CHECK (source IN ('verified', 'unverified', 'raw')),\n"
            "    fetched_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))\n"
            ")"
        )
        conn.commit()
        conn.close()
        emit({"ok": True, "name": "rl-test", "created_at": 0,
              "mnemonic": MNEMONIC, "xpub": XPUB})
        return
    if sub == "xpub":
        log_cmd("xpub")
        emit({"ok": True, "xpub": XPUB})
        return
    if sub == "receive":
        log_cmd("receive")
        n = st.get("receives", 0)
        st["receives"] = n + 1
        save_state(data_dir, st)
        if n == 0:
            addr = RECV_ADDR      # receive_test's address (the 1 RTM)
        elif n == 1:
            addr = TOPUP_ADDR     # the 102 RTM topup destination
        elif n == 2:
            addr = FUTURE_ADDR    # the future lock's own address
        else:
            addr = "RSTUBRecvAddr%02d0000000000000000000000" % n
        emit({"ok": True, "address": addr})
        return
    if sub == "sync":
        log_cmd("sync")
        st["sync_calls"] = st.get("sync_calls", 0) + 1
        save_state(data_dir, st)
        # S2 run 3: scenario K checks the future wait's longer cap
        cap_log = os.environ.get("STUB_CLI_SYNC_CAPS")
        if cap_log:
            with open(cap_log, "a") as fh:
                fh.write("%s\n" % opt(rest, "--timeout"))
        # Fable 028a (P5-FX-028a): the fail-fast selftest script. With
        # STUB_CLI_SYNC_FAIL_N set, the first N sync calls exit 5 carrying a
        # phase error (the shape rl-cli now reports on exit 5); the rest
        # succeed. STUB_CLI_SYNC_FAIL_N=all fails every poll (the stuck shape
        # that must kill the run within 10 polls).
        fail_n = os.environ.get("STUB_CLI_SYNC_FAIL_N", "")
        if fail_n and (fail_n == "all" or st["sync_calls"] <= int(fail_n)):
            phase = os.environ.get("STUB_CLI_SYNC_FAIL_PHASE", "sml")
            err = os.environ.get("STUB_CLI_SYNC_FAIL_ERROR",
                                 "asset metadata fetch failed: timeout (stub)")
            sys.stderr.write("%s\n" % err)
            emit({"synced": False, "phase": phase, "phase_error": err,
                  "scanned_height": 97, "tip_height": 100,
                  "tip_hash": "dd" * 32, "tip_agreed": True,
                  "assets_resolved": 0}, code=5)
            return
        emit({"ok": True, "synced": True, "phase": "steady_state",
              "phase_error": None, "scanned_height": 100, "height": 100,
              "target_height": 100, "peers": 3, "eta_secs": 0,
              "tip_height": 100, "tip_hash": "dd" * 32,
              "tip_chainlocked": True, "tip_agreed": True,
              "assets_resolved": 0})
        return
    if sub == "history":
        ns = node_state()
        want = opt(rest, "--asset")
        if want is not None:
            # rl-core's history (queries.rs) filters by asset: with --asset,
            # only the txs that touch that asset; without it, only base RTM
            # txs (a tx that touches any asset is skipped). S2 run 6 waited
            # on an asset receipt in the base view. Here: the asset receipts
            # (the stub node wrote them on sendasset) and the asset spends
            # (this stub wrote them) of that asset, 0 RTM each.
            log_cmd("history --asset")
            rows = []
            for logname, net in (("asset_recv_log", 0),
                                 ("asset_spend_log", -MINER_FEE_SATS)):
                p = os.path.join(ns, logname) if ns else ""
                if not p or not os.path.exists(p):
                    continue
                with open(p) as fh:
                    for line in fh:
                        try:
                            rec = json.loads(line)
                        except ValueError:
                            continue
                        if rec.get("asset_id", "").lower() != want.lower():
                            continue
                        rows.append({"txid": rec["txid"], "height": 104,
                                     "timestamp": 0, "status": "confirmed",
                                     "instant_locked": False,
                                     "net_sats": net, "label": None})
            log_words(rows)
            emit({"ok": True, "transactions": rows})
            return
        topup_seen = bool(ns) and os.path.exists(os.path.join(ns, "topup"))
        st["history_calls"] += 1
        if st["sent"]:
            st["send_history_calls"] += 1
        if st.get("fut_sent"):
            st["fut_history_calls"] = st.get("fut_history_calls", 0) + 1
        if topup_seen:
            st["topup_history_calls"] = st.get("topup_history_calls", 0) + 1
        save_state(data_dir, st)
        log_cmd("history")
        rows = []
        n = st["history_calls"]
        # rl-cli's words since P6-BADGE-2 (cli.rs status_word): unconfirmed
        # 0/6 (not in a block), unconfirmed n/6 (in a block, n < 6),
        # confirmed (Final). Scenario H caps the CLI below confirmed (never
        # Final): the suite must succeed at 2 confirmations without ever
        # seeing Final.
        top = os.environ.get("STUB_CLI_MAX_STATUS", "confirmed")
        def status_for(calls):
            if calls <= 1:
                return "unconfirmed 0/6"
            if calls == 2:
                return "unconfirmed 2/6"
            return top
        def height_for(status, h):
            return None if status == "unconfirmed 0/6" else h
        recv_status = status_for(n)
        rows.append({"txid": RECV_TXID,
                     "height": height_for(recv_status, 100),
                     "timestamp": 0, "status": recv_status,
                     "instant_locked": False,
                     "net_sats": 100000000, "label": None})
        if st["sent"]:
            m = st["send_history_calls"]
            send_status = status_for(m)
            send_is = os.environ.get("STUB_CLI_SEND_INSTANT") == "1"
            # Scenario T2 (P6-X67, P6-X57 review C1): rl-cli's status_word
            # reads an InstantSend-locked tx `confirmed` from its first
            # block (`locked && in_block`), so the IS send skips the n/6
            # words: `confirmed` from its first read in a block, while the
            # node's depth is still 0.
            if send_is and send_status != "unconfirmed 0/6":
                send_status = "confirmed"
            rows.append({"txid": SEND_TXID,
                         "height": height_for(send_status, 101),
                         "timestamp": 0, "status": send_status,
                         "instant_locked": send_is,
                         "net_sats": -(50000000 + MINER_FEE_SATS), "label": None})
        if topup_seen:
            t = st.get("topup_history_calls", 1)
            topup_status = status_for(t)
            rows.append({"txid": TOPUP_TXID,
                         "height": height_for(topup_status, 102),
                         "timestamp": 0, "status": topup_status,
                         "instant_locked": False,
                         "net_sats": 10200000000, "label": None})
        if st.get("fut_sent"):
            f = st.get("fut_history_calls", 1)
            fut_status = status_for(f)
            rows.append({"txid": FUTSPEND_TXID,
                         "height": height_for(fut_status, 103),
                         "timestamp": 0, "status": fut_status,
                         "instant_locked": False,
                         "net_sats": -(200000000 + MINER_FEE_SATS), "label": None})
        # S2 run 5 (scenarios R/S): an earlier run's lock, long confirmed
        # (the suite reads its height; the lock pays the wallet itself, so
        # the net is the fees)
        done_lock = os.environ.get("STUB_CLI_DONE_LOCK", "")
        if done_lock:
            rows.append({"txid": done_lock, "height": 98, "timestamp": 0,
                         "status": "confirmed", "instant_locked": False,
                         "net_sats": -(FUTURE_SPECIAL_FEE_SATS + MINER_FEE_SATS),
                         "label": None})
        # no asset txs here: the base view skips them (see --asset above)
        log_words(rows)
        emit({"ok": True, "transactions": rows})
        return
    if sub == "balance":
        log_cmd("balance")
        emit({"ok": True,
              "confirmed_sats": int(os.environ.get("STUB_CLI_BALANCE_SATS") or BALANCE_SATS),
              "unconfirmed_sats": 0, "future_locked_sats": 0})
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
        if amount not in SEND_AMOUNTS or not to:
            sys.stderr.write("stub-cli: unexpected send (to=%s amount=%s)\n" % (to, amount))
            sys.exit(1)
        txid = SEND_AMOUNTS[amount]
        if amount == 50000000:
            st["sent"] = True
            marker = "sent"
            inputs = []
        else:
            st["fut_sent"] = True
            marker = "futspent"
            # the spend takes every coin, the 1 RTM future lock included;
            # scenario P (P4-S1-R3) sets STUB_CLI_FUTSPEND_ADDR so the 1 RTM
            # coin is a different one (the receive's) instead
            inputs = [{"address": TOPUP_ADDR, "value_sats": 150000000, "is_ours": True},
                      {"address": os.environ.get("STUB_CLI_FUTSPEND_ADDR") or FUTURE_ADDR,
                       "value_sats": 100000000, "is_ours": True}]
        save_state(data_dir, st)
        ns = node_state()
        if ns:
            os.makedirs(ns, exist_ok=True)
            with open(os.path.join(ns, marker), "w") as fh:
                fh.write("1\n")
        emit({"ok": True, "confirmed": True, "txid": txid,
              "draft": {"id": 1, "miner_fee_sats": MINER_FEE_SATS,
                        "special_fee_sats": 0, "size_bytes": 225,
                        "warnings": [], "inputs": inputs, "outputs": []}})
        return
    if sub == "future":
        verb = rest[0] if rest else ""
        r = rest[1:]
        if verb == "send":
            if not (os.environ.get("RL_VAULT_PASSWORD") or ""):
                sys.stderr.write(
                    "stub-cli: future send refused — RL_VAULT_PASSWORD is unset or empty\n")
                sys.exit(3)
            to = opt(r, "--to")
            amount = opt(r, "--amount")
            after = opt(r, "--after-blocks")
            log_cmd("future send")
            if to != FUTURE_ADDR or amount != "100000000" or after != "2":
                sys.stderr.write(
                    "stub-cli: unexpected future send (to=%s amount=%s after=%s)\n"
                    % (to, amount, after))
                sys.exit(1)
            st["fut_built"] = True
            save_state(data_dir, st)
            emit({"ok": True, "confirmed": True, "txid": FUTURE_TXID,
                  "draft": {"id": 1, "miner_fee_sats": MINER_FEE_SATS,
                            "special_fee_sats": FUTURE_SPECIAL_FEE_SATS,
                            "size_bytes": 325, "warnings": [],
                            "inputs": [{"address": TOPUP_ADDR,
                                        "value_sats": 10200000000,
                                        "is_ours": True}],
                            "outputs": [{"address": FUTURE_ADDR,
                                         "value_sats": 100000000,
                                         "is_ours": True}]}})
            return
        if verb == "list":
            log_cmd("future list")
            n = st.get("future_list_calls", 0) + 1
            st["future_list_calls"] = n
            save_state(data_dir, st)
            pre = os.environ.get("STUB_CLI_PRESEEDED_LOCK", "")
            if pre:
                # P4-S1-F2 resume: the wallet already holds an earlier run's
                # lock — confirmed long ago and matured (trigger fired), so
                # wait_future_ready/spendable pass on the first poll.
                emit({"ok": True, "tip_height": 103, "locks": [
                    {"txid": pre, "amount_sats": 100000000,
                     "maturity": 2, "lock_time": None,
                     "confirmed_height": 98, "confirmed_time": 0,
                     "spendable": True, "countdown": None}]})
                return
            if not st.get("fut_built"):
                emit({"ok": True, "tip_height": 100, "locks": []})
                return
            if n <= 1:
                # the lock is not confirmed in the ledger yet
                tip = 100
                lock = {"txid": FUTURE_TXID, "amount_sats": 100000000,
                        "maturity": 2, "lock_time": None,
                        "confirmed_height": None, "confirmed_time": None,
                        "spendable": False, "countdown": {"blocks_left": 2}}
            elif n == 2:
                # confirmed: tip 101 - height 100 + 1 = 2 confirmations
                tip = 101
                lock = {"txid": FUTURE_TXID, "amount_sats": 100000000,
                        "maturity": 2, "lock_time": None,
                        "confirmed_height": 100, "confirmed_time": 0,
                        "spendable": False,
                        "countdown": {"blocks_left": 1}}
            else:
                # the trigger fired: the tip advanced past maturity
                tip = 103
                lock = {"txid": FUTURE_TXID, "amount_sats": 100000000,
                        "maturity": 2, "lock_time": None,
                        "confirmed_height": 100, "confirmed_time": 0,
                        "spendable": True, "countdown": None}
            emit({"ok": True, "tip_height": tip, "locks": [lock]})
            return
        sys.stderr.write("stub-cli: unknown future verb %s\n" % verb)
        sys.exit(1)
    if sub == "asset":
        verb = rest[0] if rest else ""
        r = rest[1:]
        if verb != "send":
            sys.stderr.write("stub-cli: unknown asset verb %s\n" % verb)
            sys.exit(1)
        if not (os.environ.get("RL_VAULT_PASSWORD") or ""):
            sys.stderr.write(
                "stub-cli: asset send refused — RL_VAULT_PASSWORD is unset or empty\n")
            sys.exit(3)
        asset_id = opt(r, "--asset")
        to = opt(r, "--to")
        amount = opt(r, "--amount")
        uid = opt(r, "--unique-id")
        log_cmd("asset send")
        if not asset_id or not to or not amount:
            sys.stderr.write(
                "stub-cli: unexpected asset send (asset=%s to=%s amount=%s unique=%s)\n"
                % (asset_id, to, amount, uid))
            sys.exit(1)
        k = st.get("asset_sends", 0) + 1
        st["asset_sends"] = k
        save_state(data_dir, st)
        txid = asset_spend_txid(k)
        ns = node_state()
        if ns:
            os.makedirs(ns, exist_ok=True)
            with open(os.path.join(ns, "asset_spend_log"), "a") as fh:
                fh.write(json.dumps({"txid": txid, "asset_id": asset_id}) + "\n")
        emit({"ok": True, "confirmed": True, "txid": txid,
              "draft": {"id": k, "miner_fee_sats": MINER_FEE_SATS,
                        "special_fee_sats": None, "size_bytes": 225,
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
        # $6 = rpc log, $7 = asset spec "id:base[:uniqueId][,...]"
        # (what the faucet wallet holds; empty = none)
        python3 "$WORK/stub_node.py" "$2" "$3" "$4" "$5" "$6" "${7:-}" &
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
        # $5 = birth height, $6 = data dir. Writes the env file exactly the
        # way a prior run's wallet_ensure would have (umask 077 subshell,
        # born 0600) so scenario E seeds the reuse path, and the wallet
        # file a prior real create would have left behind.
        (
            umask 077
            printf 'RL_TEST_WALLET=%s\nRL_TEST_PASSWORD=%s\nRL_TEST_XPUB=%s\nRL_TEST_BIRTH=%s\n' \
                "$1" "$2" "$3" "$5" > "$4"
            mkdir -p "$6/main/wallets"
            printf 'stub-wallet-db\n' > "$6/main/wallets/$1.sqlite"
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
    # P6-W5b: the dry-run of the nightly profile prints the nightly step
    # and still stops before any wallet RPC.
    env RL_ALLOW_MAINNET_SPEND=1 \
        RL_RPC_URL="http://127.0.0.1:18794" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/C-data" \
        RL_SPEND_ENV_FILE="$WORK/C-env" STUB_CLI_LOG="$WORK/C-cli.log" \
        sh "$SUITE_ABS" --dry-run --nightly > "$WORK/C-n.out" 2> "$WORK/C-n.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "C(n): dry-run --nightly exits 0 (rc=$RC)" $?
    grep -q 'would: (nightly) after the send reaches 2 confirmations' "$WORK/C-n.out"; \
        check "C(n): the plan prints the nightly step" $?
    grep -q 'dry-run complete' "$WORK/C-n.out"; \
        check "C(n): the dry-run completes without wallet RPC" $?
    [ ! -s "$WORK/C-rpc.log" ]; check "C(n): still zero node RPC calls" $?
    stop_node "$WORK/node-C.pid"

    printf 'mainnet-spend: selftest — scenario D (full receive+send happy path on stubs)\n'
    start_node "$WORK/node-D.pid" 18795 25 0 "$WORK/D-state" "$WORK/D-rpc.log"
    wait_port 18795 || fail_top "stub node (port 18795) did not come up"
    find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/D-bk-before"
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
             and (.final_s == null or .final_s >= .confirmed_s)
             and (.send_final_s == null)
             and (.send_final_height == null)' >/dev/null 2>&1
        check "D: JSON line carries all fields with consistent timing (final_s null when Final unseen; the normal profile never waits for the send's Final)" $?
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
        grep '^{\"recv_txid\":' "$WORK/D.out" | tail -n1 | jq -e \
            '(.assets == [])
             and (.future_txid | test("^[0-9a-f]{64}$"))
             and (.future_spend_txid | test("^[0-9a-f]{64}$"))
             and (.future_topup_sats == 10200000000)
             and (.future_special_fee_sats == 10000000000)' >/dev/null 2>&1
        check "D: JSON carries the future fields (special fee 100 RTM) and empty assets (SKIP)" $?
        grep -q '^future send$' "$WORK/D-cli.log"; check "D: rl-cli future send ran" $?
        if [ "$(grep -c '^future list$' "$WORK/D-cli.log")" -ge 2 ]; then RC=0; else RC=1; fi
        check "D: rl-cli future list polled (ready + spendable)" "$RC"
        grep -q '^asset send$' "$WORK/D-cli.log"; check "D: no asset send (faucet holds none -> SKIP)" $((1 - $?))
        grep -q '^sendasset$' "$WORK/D-rpc.log"; check "D: no node sendasset (faucet holds none)" $((1 - $?))
        grep -q '^listunspentassets$' "$WORK/D-rpc.log"; check "D: the faucet holdings were read" $?
        grep -q 'asset: SKIP' "$WORK/D.out"; check "D: the asset step reported SKIP" $?
        WORDS_D="$WORK/rl-test.words"
        if [ "$(stat -c %a "$WORDS_D" 2>/dev/null)" = "600" ]; then RC=0; else RC=1; fi
        check "D: the words file is mode 600" "$RC"
        printf '%s\n' "STUB-not-a-real-mnemonic" > "$WORK/D-mnemonic-expected"
        cmp -s "$WORDS_D" "$WORK/D-mnemonic-expected"; check "D: the words file holds the one-shot mnemonic" $?
        grep -qF "STUB-not-a-real-mnemonic" "$WORK/D.out" "$WORK/D.err"; check "D: the mnemonic never lands in the output" $((1 - $?))
        find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/D-bk-after"
        BACKUP_D=$(comm -13 "$WORK/D-bk-before" "$WORK/D-bk-after" | head -n1)
        [ -n "$BACKUP_D" ] && BACKUP_D="$WORK/backups/$BACKUP_D"
        [ -n "$BACKUP_D" ]; check "D: the end-of-run wallet backup was written" $?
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
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/E-env" 1464000 \
        "$WORK/E-data"
    find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/E-bk-before"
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
        find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/E-bk-after"
        BACKUP_E=$(comm -13 "$WORK/E-bk-before" "$WORK/E-bk-after" | head -n1)
        [ -n "$BACKUP_E" ] && BACKUP_E="$WORK/backups/$BACKUP_E"
        [ -n "$BACKUP_E" ]; check "E: the end-of-run wallet backup was written" $?
        if [ -n "$BACKUP_E" ]; then
            [ "$(stat -c %a "$BACKUP_E")" = "600" ]; check "E: the backup is mode 600" $?
            grep -q 'stub-wallet-db' "$BACKUP_E"; check "E: the backup is the wallet file" $?
        fi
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

    printf 'mainnet-spend: selftest — scenario H (P3-G-F5: success at 2 confirmations — CLI capped at unconfirmed 5/6, node >= 2, never final -> PASS with final_s null)\n'
    start_node "$WORK/node-H.pid" 18799 25 0 "$WORK/H-state" "$WORK/H-rpc.log"
    wait_port 18799 || fail_top "stub node (port 18799) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/H-state" \
        STUB_CLI_MAX_STATUS="unconfirmed 5/6" \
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
        grep -q 'reached 2 confirmations at .* (CLI: unconfirmed [1-5]/6, node: [0-9]*)' "$WORK/H.out"; \
            check "H: success logged at CLI unconfirmed n/6 plus node confs" $?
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
        grep -q 'reached 2 confirmations at .* (CLI: [a-z0-9/ ]*, node: 2)' "$WORK/I.out"; \
            check "I: success only once the node read 2 confirmations" $?
        if [ "$(grep -c '^gettransaction$' "$WORK/I-rpc.log")" -ge 3 ]; then RC=0; else RC=1; fi
        check "I: the node was re-polled until it read 2 (>= 3 gettransaction calls)" $RC
    else
        sed 's/^/  /' "$WORK/I.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL I: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-I.pid"

    printf 'mainnet-spend: selftest — scenario J (P4-S1: a fresh wallet keeps its one-shot words in a mode-600 file; the mnemonic is never printed)\n'
    start_node "$WORK/node-J.pid" 18801 25 0 "$WORK/J-state" "$WORK/J-rpc.log"
    wait_port 18801 || fail_top "stub node (port 18801) did not come up"
    find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/J-bk-before"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/J-state" \
        RL_RPC_URL="http://127.0.0.1:18801" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/J-data" \
        RL_SPEND_ENV_FILE="$WORK/J-env" STUB_CLI_LOG="$WORK/J-cli.log" \
        sh "$SUITE_ABS" > "$WORK/J.out" 2> "$WORK/J.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "J: run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        WORDS_J="$WORK/rl-test.words"
        if [ "$(stat -c %a "$WORDS_J" 2>/dev/null)" = "600" ]; then RC=0; else RC=1; fi
        check "J: the words file is mode 600" "$RC"
        printf '%s\n' "STUB-not-a-real-mnemonic" > "$WORK/J-mnemonic-expected"
        cmp -s "$WORDS_J" "$WORK/J-mnemonic-expected"; \
            check "J: the words file holds the one-shot mnemonic" $?
        grep -qF "STUB-not-a-real-mnemonic" "$WORK/J.out" "$WORK/J.err"; \
            check "J: the mnemonic is never printed" $((1 - $?))
        grep -qi 'mnemonic' "$WORK/J-env"; \
            check "J: the mnemonic never lands in the env file" $((1 - $?))
        grep -q '^create$' "$WORK/J-cli.log"; check "J: a fresh wallet was created" $?
        find "$WORK/backups" -maxdepth 1 -type f -printf '%f\n' 2>/dev/null | sort > "$WORK/J-bk-after"
        BACKUP_J=$(comm -13 "$WORK/J-bk-before" "$WORK/J-bk-after" | head -n1)
        [ -n "$BACKUP_J" ] && BACKUP_J="$WORK/backups/$BACKUP_J"
        [ -n "$BACKUP_J" ]; check "J: the end-of-run wallet backup was written" $?
        if [ -n "$BACKUP_J" ]; then
            [ "$(stat -c %a "$BACKUP_J")" = "600" ]; check "J: the backup is mode 600" $?
            cmp -s "$BACKUP_J" "$WORK/J-data/main/wallets/$WALLET_NAME.sqlite"; \
                check "J: the backup is the wallet file" $?
        fi
    else
        sed 's/^/  /' "$WORK/J.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL J: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-J.pid"

    printf 'mainnet-spend: selftest — scenario K (P4-S1: the future happy path — 102 RTM topup, future list ready+spendable, spend of the future coin)\n'
    start_node "$WORK/node-K.pid" 18802 25 0 "$WORK/K-state" "$WORK/K-rpc.log"
    wait_port 18802 || fail_top "stub node (port 18802) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/K-state" \
        RL_RPC_URL="http://127.0.0.1:18802" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/K-data" \
        RL_SPEND_ENV_FILE="$WORK/K-env" STUB_CLI_LOG="$WORK/K-cli.log" \
        STUB_CLI_SYNC_CAPS="$WORK/K-sync-caps.log" \
        sh "$SUITE_ABS" > "$WORK/K.out" 2> "$WORK/K.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "K: run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q 'topup — the node faucet sends 102 RTM' "$WORK/K.out"; \
            check "K: the 102 RTM topup ran" $?
        grep -q 'the future coin — 200000000 sats (the balance 250000000 less 50000000 kept' "$WORK/K.out"; \
            check "K: the future spend sends the balance less the 0.5 RTM keep" $?
        grep -q '^balance$' "$WORK/K-cli.log"; check "K: rl-cli balance was asked before the spend" $?
        grep -q 'the spend draft includes the future coin' "$WORK/K.out"; \
            check "K: the spend draft picked the future coin" $?
        grep -q 'the trigger fired' "$WORK/K.out"; \
            check "K: the future turned spendable at its trigger" $?
        if [ "$(grep -c 'reached 2 confirmations at' "$WORK/K.out")" -ge 4 ]; then RC=0; else RC=1; fi
        check "K: receive, topup, send and future spend all reached 2 confirmations" "$RC"
        grep -q '^future send$' "$WORK/K-cli.log"; check "K: rl-cli future send ran" $?
        if [ "$(grep -c '^future list$' "$WORK/K-cli.log")" -ge 2 ]; then RC=0; else RC=1; fi
        check "K: rl-cli future list polled for the trigger" "$RC"
        # P5-FX-CATCHUP (P5-G-PF2): the first sync of the run is the one long
        # catch-up sync (600 s cap); every later sync keeps its own cap —
        # the future wait stays at 600 s, the other waits at 20 s.
        [ "$(head -n1 "$WORK/K-sync-caps.log")" = "600s" ]; \
            check "K: the first sync is the one long catch-up sync (600 s cap)" $?
        tail -n +2 "$WORK/K-sync-caps.log" | grep -q '^600s$'; \
            check "K: the future wait syncs with the 600 s cap" $?
        tail -n +2 "$WORK/K-sync-caps.log" | grep -q '^20s$'; \
            check "K: the other waits keep the 20 s cap" $?
        grep -q '^asset send$' "$WORK/K-cli.log"; \
            check "K: no asset send (faucet holds none -> SKIP)" $((1 - $?))
        grep '^{\"recv_txid\":' "$WORK/K.out" | tail -n1 | jq -e \
            '(.assets == [])
             and (.future_topup_sats == 10200000000)
             and (.future_special_fee_sats == 10000000000)
             and (.future_txid | test("^[0-9a-f]{64}$"))
             and (.future_spend_txid | test("^[0-9a-f]{64}$"))
             and (.future_spend_sats == 200000000)' >/dev/null 2>&1
        check "K: JSON carries the future fields (special fee 100 RTM, spend 2 RTM, assets SKIP)" $?
    else
        sed 's/^/  /' "$WORK/K.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL K: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-K.pid"

    printf 'mainnet-spend: selftest — scenario L (P4-S1: asset step — the faucet holds INODEZ (decimals 0, 1 unit) + RAPTOR_LITE (decimals 8, 0.12345678 units); one sendasset + asset send per held asset)\n'
    start_node "$WORK/node-L.pid" 18803 25 0 "$WORK/L-state" "$WORK/L-rpc.log" \
        "e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936:5,5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352:123456780"
    wait_port 18803 || fail_top "stub node (port 18803) did not come up"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/L-state" \
        RL_RPC_URL="http://127.0.0.1:18803" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/L-data" \
        RL_SPEND_ENV_FILE="$WORK/L-env" STUB_CLI_LOG="$WORK/L-cli.log" \
        sh "$SUITE_ABS" > "$WORK/L.out" 2> "$WORK/L.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "L: run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        if [ "$(grep -c '^sendasset$' "$WORK/L-rpc.log")" = "2" ]; then RC=0; else RC=1; fi
        check "L: the node sent each held asset (sendasset x2)" "$RC"
        grep -q '^getassetdetailsbyid$' "$WORK/L-rpc.log"; \
            check "L: the asset details were read from the node" $?
        if [ "$(grep -c '^asset send$' "$WORK/L-cli.log")" = "2" ]; then RC=0; else RC=1; fi
        check "L: the wallet self-transferred each asset (asset send x2)" "$RC"
        if [ "$(grep -c '^history --asset$' "$WORK/L-cli.log")" -ge 4 ]; then RC=0; else RC=1; fi
        check "L: every asset wait read the history under --asset (S2 run 6)" "$RC"
        L_JSON=$(grep '^{\"recv_txid\":' "$WORK/L.out" | tail -n1)
        L_ASSETS=$(printf '%s' "$L_JSON" | jq -c '.assets')
        printf '%s' "$L_ASSETS" | jq -e 'length == 2' >/dev/null; \
            check "L: both assets are in the JSON result" $?
        printf '%s' "$L_ASSETS" | jq -e \
            '[.[] | .recv_txid, .spend_txid] | (unique | length) == 4' >/dev/null; \
            check "L: the four asset txids are distinct" $?
        printf '%s' "$L_ASSETS" | jq -e \
            '[.[] | select(.asset_id == "e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936")] as $a
             | ($a | length) == 1 and $a[0].decimals == 0 and $a[0].units == "1"
               and ($a[0].recv_txid | test("^[0-9a-f]{64}$"))
               and ($a[0].spend_txid | test("^[0-9a-f]{64}$"))' >/dev/null; \
            check "L: INODEZ moved 1 unit (decimals 0) with both txids" $?
        printf '%s' "$L_ASSETS" | jq -e \
            '[.[] | select(.asset_id == "5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352")]
             | length == 1 and .[0].decimals == 8 and .[0].units == "0.12345678"' >/dev/null; \
            check "L: RAPTOR_LITE moved 0.12345678 units (all 8 decimals)" $?
        [ ! -e "$WORK/L-data/main/wallets/main.sqlite" ]; \
            check "L: no stray main.sqlite (the wallet file is named after the wallet, S2 run 7)" $?
        python3 - "$WORK/L-data/main/wallets/$WALLET_NAME.sqlite" \
            "$INODEZ_ID" 0 "$RAPTOR_LITE_ID" 8 <<'LDB'
import sqlite3, sys
db, i0, d0, i1, d1 = sys.argv[1:6]
d0, d1 = int(d0), int(d1)
conn = sqlite3.connect(db)
rows = {r[0]: (r[1], r[2]) for r in conn.execute(
    "SELECT asset_id, source, decimals FROM asset_meta")}
ok = rows.get(i0) == ("verified", d0) and rows.get(i1) == ("verified", d1)
sys.exit(0 if ok else 1)
LDB
        check "L: both seeded asset_meta rows are 'verified' with the node's decimals" $?
    else
        sed 's/^/  /' "$WORK/L.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL L: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-L.pid"

    printf 'mainnet-spend: selftest — scenario M (P4-S1: asset absent — the faucet holds no asset -> SKIP, not FAIL, on the reuse path)\n'
    start_node "$WORK/node-M.pid" 18804 25 0 "$WORK/M-state" "$WORK/M-rpc.log"
    wait_port 18804 || fail_top "stub node (port 18804) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/M-env" 1464000 \
        "$WORK/M-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/M-state" \
        RL_RPC_URL="http://127.0.0.1:18804" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/M-data" \
        RL_SPEND_ENV_FILE="$WORK/M-env" STUB_CLI_LOG="$WORK/M-cli.log" \
        sh "$SUITE_ABS" > "$WORK/M.out" 2> "$WORK/M.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "M: run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q 'asset: SKIP — the faucet wallet holds no asset' "$WORK/M.out"; \
            check "M: the asset step reported SKIP" $?
        grep -q '^listunspentassets$' "$WORK/M-rpc.log"; \
            check "M: the faucet holdings were read" $?
        grep -q '^sendasset$' "$WORK/M-rpc.log"; \
            check "M: no sendasset (nothing held)" $((1 - $?))
        grep -q '^asset send$' "$WORK/M-cli.log"; \
            check "M: no asset send (nothing held)" $((1 - $?))
        grep -q '^create$' "$WORK/M-cli.log"; \
            check "M: no wallet create (reuse path, no words file written)" $((1 - $?))
        grep '^{\"recv_txid\":' "$WORK/M.out" | tail -n1 | jq -e '.assets == []' >/dev/null; \
            check "M: the JSON carries empty assets" $?
    else
        sed 's/^/  /' "$WORK/M.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL M: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-M.pid"

    printf 'mainnet-spend: selftest — scenario N (P4-S1-F2: resume run — RL_SPEND_RESUME_FUTURE reuses the pre-seeded lock: no 102 RTM topup, no future send, the spend picks the lock)\n'
    start_node "$WORK/node-N.pid" 18805 25 0 "$WORK/N-state" "$WORK/N-rpc.log"
    wait_port 18805 || fail_top "stub node (port 18805) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/N-env" 1464000 \
        "$WORK/N-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/N-state" \
        RL_RPC_URL="http://127.0.0.1:18805" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/N-data" \
        RL_SPEND_ENV_FILE="$WORK/N-env" STUB_CLI_LOG="$WORK/N-cli.log" \
        STUB_CLI_PRESEEDED_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_RESUME_FUTURE="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        sh "$SUITE_ABS" > "$WORK/N.out" 2> "$WORK/N.err"
    RC=$?
    [ "$RC" -eq 0 ]; check "N: run exits 0 (rc=$RC)" $RC
    if [ "$RC" -eq 0 ]; then
        grep -q 'resume verified' "$WORK/N.out"; \
            check "N: the lock was verified in the future list before any send" $?
        grep -q 'resuming f3f3f3.* (no new lock, no special fee)' "$WORK/N.out"; \
            check "N: the run reports it resuming (no new lock)" $?
        grep -q 'topup — the node faucet sends 102 RTM' "$WORK/N.out"; \
            check "N: no 102 RTM topup" $((1 - $?))
        if [ "$(grep -c '^sendtoaddress$' "$WORK/N-rpc.log")" = "1" ]; then RC=0; else RC=1; fi
        check "N: exactly one sendtoaddress (the 1 RTM receive; the topup never ran)" "$RC"
        grep -q '^future send$' "$WORK/N-cli.log"; \
            check "N: no rl-cli future send (the lock was reused)" $((1 - $?))
        if [ "$(grep -c '^receive$' "$WORK/N-cli.log")" = "1" ]; then RC=0; else RC=1; fi
        check "N: exactly one receive (no topup/future address requested)" "$RC"
        grep -q 'the spend draft includes the future coin' "$WORK/N.out"; \
            check "N: the spend picked the resumed lock" $?
        grep -q 'the future coin — 200000000 sats (the balance 250000000 less 50000000 kept' "$WORK/N.out"; \
            check "N: the resumed spend sends the balance less the 0.5 RTM keep" $?
        grep -q 'pays 100000000 sats to RSTUBFutureAddr.* (pinned via the node, block 98)' "$WORK/N.out"; \
            check "N: the lock's address was pinned via the node (block 98)" $?
        grep -q '^getrawtransaction$' "$WORK/N-rpc.log"; \
            check "N: getrawtransaction was asked for the lock" $?
        grep -q 'future(resume)' "$WORK/N.out"; \
            check "N: the run report says the run was a resume" $?
        grep '^{"recv_txid":' "$WORK/N.out" | tail -n1 | jq -e \
            '(.future_mode == "resume")
             and (.future_txid == "f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3")
             and (.future_topup_sats == 0)
             and (.future_special_fee_sats == 0)
             and (.future_spend_txid | test("^[0-9a-f]{64}$"))' >/dev/null 2>&1
        check "N: JSON reports future_mode resume, zero topup, zero special fee" $?
    else
        sed 's/^/  /' "$WORK/N.err" >&2
        FAIL_N=$((FAIL_N + 1))
        printf '  FAIL N: skipping detail checks (run failed)\n' >&2
    fi
    stop_node "$WORK/node-N.pid"

    printf 'mainnet-spend: selftest — scenario O (P4-S1-F2: resume with an unknown txid — fails before any RPC that moves funds)\n'
    start_node "$WORK/node-O.pid" 18806 25 0 "$WORK/O-state" "$WORK/O-rpc.log"
    wait_port 18806 || fail_top "stub node (port 18806) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/O-env" 1464000 \
        "$WORK/O-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/O-state" \
        RL_RPC_URL="http://127.0.0.1:18806" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/O-data" \
        RL_SPEND_ENV_FILE="$WORK/O-env" STUB_CLI_LOG="$WORK/O-cli.log" \
        STUB_CLI_PRESEEDED_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_RESUME_FUTURE="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" \
        sh "$SUITE_ABS" > "$WORK/O.out" 2> "$WORK/O.err"
    RC=$?
    [ "$RC" -ne 0 ]; check "O: run exits non-zero (rc=$RC)" $?
    grep -q 'not an unspent lock in the wallet' "$WORK/O.err"; \
        check "O: the unknown txid was rejected against the future list" $?
    grep -q 'resume verified' "$WORK/O.out"; \
        check "O: the run never verified the unknown txid" $((1 - $?))
    grep -q '^sendtoaddress$' "$WORK/O-rpc.log"; \
        check "O: no sendtoaddress (nothing moved before the abort)" $((1 - $?))
    grep -q '^getnewaddress$' "$WORK/O-rpc.log"; \
        check "O: no getnewaddress (no send-side RPC attempted)" $((1 - $?))
    grep -q '^receive$' "$WORK/O-cli.log"; \
        check "O: no rl-cli receive (abort is before the receive step)" $((1 - $?))
    grep -q '^send$' "$WORK/O-cli.log"; \
        check "O: no rl-cli send" $((1 - $?))
    grep -q '^future send$' "$WORK/O-cli.log"; \
        check "O: no rl-cli future send" $((1 - $?))
    grep -q '^future list$' "$WORK/O-cli.log"; \
        check "O: the future list was read for the check itself" $?
    stop_node "$WORK/node-O.pid"

    printf 'mainnet-spend: selftest — scenario P (P4-S1-R3: resume run whose spend picks a different 1 RTM coin — must FAIL)\n'
    start_node "$WORK/node-P.pid" 18807 25 0 "$WORK/P-state" "$WORK/P-rpc.log"
    wait_port 18807 || fail_top "stub node (port 18807) did not come up"
    preseed_env "$WALLET_NAME" "selftest-reuse-pw-0123456789" \
        "xprubSTUB00000000000000000000000000000000000000000000" "$WORK/P-env" 1464000 \
        "$WORK/P-data"
    env RL_ALLOW_MAINNET_SPEND=1 RL_SPEND_POLL_SECS=1 STUB_NODE_STATE="$WORK/P-state" \
        RL_RPC_URL="http://127.0.0.1:18807" RL_RPC_COOKIE="$COOK" \
        RL_SPEND_CLI="$WORK/stub_cli.py" RL_SPEND_DATA_DIR="$WORK/P-data" \
        RL_SPEND_ENV_FILE="$WORK/P-env" STUB_CLI_LOG="$WORK/P-cli.log" \
        STUB_CLI_PRESEEDED_LOCK="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        RL_SPEND_RESUME_FUTURE="f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3" \
        STUB_CLI_FUTSPEND_ADDR="RSTUBReceiveAddr0000000000000000000000000" \
        sh "$SUITE_ABS" > "$WORK/P.out" 2> "$WORK/P.err"
    RC=$?
    [ "$RC" -ne 0 ]; check "P: run exits non-zero (rc=$RC)" $?
    grep -q 'does not include the resumed lock' "$WORK/P.err"; \
        check "P: the wrong-coin spend was rejected by the pinned check" $?
    grep -q 'the spend draft includes the future coin' "$WORK/P.out"; \
        check "P: the run never claimed it spent the lock" $((1 - $?))
    stop_node "$WORK/node-P.pid"

    selftest_w1
    selftest_w2

    selftest_q
    selftest_r
    selftest_s

    selftest_t
    selftest_u
    selftest_v

    # last: it reads the status words every scenario above made the stub print
    selftest_x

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
NIGHTLY=0
while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        --selftest) SELFTEST=1 ;;
        --nightly) NIGHTLY=1 ;;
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
    printf '%s:   would: receive %s sats from the node faucet, until the CLI shows it in a block (unconfirmed n/6 or confirmed) and the node reports >= %s confirmations\n' \
        "$SUITE" "$RECV_SATS" "$SUCCESS_CONFS"
    printf '%s:   would: send %s sats to a fresh node address, same success rule (plus the %s-sat receipt check)\n' \
        "$SUITE" "$SEND_SATS" "$SEND_SATS"
    if [ "$NIGHTLY" -eq 1 ]; then
        printf '%s:   would: (nightly) after the send reaches %s confirmations, keep polling until the CLI shows confirmed for it and the node reports >= %s confirmations (cap %s s; a cap hit fails the run) — the Final status and its height are asserted in the JSON line\n' \
            "$SUITE" "$SUCCESS_CONFS" "$FINAL_CONFS" "$FINAL_WAIT_S"
    fi
    printf '%s:   planned move %s sats (budget %s sats per run, %s-second run budget)\n' \
        "$SUITE" "$((RECV_SATS + SEND_SATS))" "$MAX_MOVED_SATS" "$RUN_DEADLINE_S"
    if [ -n "$FUTURE_DONE" ] || [ -n "$FUTURE_DONE_LOCK" ]; then
        printf '%s:   would: skip the future step — an earlier run completed it (spend %s of lock %s), checked on the node before any send: the spend paid the node wallet at >= %s confirmations and took the lock, which is a future tx\n' \
            "$SUITE" "${FUTURE_DONE:-?}" "${FUTURE_DONE_LOCK:-?}" "$SUCCESS_CONFS"
    elif [ -n "$RESUME_FUTURE" ]; then
        printf '%s:   would: resume the future step from an earlier run'\''s lock %s (no 102 RTM topup, no new lock, no spork-22 special fee — the lock is verified in the wallet'\''s future list before any send), then spend it — the confirmed balance less %s sats, to a fresh node address\n' \
            "$SUITE" "$RESUME_FUTURE" "$FUTSPEND_KEEP_SATS"
    else
        printf '%s:   would: top the wallet up to >= 102 RTM (the future step — beyond the %s-sat budget above; operator-approved, 11-02)\n' \
            "$SUITE" "$MAX_MOVED_SATS"
        printf '%s:   would: lock 1 RTM in a future to the wallet'\''s own fresh address (--after-blocks %s; the spork-22 special fee, 100 RTM live on mainnet, is burned by the tx), watch it to %s confirmations and spendable, then spend it — the confirmed balance less %s sats, to a fresh node address\n' \
            "$SUITE" "$FUTURE_AFTER_BLOCKS" "$SUCCESS_CONFS" "$FUTSPEND_KEEP_SATS"
    fi
    printf '%s:   would: for each asset the faucet holds: sendasset a small amount to the test wallet, then an rl-cli asset send of it back (SKIP when the faucet holds none)\n' \
        "$SUITE"
    printf '%s:   would: keep the one-shot words in %s (mode 600) and back up the wallet file to %s (mode 600)\n' \
        "$SUITE" "$WORDS_FILE" "$BACKUP_DIR"
    printf '%s: dry-run complete — no wallet RPC issued\n' "$SUITE"
    exit 0
fi

# The success rule for this run (P3-G-F5): SUCCESS_CONFS confirmations on
# the node plus a CLI success level. The normal profile records the CLI's
# Final rule (FINAL_CONFS) if seen and never waits for it; --nightly then
# waits once for the send's depth-Final (P6-X67: the banner said "never
# waited for" under --nightly too, P6-X57 review C2).
if [ "$NIGHTLY" -eq 1 ]; then
    printf "%s: success at %s confirmations; --nightly: then the send's Final is waited for (the CLI shows confirmed and the node reports >= %s confirmations, cap %s s)\n" \
        "$SUITE" "$SUCCESS_CONFS" "$FINAL_CONFS" "$FINAL_WAIT_S"
else
    printf "%s: success at %s confirmations (the CLI's Final rule is %s confirmations; never waited for)\n" \
        "$SUITE" "$SUCCESS_CONFS" "$FINAL_CONFS"
fi

# --- required tooling -------------------------------------------------------
for tool in curl jq timeout mktemp python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        fail_top "required tool '$tool' is missing (required, not a skip condition)"
    fi
done

# --- workdir (outside the tree) ---------------------------------------------
WORK=$(mktemp -d "${TMPDIR:-/tmp}/mainnet-spend.XXXXXX") || fail_top "mktemp failed"
trap 'rm -rf "$WORK"' EXIT INT TERM
# Fable 028a (P5-FX-028a): the sync fail-fast state — 10 consecutive polls
# in the same phase with the same non-empty error end the run (sync_once).
SYNC_STUCK_PHASE=""
SYNC_STUCK_ERROR=""
SYNC_STUCK_N=0
# asset_step appends one JSON object per asset moved (jq -s slurps it into
# the result line; an empty file is [] — the SKIP path).
: > "$WORK/assets.jsonl"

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
        if [ ! -f "$WORDS_FILE" ]; then
            printf '%s: wallet: words file %s absent (this wallet predates the recovery step) — its wallet backup plus the env password still recovers it\n' \
                "$SUITE" "$WORDS_FILE"
        fi
        export RL_VAULT_PASSWORD="$PW"
        return 0
    fi
    mkdir -p "$(dirname -- "$ENV_FILE")" "$DATA_DIR" || fail_top "cannot create wallet dirs"
    PW=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'); PW=${PW:+Rl-9$PW} # P6-X32: "Rl-9" meets the P6-V09 password rule
    [ -n "$PW" ] || fail_top "could not generate a random password"
    export RL_VAULT_PASSWORD="$PW"
    printf '%s: wallet: creating %s in %s (random password; the one-shot words are kept in %s, never printed)\n' \
        "$SUITE" "$WALLET_NAME" "$DATA_DIR" "$WORDS_FILE"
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
    # Recovery (P4-S1): the one-shot words must be kept — recovery depends
    # on them. A create that returns none is a broken run, not a skip.
    MNEMONIC=$(printf '%s' "$OUT" | jq -r '.mnemonic // empty')
    if [ -z "$MNEMONIC" ]; then
        fail_top "rl-cli create returned no one-shot mnemonic — the wallet's words cannot be kept (recovery depends on them)"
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
    # Recovery (P4-S1): the one-shot words go to their own file — mode 600,
    # never printed, never copied anywhere else. The pre-existing rl-test's
    # words were never kept; its backup plus the env password recovers it.
    (
        umask 077
        printf '%s\n' "$MNEMONIC" > "$WORDS_FILE"
    ) || fail_top "writing $WORDS_FILE failed"
    chmod 600 "$WORDS_FILE" || fail_top "chmod 600 $WORDS_FILE failed"
    printf '%s: wallet: created %s; env file written (%s, mode 600); one-shot words kept in %s (mode 600, never printed)\n' \
        "$SUITE" "$WALLET_NAME" "$ENV_FILE" "$WORDS_FILE"
}

# --- the sync->history poll loop ---------------------------------------------

sync_once() {
    # $1: the per-sync cap in seconds (default SYNC_STEP_S)
    cli sync --timeout "${1:-$SYNC_STEP_S}s" --json > "$WORK/sync.json" 2> "$WORK/sync.err"
    ST=$?
    # Fable 028a (P5-FX-028a): EVERY non-zero poll prints the last 5 lines
    # of sync.err — before this, only exit != 0/5 dumped stderr, so a sync
    # dying in one phase every time printed nothing but "not visible/pending
    # yet" for the whole 90-minute budget (the 11-12 SML incident).
    if [ "$ST" -ne 0 ]; then
        tail -n 5 "$WORK/sync.err" | sed 's/^/  /' >&2
        if [ "$ST" -ne 5 ]; then
            # exit 5 = "not synced yet" (the one-shot sync hit its own cap)
            # — expected mid-poll; any other non-zero is a hard error.
            sed 's/^/  /' "$WORK/sync.json" >&2
            fail_top "rl-cli sync failed (exit $ST)"
        fi
    fi
    # Fable 028a fail-fast: rl-cli now reports the last phase error in the
    # sync object itself (phase_error, even on exit 5). 10 polls in a row
    # ending in the SAME phase with the SAME non-empty error mean the sync
    # is stuck, not slowly catching up — fail the run. A poll that merely
    # timed out in a phase (phase_error empty/null) resets the count:
    # catch-up after idle can legitimately take many polls.
    SYNC_PHASE=$(jq -r '.phase // empty' "$WORK/sync.json" 2>/dev/null)
    SYNC_PHASE_ERROR=$(jq -r '.phase_error // empty' "$WORK/sync.json" 2>/dev/null)
    if [ -z "$SYNC_PHASE" ]; then
        fail_top "rl-cli sync exited $ST without a JSON object (strict --json contract)"
    fi
    if [ -n "$SYNC_PHASE_ERROR" ]; then
        if [ "$SYNC_PHASE" = "$SYNC_STUCK_PHASE" ] && [ "$SYNC_PHASE_ERROR" = "$SYNC_STUCK_ERROR" ]; then
            SYNC_STUCK_N=$((SYNC_STUCK_N + 1))
        else
            SYNC_STUCK_PHASE="$SYNC_PHASE"
            SYNC_STUCK_ERROR="$SYNC_PHASE_ERROR"
            SYNC_STUCK_N=1
        fi
        printf '%s: sync: phase %s reported an error (%s of 10 identical in a row): %s\n' \
            "$SUITE" "$SYNC_PHASE" "$SYNC_STUCK_N" "$SYNC_PHASE_ERROR" >&2
        if [ "$SYNC_STUCK_N" -ge 10 ]; then
            fail_top "sync stuck: 10 consecutive polls ended in phase '$SYNC_STUCK_PHASE' with the same error: $SYNC_STUCK_ERROR"
        fi
    else
        SYNC_STUCK_N=0
        SYNC_STUCK_PHASE=""
        SYNC_STUCK_ERROR=""
    fi
}

# Wait until $1 succeeds (P3-G-F5; the owner, 11-02: 2 confirmations is a
# success for testing purposes and time management): the CLI history shows
# the tx in a block (`unconfirmed n/6` or `confirmed`) AND the node's
# gettransaction reports >= SUCCESS_CONFS confirmations. Both txs are in the node wallet (the
# receive is the node's own send; the send pays a node address), so the node
# is asked only once the CLI first shows one of those statuses. $2 (optional)
# = the SIGNED sats the node's gettransaction must show for $1: Core signs
# the amount from the node wallet's side, so it is positive when the tx pays
# a node address (the send's receipt check: +$SEND_SATS, the future spend:
# +$FUTSPEND_AMOUNT) and negative when the node wallet is the sender (the
# topup: -$TOPUP_SATS — S2's real run saw Core report -10200000000 there);
# a different amount is a hard error. If the CLI shows `confirmed` (its
# Final word), its time is recorded — never waited for. $3 (optional) = an asset id: the
# CLI history is then read with --asset, because rl-core's history (queries.rs)
# shows a tx that touches an asset only under that asset's filter, never in
# the base view (S2 run 6 waited 90 minutes for an asset receipt there).
# Records the seconds since run
# start in T_PENDING/T_CONFIRMED/T_FINAL (each CLI status first seen) and
# T_SUCCESS (when the node reached SUCCESS_CONFS).
wait_success() {
    WS_TX="$1"
    WS_AMOUNT="${2:-}"
    WS_ASSET="${3:-}"
    # S2 run 5 waited 90 minutes on a whole sendasset reply taken as a txid:
    # anything but a txid is a suite bug, so fail at once.
    if ! is_txid "$WS_TX"; then
        fail_top "not a txid, so not waiting on it (an RPC reply in an unexpected shape?): $WS_TX"
    fi
    T_PENDING=""
    T_CONFIRMED=""
    T_FINAL=""
    T_SUCCESS=""
    WS_ASKED=0
    while :; do
        deadline_hit "waiting for $WS_TX to reach $SUCCESS_CONFS confirmations"
        sync_once
        if [ -n "$WS_ASSET" ]; then
            cli history --asset "$WS_ASSET" --json > "$WORK/history.json" 2> "$WORK/history.err"
        else
            cli history --json > "$WORK/history.json" 2> "$WORK/history.err"
        fi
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
            # rl-cli's words since P6-BADGE-2 (cli.rs status_word, the GUI's
            # badge words): `unconfirmed 0/6` = not in a block yet (pending).
            "unconfirmed 0/6")
                [ -n "$T_PENDING" ] || T_PENDING=$NOW
                printf '%s: waiting: %s pending (elapsed %s s)\n' "$SUITE" "$WS_TX" "$NOW"
                ;;
            # In a block: `unconfirmed n/6` (1 <= n < 6; the bare word when
            # the CLI has no usable tip) or `confirmed` (the CLI's Final: six
            # blocks deep, a ChainLock, or an InstantSend lock once in a
            # block). That is the success level: from here on the node's
            # confirmation count decides. T_CONFIRMED = first seen in a block.
            unconfirmed | "unconfirmed "[1-5]/6 | confirmed)
                [ -n "$T_PENDING" ] || T_PENDING=$NOW
                [ -n "$T_CONFIRMED" ] || T_CONFIRMED=$NOW
                if [ "$STATUS" = "confirmed" ] && [ -z "$T_FINAL" ]; then
                    T_FINAL=$NOW
                    printf '%s: %s reached final in the CLI history at %s s — the CLI shows confirmed (pending %s s, in a block %s s)\n' \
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

# --- nightly Final wait (P6-W5b, Fable P5 028 item 4) -----------------------
#
# The normal profile stops at SUCCESS_CONFS (the owner, 11-02). With mainnet
# ChainLocks dead, depth-Final (FINAL_CONFS PoW-verified confirmations) is
# the only Final mainnet has, and only regtest covers it — so the nightly
# profile waits once for $1 (the SEND tx, already succeeded at 2
# confirmations) to show `confirmed` in the CLI history AND reach
# FINAL_CONFS on the node (Fable P6-X57 C1: an InstantSend-locked tx reads
# `confirmed` at one block, which is not depth-Final). Poll = sync + history,
# like every other wait. Cap FINAL_WAIT_S from the wait's start: a cap hit
# fails the run (the assert), and conflicted/dropped are hard errors. On
# success records SEND_FINAL_S (seconds since run start — the Final's
# event) and SEND_FINAL_HEIGHT (the row's height); both ride the result
# JSON line (null in the normal profile). The cap message names the last
# CLI status and the node's last depth (P6-X67, P6-X57 review C3: "last
# status: confirmed" alone read as a contradiction when the depth stalled).
wait_final() {
    WF_TX="$1"
    if ! is_txid "$WF_TX"; then
        fail_top "not a txid, so not waiting for its Final (an RPC reply in an unexpected shape?): $WF_TX"
    fi
    WF_DEADLINE=$(( $(date +%s) + FINAL_WAIT_S ))
    WF_LAST=""
    WF_DEPTH="not read (the CLI never showed confirmed in this wait)"
    while :; do
        if [ "$(date +%s)" -ge "$WF_DEADLINE" ]; then
            fail_top "nightly: $WF_TX did not reach final within ${FINAL_WAIT_S} s (last status: ${WF_LAST:-absent}, last node depth: ${WF_DEPTH})"
        fi
        sync_once
        cli history --json > "$WORK/history.json" 2> "$WORK/history.err"
        ST=$?
        if [ "$ST" -ne 0 ]; then
            sed 's/^/  /' "$WORK/history.json" >&2
            sed 's/^/  /' "$WORK/history.err" >&2
            fail_top "rl-cli history failed (exit $ST)"
        fi
        STATUS=$(printf '%s' "$(cat "$WORK/history.json")" \
            | jq -r --arg t "$WF_TX" '[.transactions[]? | select(.txid == $t) | .status] | first // "absent"')
        HEIGHT=$(printf '%s' "$(cat "$WORK/history.json")" \
            | jq -r --arg t "$WF_TX" '[.transactions[]? | select(.txid == $t) | .height] | first // null')
        NOW=$(( $(date +%s) - RUN_START ))
        WF_LAST="$STATUS"
        case "$STATUS" in
            # `confirmed` is the CLI's Final word (P6-BADGE-2): six blocks
            # deep, a ChainLock, or an InstantSend lock once in a block —
            # instant_locked is logged so the report can tell them apart.
            confirmed)
                WF_IS=$(printf '%s' "$(cat "$WORK/history.json")" \
                    | jq -r --arg t "$WF_TX" '[.transactions[]? | select(.txid == $t) | .instant_locked] | first')
                RESP=$(rpc_call gettransaction "$(jq -n -c --arg t "$WF_TX" '[$t]')")
                WF_CONF=$(printf '%s' "$RESP" | jq -r '.result.confirmations // empty')
                if [ -n "$WF_CONF" ]; then
                    WF_DEPTH="$WF_CONF confirmation(s), < $FINAL_CONFS"
                else
                    WF_DEPTH="no answer (the node's reply had no confirmations)"
                fi
                if [ -n "$WF_CONF" ] && [ "$WF_CONF" -ge "$FINAL_CONFS" ]; then
                    SEND_FINAL_S=$NOW
                    SEND_FINAL_HEIGHT=$HEIGHT
                    printf '%s: %s reached final in the CLI history at %s s (height %s, CLI: confirmed, instant_locked %s, node: %s confirmations) — the nightly Final assert is met\n' \
                        "$SUITE" "$WF_TX" "$NOW" "$HEIGHT" "$WF_IS" "$WF_CONF"
                    return 0
                fi
                printf '%s: waiting: %s shows confirmed in the CLI (instant_locked %s) but the node reports %s confirmation(s), < %s (depth-Final) (elapsed %s s, cap %s s)\n' \
                    "$SUITE" "$WF_TX" "$WF_IS" "${WF_CONF:-no}" "$FINAL_CONFS" "$NOW" "$FINAL_WAIT_S"
                ;;
            absent | unverified | unconfirmed | "unconfirmed "[0-5]/6)
                printf '%s: waiting: %s is %s — Final not reached yet (elapsed %s s, cap %s s)\n' \
                    "$SUITE" "$WF_TX" "$STATUS" "$NOW" "$FINAL_WAIT_S"
                ;;
            conflicted | dropped)
                fail_top "$WF_TX: the CLI history reports the tx as $STATUS — not retrying"
                ;;
            *)
                fail_top "unexpected history status '$STATUS' for $WF_TX"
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

# --- future step (P4-S1; the owner, 11-02: "feel free to test it a couple
# times") -------------------------------------------------------------
#
# The wallet locks 1 RTM in a future to its own fresh address
# (--after-blocks 2). The tx pays spork 22's special network fee (100 RTM
# live on mainnet) on top of the miner fee, so the wallet is first topped
# up to at least 102 RTM — beyond the 5 RTM receive+send budget on purpose
# (operator-approved). Success: the future is seen at 2 confirmations in
# the wallet's `future list` (the tx is never in the NODE wallet — both
# ends are the test wallet — so the wallet's ledger view, proven against
# the node, is the confirmation source: tip_height - confirmed_height + 1),
# then the coin turns spendable once the trigger fires, then a send of it
# to a fresh node address confirms: the confirmed balance less
# FUTSPEND_KEEP_SATS, so the selection must take the lock (S2 run 4). The
# draft is checked to include the future coin (the regtest e2e proves a
# matured future is spendable by a normal send).
# Resume gate (P4-S1-F2): RL_SPEND_RESUME_FUTURE=<txid> reuses a future
# lock an earlier run already paid for (its spork-22 special fee is burned).
# Runs BEFORE receive_test, i.e. before ANY RPC that moves funds: if the
# txid is not a lock the wallet holds, the run aborts here — not after
# money moved. `future list` rows are unspent locks by construction (a
# spent lock is gone from the ledger), so "is in the list" covers both
# "is a lock" and "is not spent yet". Sets FUTURE_TXID/FUTURE_MODE on
# success; a no-op when RL_SPEND_RESUME_FUTURE is unset.
resume_check() {
    [ -n "$RESUME_FUTURE" ] || return 0
    case "$RESUME_FUTURE" in
        *[!0-9a-f]*) fail_top "RL_SPEND_RESUME_FUTURE must be a 64-hex txid (got '$RESUME_FUTURE')" ;;
    esac
    if [ "${#RESUME_FUTURE}" -ne 64 ]; then
        fail_top "RL_SPEND_RESUME_FUTURE must be 64 hex characters (got ${#RESUME_FUTURE})"
    fi
    printf '%s: future: resume requested for %s — verifying the lock before any send\n' \
        "$SUITE" "$RESUME_FUTURE"
    sync_once
    cli future list --json > "$WORK/futlist.json" 2> "$WORK/futlist.err"
    ST=$?
    if [ "$ST" -ne 0 ]; then
        sed 's/^/  /' "$WORK/futlist.json" >&2
        sed 's/^/  /' "$WORK/futlist.err" >&2
        fail_top "rl-cli future list failed (exit $ST) while checking the resume lock"
    fi
    N_LOCKS=$(jq -r --arg t "$RESUME_FUTURE" \
        '[.locks[]? | select(.txid == $t)] | length' "$WORK/futlist.json")
    if [ "${N_LOCKS:-0}" -ne 1 ]; then
        fail_top "resume: $RESUME_FUTURE is not an unspent lock in the wallet's future list (never locked, or already spent) — nothing was sent"
    fi
    FUTURE_TXID="$RESUME_FUTURE"
    FUTURE_MODE="resume"
    RESUME_LOCK_AMOUNT=$(jq -r --arg t "$RESUME_FUTURE" \
        '.locks[]? | select(.txid == $t) | .amount_sats // empty' "$WORK/futlist.json")
    if [ -z "$RESUME_LOCK_AMOUNT" ]; then
        fail_top "resume: the future list row for $RESUME_FUTURE carries no amount_sats — nothing was sent"
    fi
    # `future list` rows carry no address: the lock's address is pinned from
    # the chain once the lock is confirmed (resolve_resume_lock_addr, right
    # before the spend; P4-S1-R3).
    RESUME_LOCK_ADDR=""
    printf '%s: future: resume verified — %s is a lock in the wallet (this run pays no new lock, no special fee)\n' \
        "$SUITE" "$FUTURE_TXID"
}

# Pin the resumed lock by address (P4-S1-R3): run 3's receive step adds a
# fresh 1 RTM coin to the same wallet, so "an own input of the lock's amount"
# cannot tell the lock from it. The lock's confirmed height (future list) ->
# getblockhash -> getrawtransaction <txid> true <blockhash> (chain RPCs; the
# node needs no -txindex) -> the one vout paying the lock amount -> its
# address. Anything else is a hard error before the spend.
resolve_resume_lock_addr() {
    cli future list --json > "$WORK/futlist.json" 2> "$WORK/futlist.err" \
        || fail_top "rl-cli future list failed while pinning the resumed lock"
    RL_H=$(jq -r --arg t "$FUTURE_TXID" \
        '[.locks[]? | select(.txid == $t) | .confirmed_height] | first // empty' "$WORK/futlist.json")
    case "$RL_H" in
        ''|null|*[!0-9]*) fail_top "resume: no confirmed height for $FUTURE_TXID in the future list — cannot pin the lock" ;;
    esac
    RESP=$(rpc_call getblockhash "[$RL_H]")
    rpc_error getblockhash "$RESP"
    RL_BH=$(printf '%s' "$RESP" | jq -r '.result // empty')
    [ -n "$RL_BH" ] || fail_top "resume: getblockhash $RL_H returned no hash"
    PARAMS=$(jq -n -c --arg t "$FUTURE_TXID" --arg b "$RL_BH" '[$t, true, $b]')
    RESP=$(rpc_call getrawtransaction "$PARAMS")
    rpc_error getrawtransaction "$RESP"
    RL_ADDRS=$(printf '%s' "$RESP" | jq -r --argjson v "$RESUME_LOCK_AMOUNT" \
        '[.result.vout[]? | select((.valueSat // ((.value * 100000000) | round)) == $v)
          | (.scriptPubKey.address // (.scriptPubKey.addresses // [])[0]) // empty] | unique | .[]')
    RL_N=$(printf '%s\n' "$RL_ADDRS" | awk 'NF' | wc -l)
    if [ "$RL_N" -ne 1 ]; then
        fail_top "resume: expected exactly one ${RESUME_LOCK_AMOUNT}-sat output in $FUTURE_TXID, found $RL_N — cannot pin the lock"
    fi
    RESUME_LOCK_ADDR="$RL_ADDRS"
    printf '%s: future: resumed lock %s pays %s sats to %s (pinned via the node, block %s)\n' \
        "$SUITE" "$FUTURE_TXID" "$RESUME_LOCK_AMOUNT" "$RESUME_LOCK_ADDR" "$RL_H"
}

# Done gate (S2 run 5): RL_SPEND_FUTURE_DONE names an earlier run's confirmed
# future spend and RL_SPEND_FUTURE_DONE_LOCK the lock it spent (run 5:
# 92b967f9 spent 8d176167). Runs BEFORE receive_test, i.e. before any RPC
# that moves funds. The node must show the spend in its wallet (it paid a
# node address) with >= SUCCESS_CONFS confirmations and a positive amount,
# one of its inputs must be the lock, and the lock must be a future tx (type
# 7, TRANSACTION_FUTURE). The node has no -txindex, so both lookups name the
# block: the spend's from gettransaction, the lock's from its height in the
# wallet's history. Sets FUTURE_TXID/FUTSPEND_TXID/FUTSPEND_AMOUNT and
# FUTURE_MODE=done; a no-op when neither variable is set.
future_done_check() {
    if [ -z "$FUTURE_DONE" ] && [ -z "$FUTURE_DONE_LOCK" ]; then
        return 0
    fi
    if [ -z "$FUTURE_DONE" ] || [ -z "$FUTURE_DONE_LOCK" ]; then
        fail_top "RL_SPEND_FUTURE_DONE and RL_SPEND_FUTURE_DONE_LOCK go together: set both or neither — nothing was sent"
    fi
    if [ -n "$RESUME_FUTURE" ]; then
        fail_top "RL_SPEND_FUTURE_DONE and RL_SPEND_RESUME_FUTURE exclude each other — nothing was sent"
    fi
    for FD_T in "$FUTURE_DONE" "$FUTURE_DONE_LOCK"; do
        is_txid "$FD_T" || fail_top "RL_SPEND_FUTURE_DONE and _LOCK must be 64-hex txids (got '$FD_T') — nothing was sent"
    done
    printf '%s: future: done requested — checking the earlier spend %s of lock %s before any send\n' \
        "$SUITE" "$FUTURE_DONE" "$FUTURE_DONE_LOCK"
    RESP=$(rpc_call gettransaction "$(jq -n -c --arg t "$FUTURE_DONE" '[$t]')")
    rpc_error gettransaction "$RESP"
    FD_CONF=$(printf '%s' "$RESP" | jq -r '.result.confirmations // empty')
    FD_SATS=$(printf '%s' "$RESP" | jq -r '(.result.amount * 100000000 | round) // empty')
    FD_BH=$(printf '%s' "$RESP" | jq -r '.result.blockhash // empty')
    case "$FD_CONF" in
        ''|*[!0-9]*) FD_CONF=0 ;;
    esac
    if [ "$FD_CONF" -lt "$SUCCESS_CONFS" ]; then
        fail_top "done: the node shows $FD_CONF confirmation(s) for $FUTURE_DONE (< $SUCCESS_CONFS) — nothing was sent"
    fi
    case "$FD_SATS" in
        ''|0|*[!0-9]*) fail_top "done: the node wallet shows no receipt for $FUTURE_DONE (amount '$FD_SATS' sats) — nothing was sent" ;;
    esac
    [ -n "$FD_BH" ] || fail_top "done: the node reports no block for $FUTURE_DONE — nothing was sent"
    PARAMS=$(jq -n -c --arg t "$FUTURE_DONE" --arg b "$FD_BH" '[$t, true, $b]')
    RESP=$(rpc_call getrawtransaction "$PARAMS")
    rpc_error getrawtransaction "$RESP"
    FD_IN=$(printf '%s' "$RESP" | jq -r --arg l "$FUTURE_DONE_LOCK" \
        '[.result.vin[]? | select(.txid == $l)] | length')
    if [ "${FD_IN:-0}" -lt 1 ]; then
        fail_top "done: $FUTURE_DONE does not spend the lock $FUTURE_DONE_LOCK — nothing was sent"
    fi
    sync_once
    cli history --json > "$WORK/done-history.json" 2> "$WORK/done-history.err"
    ST=$?
    if [ "$ST" -ne 0 ]; then
        sed 's/^/  /' "$WORK/done-history.json" >&2
        sed 's/^/  /' "$WORK/done-history.err" >&2
        fail_top "rl-cli history failed (exit $ST) while checking the done lock — nothing was sent"
    fi
    FD_H=$(jq -r --arg t "$FUTURE_DONE_LOCK" \
        '[.transactions[]? | select(.txid == $t) | .height] | first // empty' "$WORK/done-history.json")
    case "$FD_H" in
        ''|null|*[!0-9]*) fail_top "done: the wallet history has no confirmed height for the lock $FUTURE_DONE_LOCK — nothing was sent" ;;
    esac
    RESP=$(rpc_call getblockhash "[$FD_H]")
    rpc_error getblockhash "$RESP"
    FD_LBH=$(printf '%s' "$RESP" | jq -r '.result // empty')
    [ -n "$FD_LBH" ] || fail_top "done: getblockhash $FD_H returned no hash — nothing was sent"
    PARAMS=$(jq -n -c --arg t "$FUTURE_DONE_LOCK" --arg b "$FD_LBH" '[$t, true, $b]')
    RESP=$(rpc_call getrawtransaction "$PARAMS")
    rpc_error getrawtransaction "$RESP"
    FD_TYPE=$(printf '%s' "$RESP" | jq -r '.result.type // empty')
    if [ "$FD_TYPE" != "7" ]; then
        fail_top "done: $FUTURE_DONE_LOCK is not a future tx (type '$FD_TYPE', a future is 7) — nothing was sent"
    fi
    FUTURE_TXID="$FUTURE_DONE_LOCK"
    FUTSPEND_TXID="$FUTURE_DONE"
    FUTSPEND_AMOUNT="$FD_SATS"
    FUTURE_MODE="done"
    printf '%s: future: done verified — %s (a future tx, block %s) was spent by %s (%s confirmations, %s sats to the node wallet); this run skips the future step\n' \
        "$SUITE" "$FUTURE_TXID" "$FD_H" "$FUTSPEND_TXID" "$FD_CONF" "$FUTSPEND_AMOUNT"
}

future_step() {
    if [ "$FUTURE_MODE" = "done" ]; then
        # future_done_check verified the earlier run's lock and spend and set
        # FUTURE_TXID/FUTSPEND_TXID/FUTSPEND_AMOUNT. Nothing moves or is
        # timed in this run, so the step's times are null.
        TOPUP_SATS_ACTUAL=0
        FUTURE_SPECIAL_FEE_SATS=0
        TOPUP_SUCCESS_S=0
        FUTURE_READY_S=null
        FUTURE_SPENDABLE_S=null
        FUTSPEND_SUCCESS_S=null
        printf '%s: future: SKIP — proven by an earlier run (lock %s, spend %s, %s sats to the node); no topup, no new lock, no special fee\n' \
            "$SUITE" "$FUTURE_TXID" "$FUTSPEND_TXID" "$FUTSPEND_AMOUNT"
        return 0
    fi
    A_FUTURE=""
    TOPUP_SATS_ACTUAL=0
    FUTURE_SPECIAL_FEE_SATS=0
    FUTURE_MINER_FEE_SATS=0
    FUTSPEND_AMOUNT=0
    TOPUP_SUCCESS_S=0
    if [ "$FUTURE_MODE" != "resume" ]; then
    # --- topup: at least 102 RTM ---------------------------------------
    printf '%s: future: asking the wallet for a fresh address (the topup destination)\n' "$SUITE"
    OUT=$(cli receive --json 2> "$WORK/topup-addr.err")
    ADDR=$(printf '%s' "$OUT" | jq -r '.address // empty')
    if [ -z "$ADDR" ]; then
        sed 's/^/  /' "$WORK/topup-addr.err" >&2
        fail_top "rl-cli receive produced no address for the topup"
    fi
    printf '%s: future: topup — the node faucet sends 102 RTM (the 5 RTM budget does not cover this step)\n' "$SUITE"
    PARAMS=$(jq -n -c --arg a "$ADDR" '[$a, 102]')
    RESP=$(rpc_call sendtoaddress "$PARAMS")
    rpc_error sendtoaddress "$RESP"
    TOPUP_TXID=$(printf '%s' "$RESP" | jq -r '.result // empty')
    if [ -z "$TOPUP_TXID" ]; then
        fail_top "the 102 RTM topup returned no txid"
    fi
    printf '%s: future: watching the topup %s for %s confirmations (CLI success level + node >= %s)\n' \
        "$SUITE" "$TOPUP_TXID" "$SUCCESS_CONFS" "$SUCCESS_CONFS"
    # The topup is the node's own sendtoaddress to the wallet, so it is in
    # both views; wait_success cross-checks the amount on the node, signed
    # from the node wallet's side: the faucet is the SENDER, so Core's
    # gettransaction reports -$TOPUP_SATS (S2's run: -10200000000).
    wait_success "$TOPUP_TXID" "-$TOPUP_SATS"
    TOPUP_SUCCESS_S=${T_SUCCESS:-0}
    TOPUP_SATS_ACTUAL=$TOPUP_SATS

    # --- the future: 1 RTM to its own fresh address ---------------------
    printf '%s: future: asking the wallet for a fresh address for the lock\n' "$SUITE"
    OUT=$(cli receive --json 2> "$WORK/future-addr.err")
    A_FUTURE=$(printf '%s' "$OUT" | jq -r '.address // empty')
    if [ -z "$A_FUTURE" ]; then
        sed 's/^/  /' "$WORK/future-addr.err" >&2
        fail_top "rl-cli receive produced no address for the future lock"
    fi
    printf '%s: future: locking 1 RTM in a future to the wallet'\''s own fresh address (--after-blocks %s)\n' \
        "$SUITE" "$FUTURE_AFTER_BLOCKS"
    OUT=$(cli future send --to "$A_FUTURE" --amount "$FUTURE_AMOUNT_SATS" \
        --after-blocks "$FUTURE_AFTER_BLOCKS" --yes --json 2> "$WORK/future-send.err")
    RC=$?
    if [ "$RC" -ne 0 ]; then
        printf '%s\n' "$OUT" | sed 's/^/  /' >&2
        sed 's/^/  /' "$WORK/future-send.err" >&2
        fail_top "rl-cli future send failed (exit $RC)"
    fi
    FUTURE_TXID=$(printf '%s' "$OUT" | jq -r '.txid // empty')
    if [ "$(printf '%s' "$OUT" | jq -r '.ok // false')" != "true" ] \
        || [ "$(printf '%s' "$OUT" | jq -r '.confirmed // false')" != "true" ] \
        || [ -z "$FUTURE_TXID" ]; then
        fail_top "rl-cli future send was not confirmed/broadcast (no txid)"
    fi
    FUTURE_SPECIAL_FEE_SATS=$(printf '%s' "$OUT" | jq -r '.draft.special_fee_sats // 0')
    FUTURE_MINER_FEE_SATS=$(printf '%s' "$OUT" | jq -r '.draft.miner_fee_sats // 0')
    printf '%s: future: broadcast %s (special fee %s sats from spork 22, on top of the %s-sat miner fee)\n' \
        "$SUITE" "$FUTURE_TXID" "$FUTURE_SPECIAL_FEE_SATS" "$FUTURE_MINER_FEE_SATS"
    else
    # --- resume (P4-S1-F2): the lock already exists — no topup, no send --
    # (resume_check verified the lock before receive_test ran.)
    printf '%s: future: resuming %s (no new lock, no special fee)\n' \
        "$SUITE" "$FUTURE_TXID"
    fi

    printf '%s: future: watching %s for %s confirmations (the wallet'\''s future list)\n' \
        "$SUITE" "$FUTURE_TXID" "$SUCCESS_CONFS"
    wait_future_ready "$FUTURE_TXID"
    FUTURE_READY_S=${FUTURE_T_SUCCESS:-0}

    printf '%s: future: waiting for the trigger to fire (--after-blocks %s)\n' \
        "$SUITE" "$FUTURE_AFTER_BLOCKS"
    wait_future_spendable "$FUTURE_TXID"
    FUTURE_SPENDABLE_S=${FUTURE_T_SPENDABLE:-0}
    if [ "$FUTURE_MODE" = "resume" ]; then
        resolve_resume_lock_addr
    fi

    # --- the spend of it -------------------------------------------------
    # S2 run 4 (11-05): a 1 RTM send let the selection (branch-and-bound,
    # then largest-first) take the 100.5 RTM change coin, and rl-cli send
    # has no coin pinning. So the spend sends the confirmed balance less
    # FUTSPEND_KEEP_SATS: every coin but the lock sums to at most
    # balance - lock, which is less than balance - keep while lock > keep,
    # so no selection can leave the lock out. The draft check below proves
    # it; a balance that does not cover the lock stops before the send.
    if [ "$FUTURE_MODE" = "resume" ]; then
        FS_LOCK_SATS=$RESUME_LOCK_AMOUNT
    else
        FS_LOCK_SATS=$FUTURE_AMOUNT_SATS
    fi
    if [ "$FS_LOCK_SATS" -le "$FUTSPEND_KEEP_SATS" ]; then
        fail_top "the lock ($FS_LOCK_SATS sats) is not larger than the $FUTSPEND_KEEP_SATS sats the spend keeps, so the selection could leave it out — nothing was sent"
    fi
    cli balance --json > "$WORK/futbal.json" 2> "$WORK/futbal.err"
    RC=$?
    if [ "$RC" -ne 0 ]; then
        sed 's/^/  /' "$WORK/futbal.err" >&2
        fail_top "rl-cli balance failed before the future spend (exit $RC)"
    fi
    FS_BALANCE=$(jq -r '.confirmed_sats // empty' "$WORK/futbal.json")
    case "$FS_BALANCE" in
        ''|*[!0-9]*) fail_top "rl-cli balance reported no confirmed_sats before the future spend — nothing was sent" ;;
    esac
    if [ "$FS_BALANCE" -lt "$FS_LOCK_SATS" ]; then
        fail_top "the confirmed balance ($FS_BALANCE sats) does not cover the lock ($FS_LOCK_SATS sats) — nothing was sent"
    fi
    FUTSPEND_AMOUNT=$((FS_BALANCE - FUTSPEND_KEEP_SATS))
    printf '%s: future: spending the future coin — %s sats (the balance %s less %s kept, so the lock must be an input) to a fresh node address\n' \
        "$SUITE" "$FUTSPEND_AMOUNT" "$FS_BALANCE" "$FUTSPEND_KEEP_SATS"
    RESP=$(rpc_call getnewaddress "[]")
    rpc_error getnewaddress "$RESP"
    DEST=$(printf '%s' "$RESP" | jq -r '.result // empty')
    if [ -z "$DEST" ]; then
        fail_top "getnewaddress returned no address for the future spend"
    fi
    OUT=$(cli send "$DEST" "$FUTSPEND_AMOUNT" --yes --json 2> "$WORK/futspend.err")
    RC=$?
    if [ "$RC" -ne 0 ]; then
        printf '%s\n' "$OUT" | sed 's/^/  /' >&2
        sed 's/^/  /' "$WORK/futspend.err" >&2
        fail_top "rl-cli send of the future coin failed (exit $RC)"
    fi
    FUTSPEND_TXID=$(printf '%s' "$OUT" | jq -r '.txid // empty')
    if [ "$(printf '%s' "$OUT" | jq -r '.ok // false')" != "true" ] \
        || [ "$(printf '%s' "$OUT" | jq -r '.confirmed // false')" != "true" ] \
        || [ -z "$FUTSPEND_TXID" ]; then
        fail_top "the future-coin spend was not confirmed/broadcast (no txid)"
    fi
    FEES_SATS=$(printf '%s' "$OUT" | jq '(.draft.miner_fee_sats // 0) + (.draft.special_fee_sats // 0)')
    printf '%s: future: broadcast %s (fees %s sats)\n' "$SUITE" "$FUTSPEND_TXID" "$FEES_SATS"
    if [ "$FUTURE_MODE" = "resume" ]; then
        # Resume (P4-S1-F2, pinned by P4-S1-R3): the spend must consume the
        # earlier run's lock. The CLI's draft JSON (ScriptView) carries no
        # outpoint txid, so the lock is matched by the address the chain
        # says it pays (resolve_resume_lock_addr) plus its amount, exactly as
        # a fresh run matches A_FUTURE. An own 1 RTM coin at any other
        # address (run 3's receive) does not count.
        PICKED=$(printf '%s' "$OUT" | jq --arg a "$RESUME_LOCK_ADDR" \
            --argjson v "$RESUME_LOCK_AMOUNT" \
            '[.draft.inputs[]? | select(.is_ours == true and .value_sats == $v and .address == $a)] | length')
        if [ "${PICKED:-0}" -gt 0 ]; then
            printf '%s: future: the spend draft includes the future coin (%s sats lock %s; address %s)\n' \
                "$SUITE" "$RESUME_LOCK_AMOUNT" "$FUTURE_TXID" "${RESUME_LOCK_ADDR:-none reported}"
        else
            fail_top "the spend draft does not include the resumed lock (${RESUME_LOCK_AMOUNT} sats, $FUTURE_TXID) — the selection did not pick it"
        fi
    elif printf '%s' "$OUT" | jq -e --arg a "$A_FUTURE" \
        '[.draft.inputs[]? | select(.value_sats == '"$FUTURE_AMOUNT_SATS"' and .address == $a)] | length > 0' >/dev/null; then
        printf '%s: future: the spend draft includes the future coin (%s, %s sats)\n' \
            "$SUITE" "$A_FUTURE" "$FUTURE_AMOUNT_SATS"
    else
        fail_top "the spend draft does not include the future coin (expected address $A_FUTURE, ${FUTURE_AMOUNT_SATS} sats) — the selection did not pick the lock"
    fi
    printf '%s: future: watching %s for %s confirmations (CLI success level + node >= %s)\n' \
        "$SUITE" "$FUTSPEND_TXID" "$SUCCESS_CONFS" "$SUCCESS_CONFS"
    wait_success "$FUTSPEND_TXID" "$FUTSPEND_AMOUNT"
    FUTSPEND_SUCCESS_S=${T_SUCCESS:-0}
}

# Wait until the wallet's `future list` shows $1 with a confirmed height H
# and tip_height - H + 1 >= SUCCESS_CONFS. The future tx is never in the
# node wallet (both ends are the test wallet), so the node's gettransaction
# cannot see it — the wallet's view (proven blocks via the node) is the
# confirmation source. Records FUTURE_T_SUCCESS (seconds since run start).
wait_future_ready() {
    FR_TX="$1"
    FUTURE_T_SUCCESS=""
    while :; do
        deadline_hit "waiting for $FR_TX to reach $SUCCESS_CONFS confirmations (future list)"
        sync_once "$SYNC_FUTURE_STEP_S"
        cli future list --json > "$WORK/futlist.json" 2> "$WORK/futlist.err"
        ST=$?
        if [ "$ST" -ne 0 ]; then
            sed 's/^/  /' "$WORK/futlist.json" >&2
            sed 's/^/  /' "$WORK/futlist.err" >&2
            fail_top "rl-cli future list failed (exit $ST)"
        fi
        TIP=$(jq -r '.tip_height // empty' "$WORK/futlist.json")
        H=$(jq -r --arg t "$FR_TX" \
            '[.locks[]? | select(.txid == $t) | .confirmed_height] | first // empty' \
            "$WORK/futlist.json")
        NOW=$(( $(date +%s) - RUN_START ))
        case "$H" in
            ''|null)
                printf '%s: future: waiting: %s not confirmed in the ledger yet (elapsed %s s)\n' \
                    "$SUITE" "$FR_TX" "$NOW" ;;
            *)
                case "$TIP" in
                    ''|*[!0-9]*)
                        printf '%s: future: waiting: future list returned no usable tip height (elapsed %s s)\n' \
                            "$SUITE" "$NOW" ;;
                    *)
                        CONFS=$(( TIP - H + 1 ))
                        if [ "$CONFS" -ge "$SUCCESS_CONFS" ]; then
                            FUTURE_T_SUCCESS=$NOW
                            printf '%s: future: %s reached %s confirmations at %s s (tip %s, confirmed height %s)\n' \
                                "$SUITE" "$FR_TX" "$SUCCESS_CONFS" "$NOW" "$TIP" "$H"
                            return 0
                        fi
                        printf '%s: future: waiting: %s has %s confirmation(s) (< %s) (elapsed %s s)\n' \
                            "$SUITE" "$FR_TX" "$CONFS" "$SUCCESS_CONFS" "$NOW" ;;
                esac ;;
        esac
        sleep "$POLL_SECS"
    done
}

# Wait until the wallet's `future list` reports $1 as spendable (the trigger
# fired: tip advanced past the lock's --after-blocks maturity). Records
# FUTURE_T_SPENDABLE (seconds since run start).
wait_future_spendable() {
    FS_TX="$1"
    FUTURE_T_SPENDABLE=""
    while :; do
        deadline_hit "waiting for $FS_TX to turn spendable (the trigger)"
        sync_once
        cli future list --json > "$WORK/futlist.json" 2> "$WORK/futlist.err"
        ST=$?
        if [ "$ST" -ne 0 ]; then
            sed 's/^/  /' "$WORK/futlist.json" >&2
            sed 's/^/  /' "$WORK/futlist.err" >&2
            fail_top "rl-cli future list failed (exit $ST)"
        fi
        SP=$(jq -r --arg t "$FS_TX" \
            '[.locks[]? | select(.txid == $t) | .spendable] | first // empty' \
            "$WORK/futlist.json")
        TIP=$(jq -r '.tip_height // empty' "$WORK/futlist.json")
        NOW=$(( $(date +%s) - RUN_START ))
        if [ "$SP" = "true" ]; then
            FUTURE_T_SPENDABLE=$NOW
            printf '%s: future: %s is spendable — the trigger fired at %s s (tip %s)\n' \
                "$SUITE" "$FS_TX" "$NOW" "$TIP"
            return 0
        fi
        printf '%s: future: waiting: %s not spendable yet (tip %s, elapsed %s s)\n' \
            "$SUITE" "$FS_TX" "$TIP" "$NOW"
        sleep "$POLL_SECS"
    done
}

# --- asset step (P4-S1) -----------------------------------------------------
#
# If the faucet wallet holds any asset (read-only listunspentassets), then
# for EACH held asset: the faucet sends a small amount to the test wallet
# with sendasset (INODEZ, decimals 0: 1 unit; RAPTOR_LITE, decimals 8:
# 0.12345678 units — both sent to the faucet by the owner on 11-02; any other
# held asset: 1 unit, or 1 coin named by the unique id the faucet holds when
# unique), waits 2 confirmations, and the wallet self-transfers that amount
# with rl-cli asset send (success at 2 confirmations). The
# verified-metadata gate (spec 06 §6.8) refuses the send unless the wallet
# DB carries a `verified` asset_meta row; the resolver's network rungs are
# not wired into the shipped CLI yet, so the suite seeds the row itself,
# exactly as the regtest e2e does (e2e_assets.rs), with name/decimals/
# unique read from the node's getassetdetailsbyid — on-chain facts from
# the trusted local node. With no asset held the step is SKIP, not FAIL.
asset_step() {
    printf '%s: asset: reading the faucet wallet'\''s asset holdings (listunspentassets)\n' "$SUITE"
    RESP=$(rpc_call listunspentassets '[1, 99999999]')
    rpc_error listunspentassets "$RESP"
    printf '%s' "$RESP" > "$WORK/assets-held.json"
    N_ASSETS=$(printf '%s' "$RESP" | jq '[.result[]? | select(.assetId != null)] | length')
    if [ "${N_ASSETS:-0}" -eq 0 ]; then
        printf '%s: asset: SKIP — the faucet wallet holds no asset; nothing to do\n' "$SUITE"
        return 0
    fi
    # distinct asset ids in first-seen order (the count is tiny; dedupe in
    # the shell, no awk dependency)
    HELD=""
    while IFS= read -r AID; do
        [ -n "$AID" ] || continue
        case " $HELD " in *" $AID "*) ;; *) HELD="$HELD $AID" ;; esac
    done <<EOF2
$(printf '%s' "$RESP" | jq -r '.result[]?.assetId')
EOF2
    printf '%s: asset: the faucet holds %s asset(s) — running the step for each\n' \
        "$SUITE" "$(printf '%s' "$HELD" | wc -w | tr -d ' ')"
    for AID in $HELD; do
        asset_send_one "$AID"
    done
}

asset_send_one() {
    AS_ID="$1"
    # The amount per run (card decision, 11-02): the two known assets move
    # their card amounts; anything else moves 1 unit (1 coin named by its
    # unique id when unique).
    case "$AS_ID" in
        "$INODEZ_ID") AS_UNITS="$INODEZ_UNITS" ;;
        "$RAPTOR_LITE_ID") AS_UNITS="$RAPTOR_LITE_UNITS" ;;
        *) AS_UNITS="1" ;;
    esac
    printf '%s: asset: the faucet sends %s unit(s) of %s to the test wallet (sendasset)\n' \
        "$SUITE" "$AS_UNITS" "$AS_ID"
    OUT=$(cli receive --json 2> "$WORK/asset-addr-$AS_ID.err")
    AS_ADDR=$(printf '%s' "$OUT" | jq -r '.address // empty')
    if [ -z "$AS_ADDR" ]; then
        sed 's/^/  /' "$WORK/asset-addr-$AS_ID.err" >&2
        fail_top "rl-cli receive produced no address for the asset receipt ($AS_ID)"
    fi
    PARAMS=$(jq -n -c --arg i "$AS_ID" --arg q "$AS_UNITS" --arg a "$AS_ADDR" '[$i, $q, $a]')
    RESP=$(rpc_call sendasset "$PARAMS")
    rpc_error sendasset "$RESP"
    # Core's sendasset returns {"txid": "<hex>"} (rpcassets.cpp), not the
    # bare string sendtoaddress returns. S2 run 5 took the whole object.
    AS_RECV_TXID=$(printf '%s' "$RESP" | jq -r '.result.txid // empty' 2>/dev/null)
    if [ -z "$AS_RECV_TXID" ]; then
        fail_top "sendasset returned no txid for $AS_ID"
    fi
    printf '%s: asset: watching %s for %s confirmations (asset receipt: 0 RTM moved)\n' \
        "$SUITE" "$AS_RECV_TXID" "$SUCCESS_CONFS"
    wait_success "$AS_RECV_TXID" "" "$AS_ID"

    # The metadata the send gate demands: name/decimals/unique straight from
    # the node (on-chain facts; the trusted local node is this suite's
    # source of truth — the same facts e2e_assets.rs feeds the seed).
    RESP=$(rpc_call getassetdetailsbyid "$(jq -n -c --arg i "$AS_ID" '[$i]')")
    rpc_error getassetdetailsbyid "$RESP"
    AS_NAME=$(printf '%s' "$RESP" | jq -r '.result.Asset_name // empty')
    AS_DEC=$(printf '%s' "$RESP" | jq -r '.result.Decimalpoint // empty')
    AS_UNIQ=$(printf '%s' "$RESP" | jq -r '.result.Isunique // false')
    case "$AS_DEC" in
        ''|*[!0-9]*) fail_top "getassetdetailsbyid returned no usable decimals for $AS_ID (the asset send gate needs them)" ;;
    esac
    seed_asset_meta "$AS_ID" "$AS_NAME" "$AS_DEC" "$AS_UNIQ"

    printf '%s: asset: the test wallet self-transfers %s unit(s) of %s (rl-cli asset send)\n' \
        "$SUITE" "$AS_UNITS" "$AS_ID"
    RESP=$(rpc_call getnewaddress "[]")
    rpc_error getnewaddress "$RESP"
    DEST=$(printf '%s' "$RESP" | jq -r '.result // empty')
    if [ -z "$DEST" ]; then
        fail_top "getnewaddress returned no address for the asset send ($AS_ID)"
    fi
    if [ "$AS_UNIQ" = "true" ]; then
        # unique asset: name the unique coin the faucet holds
        # (listunspentassets uniqueId) — asset conservation carries exactly
        # that id to the recipient.
        AS_UID=$(jq -r --arg i "$AS_ID" \
            '[.result[]? | select(.assetId == $i) | .uniqueId] | first // empty' \
            "$WORK/assets-held.json")
        if [ -z "$AS_UID" ]; then
            fail_top "unique asset $AS_ID: listunspentassets reported no uniqueId to name"
        fi
        OUT=$(cli asset send --asset "$AS_ID" --unique-id "$AS_UID" --to "$DEST" \
            --amount "$AS_UNITS" --yes --json 2> "$WORK/asset-send-$AS_ID.err")
    else
        OUT=$(cli asset send --asset "$AS_ID" --to "$DEST" \
            --amount "$AS_UNITS" --yes --json 2> "$WORK/asset-send-$AS_ID.err")
    fi
    RC=$?
    if [ "$RC" -ne 0 ]; then
        printf '%s\n' "$OUT" | sed 's/^/  /' >&2
        sed 's/^/  /' "$WORK/asset-send-$AS_ID.err" >&2
        fail_top "rl-cli asset send failed for $AS_ID (exit $RC)"
    fi
    AS_SPEND_TXID=$(printf '%s' "$OUT" | jq -r '.txid // empty')
    if [ "$(printf '%s' "$OUT" | jq -r '.ok // false')" != "true" ] \
        || [ "$(printf '%s' "$OUT" | jq -r '.confirmed // false')" != "true" ] \
        || [ -z "$AS_SPEND_TXID" ]; then
        fail_top "the asset send for $AS_ID was not confirmed/broadcast (no txid)"
    fi
    AS_FEES_SATS=$(printf '%s' "$OUT" | jq '(.draft.miner_fee_sats // 0) + (.draft.special_fee_sats // 0)')
    printf '%s: asset: broadcast %s (fees %s sats)\n' "$SUITE" "$AS_SPEND_TXID" "$AS_FEES_SATS"
    printf '%s: asset: watching %s for %s confirmations (asset send: 0 RTM moved)\n' \
        "$SUITE" "$AS_SPEND_TXID" "$SUCCESS_CONFS"
    wait_success "$AS_SPEND_TXID" "" "$AS_ID"
    jq -cn --arg id "$AS_ID" --arg name "${AS_NAME:-}" --arg dec "$AS_DEC" \
        --arg uniq "$AS_UNIQ" --arg units "$AS_UNITS" \
        --arg recv "$AS_RECV_TXID" --arg spend "$AS_SPEND_TXID" \
        '{asset_id: $id, name: $name, decimals: ($dec | tonumber),
          is_unique: ($uniq == "true"), units: $units,
          recv_txid: $recv, spend_txid: $spend}' >> "$WORK/assets.jsonl"
    printf '%s: asset: %s done (%s unit(s) received, %s unit(s) self-transferred)\n' \
        "$SUITE" "$AS_ID" "$AS_UNITS" "$AS_UNITS"
}

# --- asset metadata seed (P4-S1) --------------------------------------------

seed_asset_meta() {
    # $1 = asset id, $2 = name, $3 = decimals, $4 = is_unique (true/false).
    # Writes the `verified` asset_meta row the send gate demands — the exact
    # SQL the regtest e2e uses (e2e_assets.rs seed_verified_meta), run via
    # python3's stdlib sqlite3 (the suite has no sqlite binary dep). Runs
    # only while no rl-cli process holds the DB open: this suite is
    # sequential (sync is one-shot and each poll's CLI exits before the
    # next call).
    [ -f "$WALLET_DB" ] || fail_top "wallet DB $WALLET_DB is missing — cannot seed the asset metadata row"
    SEED_PY="$WORK/seed_asset_meta.py"
    cat > "$SEED_PY" <<'SEED_PY'
import sqlite3, sys
db, aid, name, dec, uniq = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), sys.argv[5]
conn = sqlite3.connect(db)
sql = (
    "INSERT INTO asset_meta (asset_id, name, decimals, is_unique, reference_hash, source) "
    "VALUES (?, ?, ?, ?, '', 'verified') ON CONFLICT (asset_id) DO UPDATE SET "
    "name = excluded.name, decimals = excluded.decimals, "
    "is_unique = excluded.is_unique, source = excluded.source"
)
conn.execute(sql, (aid, name, dec, 1 if uniq.strip().lower() in ("true", "1") else 0))
conn.commit()
conn.close()
SEED_PY
    python3 "$SEED_PY" "$WALLET_DB" "$1" "$2" "$3" "$4" \
        || fail_top "seeding the verified asset_meta row for $1 failed"
    printf '%s: asset: seeded the verified asset_meta row for %s (name %s, decimals %s) into the wallet DB — mirrors e2e_assets.rs (the resolver'\''s network rungs are not wired into the shipped CLI yet)\n' \
        "$SUITE" "$1" "$2" "$3"
}

# --- wallet backup (P4-S1) ----------------------------------------------------

backup_wallet() {
    # After a COMPLETED run: the wallet file goes to the backups dir, mode
    # 600. The words file (wallet_ensure) plus this backup recover the
    # wallet — the env password alone cannot (the words are one-shot).
    [ -f "$WALLET_DB" ] || fail_top "wallet file $WALLET_DB is missing — cannot back it up"
    mkdir -p "$BACKUP_DIR" || fail_top "cannot create the backup dir $BACKUP_DIR"
    STAMP=$(date +%Y%m%d-%H%M%S)
    BACKUP_FILE="$BACKUP_DIR/$WALLET_NAME-$STAMP.sqlite"
    cp "$WALLET_DB" "$BACKUP_FILE" || fail_top "copying the wallet file to the backup failed"
    chmod 600 "$BACKUP_FILE" || fail_top "chmod 600 $BACKUP_FILE failed"
    printf '%s: backup: wallet file backed up to %s (mode 600)\n' "$SUITE" "$BACKUP_FILE"
}

# ---------------------------------------------------------------------------
# run

check_faucet
wallet_ensure
# P4-S1-F2: when RL_SPEND_RESUME_FUTURE is set, verify the earlier run's
# lock BEFORE receive_test — before any RPC that moves funds. S2 run 5: the
# same for an earlier run's completed future step, checked first so that
# setting both modes is refused as such.
future_done_check
resume_check
# P5-G-PF2 (P5-FX-CATCHUP): the one long catch-up sync of the run — after the
# preflight guards, before the first faucet send (receive_test). The wallet
# can be days stale; a 20 s poll ends before its scan finishes and saves
# nothing (scan progress is saved per 2000-block batch or at the tip), so the
# whole tail must scan inside this one sync. Its result is handled by
# sync_once exactly like every other poll (exit 5 tolerated; hard errors and
# a stuck phase fail_top).
sync_once "$SYNC_CATCHUP_S"
receive_test
send_test
# P6-W5b (Fable P5 028 item 4): the nightly profile waits once for the
# send's Final. The normal profile stops at 2 confirmations above (the owner
# 11-02); with mainnet ChainLocks dead, depth-Final is the only Final
# mainnet has, so the nightly run keeps polling until the CLI shows
# `confirmed` and the node reports FINAL_CONFS (cap FINAL_WAIT_S). No new coins move: the send already succeeded at 2
# confirmations.
if [ "$NIGHTLY" -eq 1 ]; then
    printf '%s: nightly: the send reached %s confirmations — waiting for its Final (cap %s s)\n' \
        "$SUITE" "$SUCCESS_CONFS" "$FINAL_WAIT_S"
    wait_final "$SEND_TXID"
fi
future_step
asset_step
backup_wallet

TOTAL_S=$(( $(date +%s) - RUN_START ))
ASSETS_JSON=$(jq -cs '.' "$WORK/assets.jsonl")
printf '{"recv_txid":"%s","send_txid":"%s","pending_s":%s,"confirmed_s":%s,"final_s":%s,"send_final_s":%s,"send_final_height":%s,"success_confs":%s,"recv_success_s":%s,"send_success_s":%s,"fees_sats":%s,"future_txid":"%s","future_mode":"%s","future_spend_txid":"%s","future_spend_sats":%s,"future_topup_sats":%s,"future_special_fee_sats":%s,"future_topup_success_s":%s,"future_ready_s":%s,"future_spendable_s":%s,"futspend_success_s":%s,"assets":%s}\n' \
    "$RECV_TXID" "$SEND_TXID" "$RECV_PENDING_S" "$RECV_CONFIRMED_S" "$RECV_FINAL_S" \
    "${SEND_FINAL_S:-null}" "${SEND_FINAL_HEIGHT:-null}" \
    "$SUCCESS_CONFS" "$RECV_SUCCESS_S" "$SEND_SUCCESS_S" "$FEES_SATS" \
    "$FUTURE_TXID" "$FUTURE_MODE" "$FUTSPEND_TXID" "$FUTSPEND_AMOUNT" "$TOPUP_SATS_ACTUAL" "$FUTURE_SPECIAL_FEE_SATS" \
    "$TOPUP_SUCCESS_S" "$FUTURE_READY_S" "$FUTURE_SPENDABLE_S" "$FUTSPEND_SUCCESS_S" \
    "$ASSETS_JSON"
printf '%s: PASS — receive+send+future(%s)+asset cycle complete in %s s (budget %s s)\n' \
    "$SUITE" "$FUTURE_MODE" "$TOTAL_S" "$RUN_DEADLINE_S"
exit 0
