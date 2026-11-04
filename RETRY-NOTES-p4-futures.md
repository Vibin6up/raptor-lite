# RETRY-NOTES P4-B1-3 (futures e2e: blocks and mocktime)

## Card
New `crates/rl-cli/tests/e2e_futures.rs` + `.cards/P4-B1-3.*`. Single commit
`[P4-B1-3] e2e: futures on regtest, blocks and mocktime`, trailer `Card: P4-B1-3`,
push branch `swarm/p4-futures` to local origin. Check: regtest up → `agent-cli test e2e_futures`
→ regtest down → G0 rl-cli. Limit 3 attempts.

## Verified facts (do NOT re-derive)
- Harness: `cargo xtask regtest up` (env json `tools/regtest/regtest-env.json`; 5 nodes:
  node0 = controller/faucet (role "controller"), 4 smartnodes). `status` shows
  faucet_balance/height/sporks. Spork22 ACTIVE at up: SPORK22_FEE=25600 → 100 RTM futures fee.
- `mocktime SECS` verb (rl_env.py:826): setmocktime = tip_block_time + SECS on ALL nodes;
  mocktime persists whole env life (genesis 1614369600 + bumps ≈ 16143696xx = year 2021).
- Faucet block reward ≈ 4 RTM/block; coinbases immature for 100 confs (`mine N` verbs
  generatetoaddress to faucet; `getwalletinfo.immature_balance` huge, `balance` lags by ~100 blocks).
  Test self-heals: mine 10-block batches until `getwalletinfo.balance >= 350` before spending.
- Core reject reason: `bad-txns-premature-spend-of-future` (consensus/tx_verify.cpp:113).
- Core wallet selection: matured future coins ARE selectable (wallet.cpp:2124-2146
  `isFutureSpendable`: isBlockMature || isTimeMature). Raptor Lite wallet: ledger
  `future_unlocked` (rl-wallet/src/ledger/mod.rs:~630) honors BOTH triggers
  (block: tip-height - confirmed_height >= maturity; time: now_secs - confirmed_time >= lock_time),
  BUT FLAG_FUTURE_LOCKED is set at ingest (mod.rs:360) and NEVER cleared; coinselect
  `is_spendable` (coinselect/mod.rs:160) statically excludes it → `send` NEVER selects a
  future coin in RL (divergence vs Core; not fixable in this card — owns = test files only).
  Test documents this: "normal send selects it" is proven node-side (explicit-input spend
  accepted at maturity) + wallet-side spendable flag/balance move.
- `now_secs()` (mod.rs:301) = wall clock (2026). Node mocktime = 2021. ASYMMETRY: a time-lock
  future in this harness is spendable to the wallet IMMEDIATELY (wall - mock ≈ 1.8e8 s ≥ lock_time)
  while the NODE stays locked until mocktime advances lock_time past the confirmed block time.
  Scenario 2 pins exactly that: wallet spendable=true + balance available at t=0, node REJECTS
  the spend (its own clock), then `mocktime 601` + mine → node ACCEPTS. No real-time sleep needed.
- rl-cli tests can ONLY use rl-cli deps: rl-core (api, no builder surface — confirmed by probe:
  `rl_wallet` unresolved in tests; Cargo.toml not in owns). So "built with the builder directly,
  bypassing selection" = the FAUCET's wallet raw-tx builder: createrawtransaction(explicit
  inputs, no coin selection) → signrawtransactionwithwallet → sendrawtransaction. The faucet
  signs our coin via `importprivkey` of the shared WIF.
- Shared WIF design: wallet A = `create` (HD; does `future send`). Wallet B = `import --file`
  (fresh dir; WIF-only; tracks the coin, `future list`, balances). Faucet `importprivkey` same
  WIF → can sign spends of B's outputs. WIF constant in test (regtest-only throwaway, prefix 0xEF):
  cUUk4QYK8Bd7LXPBCWrczcB6Kfa8vT6nyrV24sKpvAz7PHR6ns2B (compressed).
- `import` (cli.rs:1037) requires EMPTY data dir (= restore --wif file variant).
  `derive_external` (wallet_runtime.rs:473) falls back to first imported key → `receive` on B
  returns the WIF's P2PKH address.
- WIF-only wallet CANNOT `send` (draft_send: rt.keychain None → WalletLocked, send.rs:206).
  HD wallet CAN send but its selection excludes future coins (above).
- Faucet `sendtoaddress <addr> <amt> {"future_maturity":N,"future_locktime":S}` creates a future
  (rpcwallet.cpp:393-447, FuturePartialPayload; both fields required non-null when object non-empty;
  -1 disables a trigger; special fee from spork22). `fundrawtransaction` STRIPS the type-7 payload
  (CWallet::FundTransaction rebuilds type-0) — do NOT use fundraw for futures.
- CLI JSON shapes:
  - `create --json` → {ok:true}; `receive --json` → {address}; `balance --json` →
    {ok, confirmed_sats, unconfirmed_sats, future_locked_sats, *_rtm}.
  - `future send --yes --json` → {ok, draft:{id, miner_fee_sats, special_fee_sats, size_bytes,
    warnings[], inputs[], outputs[]}, confirmed, txid}. special_fee_sats = 10_000_000_000 (100 RTM).
  - `future list --json` → {ok, tip_height, locks:[{txid, amount_sats, amount_rtm, maturity,
    lock_time, confirmed_height, confirmed_time, spendable, countdown}]}.
  - `sync --connect <3 smartnode p2p> --timeout 180s --json` → exit 0 + {synced:true}.
  - `xtask regtest fund ADDR AMT` → "fund ok txid=... instantlock=...".
- e2e_regtest.rs pattern to copy: load_env/rpc(curl)/xtask/xtask_ok/mocktime/mine/cli(
  env_remove RL_DATA_DIR, RL_VAULT_PASSWORD)/json_stdout/sync/receive; single #[test], sequential
  scenarios, SKIP (no harness) if env json missing or node0 dead; $E2E_ONLY subset optional.
- Harness hygiene: leave full mode; end with mocktime(60)+mine(1) (e2e_regtest does too).
  p4-scan env (other tree) untouched. `cargo xtask regtest down` at the very end (card check).

## Scenario plan (one #[test], sequential, shared live chain)
Setup: A=create(dirA), addr_A=receive; B=import --file wif(dirB), addr_B=receive(B);
faucet importprivkey W; mine until faucet getwalletinfo.balance>=350; fund addr_A 230; sync A; sync B.
S2 first (start node-side mocktime work): A `future send --after-time 600 --amount 1_000_000_000 --to addr_B`;
  mine 1; sync A+B; B future list: lock_time=600, spendable=true (wall-clock asymmetry — documented);
  B balance: coin in available, future_locked_sats 0.
  faucet_spend(locked outpoint) → REJECT "bad-txns-premature-spend-of-future";
  mocktime 601 + mine 1 → faucet_spend same outpoint → ACCEPT (txid in mempool); mine 1; sync B.
S1: A `future send --after-blocks 3 --amount 1_000_000_000 --to addr_B`; mine 1; sync A+B;
  B future list: maturity=3, spendable=false, countdown.blocks_left=3; balance future_locked_sats=1e9.
  faucet_spend → REJECT (same reason). mine 2 (tip-H=2): sync B → still locked.
  mine 1 (tip-H=3): sync B → spendable=true; future_locked_sats 0, confirmed/available +1e9.
  faucet_spend → ACCEPT; mine 1; sync B → coin spent (available -1e9, future list entry gone).
S3: faucet `sendtoaddress addr_B 5 {"future_maturity":2,"future_locktime":-1}` → txid; sync B;
  B future list: maturity=2, spendable=false; future_locked_sats=5e8. mine 2; sync B →
  spendable=true; locked 0, available +5e8. faucet_spend → ACCEPT; mine 1; sync B → spent.
Teardown: mocktime(60)+mine(1); println green.

## Faucet budget
start 320 (measured 2026-11-03, height 180) → top-up to 350 (+mine ≤2 batches of 10).
out: fund 230 + S3 (100+5+fee) ≈ 335 + misc. Fits.

## Status — compiles clean (clippy 0) 11-03; first live run pending
[update as you go]

## Run log
- run1 (b7288847 code): FAILED at `receive` on wallet B: "no address source: no xpub row
  and no imported keys". FIX: imported-key wallets only materialise keys when UNLOCKED —
  `receive` needs `--password` (AddressArgs doc says so). Fixed in receive() helper.
  Also fixed mine_and_sync to take Option<&str> dir_a (scenario 3 passes None).
- run2: launched 11-03 ~22:5x, /tmp/e2e_futures_run2.log. Got through setup (create/
  import/receive/fund/top-up/sync, height 250) then `future send` exit 3 "spork 22 unknown".

## RUN 3 findings (11-03 late, retry of this card)
- ROOT CAUSE of "spork 22 unknown": rl-core/src/send.rs `SPORK_SPECIAL_TX_FEE_ID` was
  `"22"`, but the sporks table stores Core's decimal spork id — and Raptoreum's ids are
  NOT 10000+ordinal: `SPORK_22_SPECIAL_TX_FEE = 10021` (Core src/spork.h:43; spec
  07-sporks.md:15 "10021 SPECIAL_TX_FEE (spork 22)"). Wallet rows were {10001,10002,
  10016,10018,10021} — 10021 = 25600 WAS present; the lookup just never matched.
  FIXED: const now "10021" (P4-B1-3's one-line rl-core fix; file added to
  .cards/P4-B1-3.owns — it's already in merge-base..HEAD via P4-B1-2).
- FEE BYTES (Core src/future/fee.cpp: getFutureFees = value & 0xff LOW byte;
  src/assets/assets.cpp: getAssetsFees = value >> 8 & 0xff HIGH byte). Harness
  SPORK22_FEE=25600=0x6400 → futures fee 0 RTM, asset fee 100 RTM. Test now reads the
  node's own value via `spork show` RPC (node0, direct curl) and asserts the draft
  matches (fee 0 in this harness; spec 05's 100 RTM live vector is 25700=0x6464).
  Draft warning text (send.rs ~line 321): "this future costs N RTM in network fees on
  top of the miner fee" — assert substring "RTM in network fees".
- S3: unconfirmed mempool coins count in NO balance bucket (ledger balances():
  height=None + Unverified → nothing) → S3 now mine(1) BEFORE syncing B, asserts
  locked 1-of-2 (countdown.blocks_left=1), then mine(1) → spendable.
- faucet_sparam: helper now takes out_rtm (S2/S1 spend 10 RTM coins → 9.9 out; S3's
  5 RTM coin → 4.9 out).
- Operator note (Claude 11-03 22:5x): FLAG_FUTURE_LOCKED-never-cleared finding CONFIRMED
  real; P4-B1-F1 fixes rl-wallet right after in THIS tree and also owns e2e_futures.rs.
  Finish as scoped; the commit body must name the explicit-input spend as the
  workaround F1 replaces with a normal send.
- run3 (spork-id fix in): FAILED 87s at node_futures_fee_rt: MY OWN TYPO — the
  helper looked up key "SPA**R**K_22_SPECIAL_TX_FEE" (A) but the node's key is
  "SPA**O**RK_22..." (O); od of the source vs the panic dump proves it. Fixed
  run4 (verified DBG dump: key present, get() then matches). Never trust a
  visual diff of SPARK/SPORK — byte-compare with od.
- run5: spork fee check PASSED. New failure: setup assert "funding must be
  confirmed" — A's balance all zero. ROOT CAUSE: xtask `fund` = sendtoaddress
  only (mempool, IS-locked, NOT mined; rl_env.py cmd_fund ~line 812). The
  assert used to pass in runs 2-4 ONLY because top_up_faucet mined (faucet was
  low). Run 5 the faucet was already >=350 → top_up mined 0 → the 230 RTM sat
  in the mempool (listtransactions: conf=0) → wallet A saw nothing (RL wallet
  balances do not count mempool-only coins). FIX: setup now does
  top_up_faucet() FIRST, then fund(), then an explicit mine(2) before the
  syncs (confirms the funding regardless of faucet state; also sweeps any
  stale mempool funding from earlier runs — run5's d18a83a0... is still in
  the mempool, harmless, will confirm on next mine).
