# RETRY-NOTES p3-b4-cli (P3-B4-5)

## State
- Base 35f59750 (B4-4, == origin/main at claim). WIP commit: `git log -3`.
- `--connect` global flag + P2pBroadcaster wiring in cli.rs (clippy clean):
  value parser `parse_connect`; `start_core(data_dir, network, endpoints)`
  wires `rl_core::broadcast::P2pBroadcaster::from_params` via
  `rl_core::set_broadcaster(Arc::new(..))` after `Core::start`; all 10
  call sites pass `cli.connect.as_ref().map_or(&[], Vec::as_slice)`.
- crates/rl-cli/tests/e2e_regtest.rs written in full: SKIP logic
  (RL_REGTEST_ENV → default tools/regtest/regtest-env.json; missing/dead
  → "SKIP (no harness)"), harness plumbing (env-json parse, curl RPC with
  cookie creds, `cargo run -q -p xtask -- regtest <verb>` wrappers,
  mocktime/mine helpers), CLI plumbing (sync/history/balance/status/
  receive via the binary), scenarios 1-4 + full-mode restore at the end.
- gate.rs G1 workspace profile: `step("rl-cli e2e (live harness)",
  || cli_e2e_regtest(&root))` right after the harness smoke; helper sets
  RL_REGTEST_ENV=tools/regtest/regtest-env.json and runs
  `cargo test -p rl-cli --test e2e_regtest`.

## BLOCKED ON SCOPE (kanban_block needs-scope posted)
The four scenarios need wallet-state observation (Instant/Pending/
Confirmed/Final/balance rollback), which only happens if the SPV runtime
converges — i.e. a production `SpvSide` is wired (`rl_core::set_spv_side`
after start; trait in crates/rl-core/src/spv.rs, ~lines 160-330).
Exhaustive grep: NO production side exists anywhere (rl-core/rl-spv/
rl-p2p have only test fakes). rl-cli cannot host it: PLAN §4.3 layering
table (xtask/src/checks.rs deps_check, covers ALL dep sections incl.
dev-deps; R2 review re-checks "rl-cli depends only on rl-core"). So the
side must live in rl-core — outside this card's owns.

## Remaining steps (smallest first)
1. Scope decision from the board (see card comment): (a) add
   `crates/rl-core/src/live.rs` (+lib.rs export) to P3-B4-5 owns, or
   (b) split a P3-B4-6 card for the side and depend B4-5 on it.
2. Implement the production side in rl-core (adapter over existing
   A-lane building blocks — see "Core refs" below), wire it into
   cli.rs `start_core` right next to the broadcaster (set_spv_side after
   start; endpoints from the same --connect list).
3. Run: cargo xtask regtest up (THIS worktree — do not reuse p3-b4-core's
   env), cargo test -p rl-cli --test e2e_regtest (live run), fix, then
   `cargo xtask regtest down`.
4. Gates: G0 --crate rl-cli --card P3-B4-5 and --crate xtask --card
   P3-B4-5; post scenario output to a card comment; squash to
   `[P3-B4-5] rl-cli: regtest E2E + G1 hook`, Card: P3-B4-5, push
   swarm/p3-b4-cli to local origin only.

## Verified so far
- clippy -p rl-cli --all-targets -D warnings: clean (connect wiring).
- e2e test compiles; without a harness it prints "SKIP (no harness)"
  and passes (verify: cargo test -p rl-cli --test e2e_regtest).
- No processes left running by this run.

## Core / harness refs (don't re-grep)
- SpvSide trait: crates/rl-core/src/spv.rs ~160-330 (phases: header
  sync / mempool watch / spork check); set_spv_side seam in api.rs
  (lib.rs re-export like set_broadcaster at lib.rs:21).
- Building blocks to adapt (all tested in their own crates):
  rl-spv headers/SmlSync + TcpMnListFetcher (A1-2), chainlock live
  (A2-2), fetch_sporks (A3), TcpScanPeer scan (A4-4; tests/scan_
  regtest.rs shows the full RL_REGTEST_ENV→TcpScanPeer wiring),
  MempoolWatcher + IsdLockChecker (A5-2; tests/mempool_regtest.rs).
- Harness verbs (tools/regtest/rl_env.py): fund ADDR AMT (RTM float,
  waits ≤60s for IS lock, bumps mock clock 3s/poll while waiting),
  mine N (node0 generatetoaddress), mocktime SECS (from tip),
  mode mainnet|full (sporks 2+19), invalidate/reconsider <blockhash>
  (waits all nodes agree), rpc <idx> <method>. Env json schema:
  {nodes:[{idx,role,p2p_port,rpc_port,rpc_user,rpc_password}],
  mocktime, faucet, sporks_enabled, chainlock, islock}.
- 600 s rule: a non-IS-locked tx only mines once >600 s old on the
  MOCKED clock (harness comment in mine_until_confirmed). Quorum
  signing/ChainLock relay run on the mocked clock → bump it every poll
  when waiting for a lock (wait_tip_chainlocked does this).
- TxStatus names (rl-core api.rs:292): unverified/pending(instant? no —
  Unconfirmed→"pending")/instant/confirmed/final/conflicted/dropped.
  CLI json: history rows {txid,height,timestamp,status,net_sats,label};
  balance confirmed_sats; status tip.chainlocked; send
  {ok,draft{miner_fee_sats},confirmed,txid}; sync {ok,synced,phase,…}.
- P2pBroadcaster: rl-core broadcast.rs:47 — first two endpoints take
  the tx, third waits for the inv echo; regtest: any three smartnodes.
