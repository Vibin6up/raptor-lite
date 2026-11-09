# Phase 4 fixes (Fable 5.1 review): staging copy

Source: `fable-findings/` (48 findings; this set covers the P4 ones, 001-035). Decisions: `p5-staging/SIGNOFF.md`
(Michael, 11-07). `p4f_cards.py stage` builds each card as its body plus the Common section below.

## Common to every card (staged with each body — measure the staged file)

- **Your finding files** are in `/mnt/d/Qwen3.8-27B/raptor-lite/fable-findings/` (Fable 5.1's review of main
  `8b1bea59`; paths in them are relative to the repo root). Read each one your body names first: "What's wrong",
  "Suggested change", "Test to add". Your body's Decisions win where they differ. Fable can be wrong: if the code
  disagrees with a finding, post the evidence (`file:line`) and block `needs_input`.
- **Review cards (`-R`) are read-only** until their verdict: check the base with `git log` and
  `git merge-base --is-ancestor`; never merge `origin/main` into a branch under review. A CLEAN review merges
  as its body says.
- Repo `/home/superinodez/src/raptor-lite`. Worktree `.worktrees/<slug>`, branch `swarm/<slug>`. The first
  card of a slug is dispatched `worktree:<path>`; later cards and reviews `dir:<same path>`.
- **Run bin/agent-cli first.** `agent-cli where name` instead of grep; `agent-cli show FILE name` instead of
  sed; `agent-cli outline FILE`; `agent-cli test TARGET`; `agent-cli core` reads Core 458a069. Your card and
  comments are in your prompt, so skip `kanban_show`.
- **Read little, commit often.** Read only what the body and the finding name. `sed -n` windows ≤ 80 lines; never
  print a file over 300 lines. Output is cut at 150 lines / 12,000 bytes. Write code within your first 15 tool
  calls. WIP-commit after every file you finish.
- **Notes** in `RETRY-NOTES-<slug>.md` at the tree root; read it first after a compaction or on a retry; list it
  in `.owns`; delete it before your final commit.
- **Clippy in tests:** integration-test helpers that unwrap need `#![allow(clippy::expect_used,
  clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)` after the `//!` docs.
- **Base check at start** (first run only): `git fetch origin && git merge --no-edit origin/main` (conflict →
  block `dependency`). Dependents also check `git merge-base --is-ancestor` for each predecessor branch named.
- **Finishing order:** (1) squash your own WIPs: `git reset --soft <your start commit>`, one commit
  `[P4F-X] …` with trailer `Card: P4F-X`; (2) `git fetch origin && git merge --no-edit origin/main`; (3) G0
  `cargo xtask gate card --crate <c> --card P4F-X` for every crate you touched (tools-only: `--card P4F-X`);
  (4) push your branch to local origin (never main, never GitHub). Every changed file must match
  `.cards/P4F-X.owns`.
- **Byte order (AGENTS.md rule 7):** hashes hold Core's internal bytes; only `Display`/`FromStr`/
  `to_display_hex`/`from_display_hex` reverse. Never `.reverse()` a hash.
- **Frozen:** rl-primitives signatures, `rl-primitives::events`, the rl-core API (`api.rs`), except where your
  body says "contract change". Deps: `deps-allowlist.toml` is closed.
- **Changed what rl-wallet, rl-core or rl-spv report** (a balance, a status, coin selection, sync)? Also run
  `agent-cli test e2e_regtest` (rl-cli).
- **LIVE (harness):** one card on the regtest harness at a time; `cargo xtask regtest down` when you finish;
  never touch it while a gate runs in another tree.
- Network: mainnet P2P port 10226 only; ElectrumX `x1/x2.raptoreum.com` (50001/50002) allowed. Unit tests touch
  no network. Local mainnet node (RPC 127.0.0.1:18776): read-only RPC only; never stop it; no wallet RPC. Never
  print or copy anything under `~/.config/raptor-lite-tests/`. No mainnet spend in any card.
- Data: fresh temp dirs; never delete another card's data; stop processes by pid file only.
- AGENTS.md and docs/PLAN.md are not yours: if one needs a change, post the exact text as a comment.
- Can't finish: WIP-commit, comment what's left, block `needs-split`. Never force a red gate.

---

## Build cards

## P4F-1 — futures: `--after-time` becomes a duration; no negative or absurd triggers

**Worker:** `worker-gpu0` · **Parent:** none (from main) · **Slug:** `p4f-futures`.

Lane: closed
Effort: xhigh

Findings: `001-critical-a1-after-time-absolute-as-relative-locktime.md`,
`003-low-a1-negative-trigger-makes-future-unspendable-forever.md`. Core's `lockTime` is seconds after the
confirming block's time (`agent-cli core` tx_verify.cpp:109-111); the CLI passes a calendar instant through.

Start here: `cli.rs` `FutureSendArgs` (~480-492), `cmd_future_send` (~2915-2945), `print_future_unlock_rule`
(~3024-3033), `parse_after_time` (3183) and its tests (3491); rl-core `send.rs` `draft_send` trigger checks
(~210-238); `tests/e2e_futures.rs` S5 (`--after-time 600`, ~859 and ~1196).

Owns: `crates/rl-cli/src/cli.rs` (those items only), `crates/rl-core/src/send.rs` (`draft_send`'s trigger checks
only), `crates/rl-core/src/api.rs` (`FutureParams` only, contract change below), `crates/rl-cli/tests/e2e_futures.rs`,
`crates/rl-core/tests/` (a new test file), `.cards/P4F-1.*`.

Decisions (Michael, 11-07):
1. `--after-time` stays a date/time (Unix seconds or ISO-8601), converted by a pure function
   `after_time_to_lock(s, now) -> Result<i32, _>`: `instant − now`. Refuse ≤ 0 ("in the past") and > `i32::MAX`.
   The help text says Core counts from the confirming block's time, so it unlocks a few minutes after that date.
2. `--after-blocks`: clap range 0..=`i32::MAX`.
3. Contract change: `FutureParams` gains `long_lock: LongLockOverride` (`None` default, `OverOneYear`,
   `OverTenYears`; update every constructor). In `draft_send`: a trigger `Some(n)` with `n < 0` is an error; at
   least one trigger must be `Some(n ≥ 0)`. Over 1 year (`lock_time > 31_536_000` s or `maturity > 262_800`
   blocks at 2 min) needs at least `OverOneYear`; over 10 years (`> 315_360_000` s or `> 2_628_000` blocks) needs
   `OverTenYears`. Typed errors name the override needed. CLI (Michael: a double override for 10 years):
   `--allow-long-lock` = `OverOneYear`; `--allow-long-lock --allow-very-long-lock` = `OverTenYears`;
   `--allow-very-long-lock` alone is a usage error. Both apply with or without `--yes`.
4. `print_future_unlock_rule`: the duration ("unlocks 30 days after it confirms") plus the estimate: now +
   lock_time for a draft, confirmed_time + lock_time for a confirmed future. Never `fmt_unix_utc(lock_time)`.
5. Unchanged: `FutureTx.lock_time`, `future_mature`, `lock_countdown`, the payload.
6. Tests: the finding's three (unit with a fixed `now`; e2e S5 variant with an ISO instant 600 s past the
   harness mocktime, spendable after mocktime +700 and one block; `draft_send` refuses negative triggers, >1 year
   without `OverOneYear`, >10 years with only `OverOneYear`). Keep the existing `--after-time 600` cases working as Unix time 600, which
   is now "in the past": change them to ISO instants.

Check: `agent-cli test` for the new unit tests; `agent-cli test e2e_futures` twice (LIVE); G0 rl-cli, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-1] futures: --after-time is a duration from now; trigger guards`, `Card: P4F-1`, pushed.

---

## P4F-2 — futures: the spork 22 fee only when the spork is active

**Worker:** `worker-gpu0` · **Parent:** P4F-1 · **Slug:** `p4f-futures` (dir).

Lane: closed
Effort: xhigh

Finding: `002-medium-a1-spork22-fee-ignores-active-rule.md`.

Start here: rl-core `send.rs` `spork22_futures_fee_rt` (~1093-1108); rl-spv `sporks/mod.rs` `is_active` and
`decode_special_tx_fee` (~194-199); in Core, how the futures fee reads spork 22 (`agent-cli core` grep
`SPORK_22`); cite Core's `file:line` in the commit body.

Owns: `crates/rl-core/src/send.rs` (`spork22_futures_fee_rt` only), `crates/rl-spv/src/sporks/mod.rs` (one shared
helper), their tests, `.cards/P4F-2.*`.

Decisions:
1. Follow Core exactly: if Core charges nothing while the spork is inactive, return `Some(0)`; if Core's rule
   differs from the finding, Core wins and you say so in the commit body.
2. No stored spork row stays "refuse" (unknown is not zero).
3. Unit tests: active → the decoded fee; inactive (value in the future) → Core's rule; no row → refused.

Check: the unit tests; `agent-cli test e2e_futures` once (LIVE); G0 rl-core, rl-spv.

Limit: 3 attempts.

Done when: one commit `[P4F-2] futures: spork 22 fee follows Core's active rule`, `Card: P4F-2`, pushed.

---

## P4F-3 — asset sends: combined id ranges, the fee-shape underflow, the change output size

**Worker:** `worker-gpu1` · **Parent:** none (from main) · **Slug:** `p4f-asset-fees`.

Lane: open
Effort: medium

Findings: `005-medium-a2-unique-range-rule-stricter-than-core.md`, `006-low-a2-asset-fee-pass-a-u64-underflow.md`,
`007-low-a2-asset-change-output-sized-72-not-106-bytes.md`.

Start here: rl-wallet `builder/mod.rs` rule 3 (~710-730) and `combine_unique_ranges`; rl-core `send.rs`
`fee_size` (~740-756), pass A (~781-792), the change output (~995); `Script::p2pkh_asset_transfer`.

Owns: `crates/rl-wallet/src/builder/mod.rs` (rule 3 only), `crates/rl-core/src/send.rs` (those items only),
`crates/rl-primitives/src/script.rs` only if you add `asset_transfer_script_len` there (no signature change),
their tests, `.cards/P4F-3.*`.

Decisions: as the three findings say. 005: combine the input side too. 006: pick the shape with each shape's
own fee, `saturating_sub` throughout. 007: size the change output from its real script (106 B fungible).
Tests: each finding's test, plus `agent-cli test e2e_assets` once (LIVE).

Check: unit tests; e2e_assets; G0 rl-wallet, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-3] asset sends: id ranges, fee shapes, change size`, `Card: P4F-3`, pushed.

---

## P4F-4 — imported keys: uncompressed WIFs get their own address; sweep skips special coins

**Worker:** `worker-gpu1` · **Parent:** none (from main) · **Slug:** `p4f-wif`.

Lane: closed
Effort: xhigh

Findings: `028-medium-a7-uncompressed-wif-keys-get-the-compressed-address.md`, `029-low-a7-sweep-ignores-coin-flags.md`.

Start here: rl-wallet `keys/imported.rs` (~41-56); rl-core `send.rs` (~1223-1230, ~1433-1534 `sweep_imported`);
rl-wallet `builder/mod.rs` signing push and size (~396-411); rl-core `wallet_runtime.rs` (~737-757).

Owns: those files (those items only), their tests, `crates/rl-cli/tests/` (one new e2e case), `.cards/P4F-4.*`.

Decisions:
1. Support uncompressed keys (don't refuse them): `ImportedKey::public_key_bytes()` returns 33 or 65 bytes per
   the WIF flag, used for the address, keymap, sweep, key material and the signature push; an uncompressed
   input is sized 180 B. Vault encoding unchanged.
2. Sweep: only `Coin::is_spendable()` coins, never `FLAG_ASSET`; skipped coins named in `warnings`.
3. Tests: a known uncompressed WIF vector (Core's `key_tests` or `test-vectors/`) → the address Core gives;
   sign + verify; regtest e2e: fund the uncompressed key's address, import the WIF, sync sees the coin, sweep
   it. Sweep with an asset coin present leaves it and warns.

Check: unit tests; the new e2e twice (LIVE); `agent-cli test e2e_regtest`; G0 rl-wallet, rl-core, rl-cli.

Limit: 3 attempts.

Done when: one commit `[P4F-4] imported keys: uncompressed WIFs, sweep coin flags`, `Card: P4F-4`, pushed.

---

## P4F-5 — assets: wire the metadata resolver; `asset resolve`; `ROOT|sub` names

**Worker:** `worker-gpu1` · **Parent:** none (from main) · **Slug:** `p4f-asset-meta`.

Lane: closed
Effort: xhigh

Findings: `004-high-a2-asset-meta-resolver-never-wired-asset-send-unusable.md`,
`008-info-a2-sub-asset-name-differs-from-core.md`. Nothing in the product calls `asset_meta::resolve`, so asset
send is always refused and `assets` shows "unknown"; the suites seed the row by hand.

Start here: rl-core `asset_meta.rs` `resolve` (353) and `proven_meta` (~432-457); rl-core `spv.rs` the startup
phases and the steady round (where scan/mempool finish; `electrum_fast_restore` for how it builds its client and
honours SOCKS5); rl-cli `cmd_asset_send` and `cmd_assets` (~2089-2140, ~2758-2841); `examples/asset_meta_live.rs`.

Owns: `crates/rl-core/src/asset_meta.rs`, `crates/rl-core/src/spv.rs` (one new resolve step and its calls only),
`crates/rl-cli/src/cli.rs` (`asset resolve`, the asset send message, the sync summary line), `crates/rl-core/tests/
asset_meta.rs`, `crates/rl-cli/tests/e2e_assets.rs` (comments only), `tools/suites/mainnet-ro.sh` (one new
read-only section), `.cards/P4F-5.*`.

Decisions (Michael, 11-07):
1. Electrum on: after the scan and mempool phases, after a fast restore, and in each steady round, every held
   asset id without a `Verified` row goes through `resolve` (client to the configured servers, SOCKS5 as fast
   restore does; held headers; anchor). Height: verbose `blockchain.transaction.get` `height`, or `get_history`
   of an output's scripthash; the merkle proof binds it. A failure is a `Warning`, never an exit; retry an asset at
   most every 10 minutes. Rung 3 stays off.
2. Electrum off: nothing contacts Electrum until the user asks: new `rl-cli asset resolve <id>` (runs rung 2 once,
   prints the result, `--json`).
3. Messages: unresolved asset send → "metadata not verified yet: run `rl-cli asset resolve <id>` (or turn on
   Electrum)"; sync prints "resolved N asset(s)" when N > 0.
4. 008: sub-assets store `ROOT|sub` as the finding says; `AssetMeta`'s shape stays.
5. The verified-only send rule and the monotone cache upsert stay.
6. Tests: the finding's scripted-Electrum test (empty table → `Verified` → `draft_asset_send` succeeds; unwired →
   fails); Electrum off → the scripted server sees zero connections. Regtest has no Electrum: keep e2e's
   `seed_verified_meta` and mark it as the stand-in.
7. Live, read-only: a mainnet-ro section runs `asset resolve` for one known mainnet asset id (the suite's asset)
   in a fresh temp wallet and checks name and decimals. Run that section once.

Check: unit and integration tests; `agent-cli test e2e_assets` once (LIVE); the mainnet-ro section once; G0
rl-core, rl-cli, tools.

Limit: 3 attempts.

Done when: one commit `[P4F-5] assets: resolver wired into sync, asset resolve, ROOT|sub`, `Card: P4F-5`, pushed.

---

## P4F-8 — SOCKS5 for every command and the services client

**Worker:** `worker-gpu1` · **Parent:** none (from main) · **Slug:** `p4f-services-net`.

Lane: open
Effort: medium

Finding: `025-high-a6-socks5-ignored-by-every-command-but-restore-fast.md` (the CLI and services half; P4F-12
does the P2P half).

Start here: rl-cli `--socks5` (~116-122), `start_core` (~950-979) and its callers (`grep -n "SOCKS5 likewise"`, 17
sites), `cmd_restore` (~1365); rl-core `api.rs` `CoreConfig.socks5` doc, `build_service_client` (~932-942).

Owns: `crates/rl-cli/src/cli.rs` (`--socks5` help, `start_core` and its call sites' arguments only),
`crates/rl-core/src/api.rs` (the `CoreConfig.socks5` doc comment only), `crates/rl-cli/tests/` (one new file),
`.cards/P4F-8.*`.

Decisions:
1. `start_core` always passes `cli.socks5` into `CoreConfig.socks5`; drop the "SOCKS5 likewise" `None`s.
2. Help and doc: "Electrum and online services go through it; peer connections from P4F-12". No P2P change here.
3. Tests: `--socks5 socks5://127.0.0.1:1 price` fails with a proxy error (never direct); a scripted SOCKS5 stub
   (tokio, test-local) sees the price request; no network in tests.

Check: the new tests; `agent-cli test e2e_regtest`; G0 rl-cli, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-8] SOCKS5 for every command and the services client`, `Card: P4F-8`, pushed.

---

## P4F-9 — services: body size caps and URL checks

**Worker:** `worker-gpu1` · **Parent:** P4F-8 · **Slug:** `p4f-services-net` (dir).

Lane: open
Effort: medium

Findings: `026-low-a6-service-bodies-read-without-size-cap.md`,
`027-low-a6-url-hygiene-currency-interpolation-release-url-version.md`.

Start here: rl-services `lib.rs` `fetch_text`/`fetch_bytes` (~466-479, ~552-566, ~608-626), the currency and
release URL code (~322-343, ~489-492); rl-core `asset_meta.rs` (~219-224); rl-cli (~2503-2508).

Owns: `crates/rl-services/src/lib.rs`, `crates/rl-core/src/asset_meta.rs` (~219-224 only),
`crates/rl-cli/src/cli.rs` (~2503-2508 only), their tests, `.cards/P4F-9.*`.

Decisions: as the findings say: one `read_capped` helper (64 KiB price/release, 256 KiB explorer,
`MAX_PREVIEW_BYTES` previews); back off on 429; currency `^[a-z]{3}$` before use; the release `html_url` must be
`https://github.com/<owner>/<repo>/releases/...`; the build version comes from `CARGO_PKG_VERSION`. Tests:
mocked HTTP, over-cap body refused, bad currency refused, foreign release URL refused.

Check: unit tests; G0 rl-services, rl-core, rl-cli.

Limit: 3 attempts.

Done when: one commit `[P4F-9] services: body caps, URL checks`, `Card: P4F-9`, pushed.

---

## P4F-13 — steady state: the watch set grows; quiet rounds stop re-handshaking

**Worker:** `worker-gpu1` · **Parent:** P4F-10-R · **Slug:** `p4f-watch-grow`.

Lane: gated
Effort: xhigh

Findings: `017-medium-a4-steady-state-pump-never-grows-the-watch-set.md`,
`020-low-a4-pump-opens-dozens-of-connections-per-round-without-new-tip.md`.

Start here: rl-core `live.rs` `pump` (~274-382, `extend_watch`); rl-core `spv.rs` `pump` (~1927-1973) and the
startup loop's paid-address marking (~2418-2435); rl-spv `live/mod.rs` `peer_tips` (~1015) and the headers pass
entry (~2138-2194).

Owns: `crates/rl-core/src/live.rs`, `crates/rl-core/src/spv.rs` (`pump` only), `crates/rl-spv/src/live/mod.rs`
(`peer_tips` and the pass entry only), their tests, `crates/rl-cli/tests/` (one new live case), `.cards/P4F-13.*`.

Decisions: as the findings say. 017: after a round's events, mark paid own addresses, grow the window, hand the
grown set to the side (`extend_watch` real, with a bloom reload) and re-scan the round's range (bounded by
`SCAN_GROWTH_MAX_PASSES`). 020: a quiet round is `peer_tips()` only; the fork probe and driver run only when the
best announced height is above the stored tip (or on the first round); reuse that round's handshakes.
Tests: regtest live: start follow mode, then pay 60 fresh addresses past the gap one by one; every payment is
seen. A quiet round opens at most one connection per peer (count through a test hook).

Check: the new tests twice (LIVE); `agent-cli test e2e_regtest`; mainnet-ro `sync` 3 runs, each < 15 s
(read-only); G0 rl-core, rl-spv, rl-cli.

Limit: 3 attempts.

Done when: one commit `[P4F-13] steady state: watch growth, quiet rounds`, `Card: P4F-13`, pushed.

---

## P4F-16 — ledger queries: one SQL query per call

**Worker:** `worker-gpu1` · **Parent:** none (from main) · **Slug:** `p4f-ledger-sql`.

Lane: open
Effort: medium

Finding: `033-low-a8-ledger-queries-per-row-roundtrips.md`. The P5 Activity screen pages `history()`.

Start here: rl-core `queries.rs` `history` (~277-350), `amounts_for`/`asset_ids` (~179-260); rl-wallet
`ledger/mod.rs` `balances` (~552-660), `future_lock` (~671-701), header times (~812-829, ~1543-1609).

Owns: those two files (those items only), their tests, `.cards/P4F-16.*`. No API or schema change.

Decisions: as the finding says. Same results: keep the old functions as a test-only oracle and compare on a
generated 2,000-row ledger (receives, spends, futures, assets, labels, equal timestamps). Timing evidence in the
commit body: `history` of 5,000 rows and `balances()` before and after (release build).

Check: unit tests; `agent-cli test e2e_regtest`; G0 rl-core, rl-wallet.

Limit: 3 attempts.

Done when: one commit `[P4F-16] ledger queries: one SQL query per call`, `Card: P4F-16`, pushed.

---

## P4F-6 — Electrum: reply-size cap, one deadline, try the next server

**Worker:** `worker-gpu0` · **Parent:** none (from main) · **Slug:** `p4f-electrum`.

Lane: gated
Effort: medium

Findings: `011-medium-a3-electrum-reply-line-unbounded-oom.md`, `012-low-a3-fast-restore-no-overall-deadline.md`,
`013-low-a3-first-server-error-aborts-instead-of-trying-next.md`.

Start here: rl-electrum `client.rs` `read_line` (~517-532, ~141-143); `transport.rs` `READ_TIMEOUT` (38);
rl-core `spv.rs` `electrum_tip_check` (~1681-1710) and `electrum_fast_restore` (~1845-1899).

Owns: `crates/rl-electrum/src/client.rs`, `crates/rl-electrum/src/transport.rs`, `crates/rl-core/src/spv.rs`
(those two functions only), their tests, `.cards/P4F-6.*`.

Decisions: as the findings say: `MAX_REPLY_BYTES` 8 MiB (over → `Malformed`, disconnect); raw tx hex capped
before decoding; fast-path read timeout 20 s; one 60 s deadline for the exchange → the P2P fallback with a
warning naming the cause; an exchange/unreachable error tries the next server (the last error only when all
fail); a tip within 2 blocks of ours is accepted via `blockchain.headers.subscribe`. Tests: an endless line is
refused; a stalled server hits the deadline; server 1 errors and server 2 restores.

Check: unit tests; `tools/suites/mainnet-ro.sh --only fast_restore` (read-only) PASS, time in the commit body;
G0 rl-electrum, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-6] Electrum: reply cap, deadline, next server`, `Card: P4F-6`, pushed.

---

## P4F-7 — fast restore: block order, one proof burst, a second-server completeness check

**Worker:** `worker-gpu0` · **Parent:** P4F-6 · **Slug:** `p4f-electrum` (dir).

Lane: gated
Effort: xhigh

Findings: `009-medium-a3-same-block-events-sorted-by-txid-spend-before-parent-dropped.md`,
`014-low-a3-prove-all-per-scripthash-bursts-not-one.md`, `010-medium-a3-electrum-omission-not-detected-tls-unverified.md`
(layer 1 only, Michael 11-07).

Start here: rl-core `spv.rs` (~1764-1833: events and their sort); rl-electrum `proof.rs` (~91-212:
`VerifiedEntry`, `prove_all`); rl-wallet `ledger/mod.rs` (~1114-1117, ~1615-1642: how events apply).

Owns: `crates/rl-electrum/src/proof.rs`, `crates/rl-core/src/spv.rs` (the fast-restore functions only), their
tests, `.cards/P4F-7.*`.

Decisions:
1. 009: `VerifiedEntry` gains `pos` (the proven merkle position) and `header_time`; events sort by `(height,
   pos)`; header times feed `note_header_times` for heights below the store base.
2. 014: `prove_many` builds one request list over all histories (same proofs, same window); `prove_all` wraps it.
3. 010 layer 1: after the exchange, ask the other curated server for `blockchain.scripthash.subscribe` of every
   queried scripthash in one burst and compare status hashes. A mismatch → `ElectrumDisagreement` warning and the
   P2P fallback. Other server unreachable → keep the restore, with a warning "completeness not cross-checked".
4. The proof rules and the fallback order don't change.
5. Tests: a block with a parent and its spend whose txids sort the wrong way → the coin ends spent; a scripted
   second server with one status hash different → fallback; one burst (count requests in the scripted server).

Check: unit tests; `tools/suites/mainnet-ro.sh --only fast_restore` (read-only) PASS twice, times in the commit
body (they must stay under the suite's guard); G0 rl-electrum, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-7] fast restore: block order, one burst, completeness check`, `Card: P4F-7`, pushed.

---

## P4F-10 — header sync: the target comes from a quorum; empty replies at the tip mean "synced"

**Worker:** `worker-gpu0` · **Parent:** none (from main) · **Slug:** `p4f-header-target`.

Lane: gated
Effort: xhigh

Findings: `015-high-a4-one-peer-inflated-height-breaks-header-sync.md`,
`018-low-a4-tip-agreement-requires-unanimity-of-every-peer.md`, `019-low-a4-headers-pass-loop-deadline-never-fires.md`.

Start here: rl-spv `sync/tip_agreement.rs` (~85-120); `sync/driver.rs` (~755-765, ~879-942); `live/mod.rs` the
headers pass (~2124-2141, ~2249-2317).

Owns: `crates/rl-spv/src/sync/tip_agreement.rs`, `crates/rl-spv/src/sync/driver.rs`, `crates/rl-spv/src/live/mod.rs`
(the headers pass only), their tests, `.cards/P4F-10.*`.

Decisions (Michael, 11-07):
1. Target = the highest height announced by ≥ 2 peers in distinct /16 groups; else the median. A lone outlier
   above it is ignored for the target, and its peer is demoted for the run.
2. A full rotation of empty replies at the same cursor = at the tip: target = local, the pass finishes normally.
3. 018: unanimity over the eligible (±2 band) tips only. 019: the deadline compares `Instant::now()`.
4. "Follow most work" for peers that serve a longer branch stays (linkage, gate and audit cover it).
5. Tests: the finding's stub (tip, tip, tip+500) → `Ok` at tip; `live_regtest`: a scripted peer (the `sml_sync`
   pattern) with `starting_height = tip + 100` and empty headers → `rl-cli sync` reaches steady state; the deadline
   fires.

Check: unit tests; `agent-cli test live_regtest` twice (LIVE); mainnet-ro `sync` 3 runs, each < 15 s (read-only);
G0 rl-spv.

Limit: 3 attempts.

Done when: one commit `[P4F-10] header sync: quorum target, at-tip detection, pass deadline`, `Card: P4F-10`, pushed.

---

## P4F-11 — forks: follow only verified headers with more work; cancel orphaned audits

**Worker:** `worker-gpu0` · **Parent:** P4F-10-R · **Slug:** `p4f-fork-follow`.

Lane: closed
Effort: xhigh

Findings: `016-medium-a4-empty-getheaders-reply-is-a-free-fork-vote.md`,
`021-low-a4-fork-follow-never-cancels-orphaned-audits.md`.

Start here: rl-spv `live/mod.rs` `classify_peer_reply` (~442-454), `fold_fork_votes` (~359-411), `resolve_fork`
(~2035-2049); `pow/verify.rs` `drop_range` (~497); PLAN §5.10 ("follow most work", ChainLock floor, quorum).

Owns: `crates/rl-spv/src/live/mod.rs` (those functions only), `crates/rl-spv/src/pow/verify.rs`, their tests,
`.cards/P4F-11.*`.

Decisions (Michael, 11-07: PLAN §5.10's literal rule):
1. An empty reply is never a vote. A fork is followed only after its headers are fetched from the voting peers
   into a side buffer, pass `validate_batch`, and carry more chainwork above the fork point than ours. A vote
   without headers never moves the store.
2. Kept: the ChainLock floor, the ≥ 2 peers in 2 /16s quorum, the regtest reorg test's behaviour. No follow to
   the same height twice without new headers.
3. 021: `drop_range(fork + 1, u64::MAX)` before truncating; `collect()` ignores audits above the tip or whose
   header hash no longer matches.
4. Tests: two peers with empty replies → no rollback; a valid branch with less work → no follow; more work →
   follow and `Reorg`; an orphaned audit failure doesn't truncate the new branch.

Check: unit tests; `agent-cli test live_regtest` twice (LIVE); `agent-cli test e2e_regtest`; mainnet-ro `sync`
3 runs, each < 15 s; G0 rl-spv.

Limit: 3 attempts.

Done when: one commit `[P4F-11] forks: verified more-work follow, orphaned audits`, `Card: P4F-11`, pushed.

---

## P4F-12 — SOCKS5 for every P2P connection, failing closed

**Worker:** `worker-gpu0` · **Parent:** P4F-11-R, P4F-8-R · **Slug:** `p4f-socks-p2p`.

Lane: gated
Effort: xhigh

Finding: `025-high-a6-socks5-ignored-by-every-command-but-restore-fast.md` (the P2P half; P4F-8 did the CLI).
PLAN §5.3: all P2P, Electrum and services traffic goes through the proxy when set.

Start here: `grep -rn "Proxy::None" crates/rl-spv/src` (scan/tcp.rs 262 and 819, broadcast.rs 97, live/mod.rs 1078,
1145, 2491); `TcpSegmentFetcher::with_proxy`, `SmlFetcher::with_proxy`; `LiveNet::new`; rl-core `wire_live_side`;
rl-p2p's `Proxy::Socks5` connect (hostnames for non-IP endpoints, as rl-electrum does).

Owns: `crates/rl-spv/src/scan/tcp.rs`, `broadcast.rs`, `live/mod.rs` (connect sites and `LiveNet::new` only),
`chainlock/fetch.rs`, `sml/fetch.rs`, `crates/rl-p2p/src/` (only if the hostname path is missing),
`crates/rl-core/src/spv.rs` and `live.rs` (passing `CoreConfig.socks5` through only), `crates/rl-cli/src/cli.rs`
(the `--socks5` help line only), tests, `.cards/P4F-12.*`.

Decisions:
1. `CoreConfig.socks5` reaches every P2P connect: handshakes, segment and SML fetchers, scan peers, broadcaster,
   spork and ChainLock fetches.
2. Fail closed: with a proxy set, no connection ever goes direct; a proxy failure is a connection error.
3. Tests: a test-local SOCKS5 relay (tokio) in front of the regtest node → `rl-cli --socks5 … sync` reaches steady
   state and the relay saw every connection; `--socks5 socks5://127.0.0.1:1 sync` fails and no peer saw a direct
   connection.

Check: the new tests twice (LIVE); `agent-cli test e2e_regtest`; mainnet-ro `sync` 3 runs without a proxy, each
< 15 s; G0 rl-spv, rl-p2p, rl-core, rl-cli.

Limit: 3 attempts.

Done when: one commit `[P4F-12] SOCKS5 for every P2P connection, fail closed`, `Card: P4F-12`, pushed.

---

## P4F-14 — scan privacy: per-peer stable split, persisted bans, random re-check batches

**Worker:** `worker-gpu0` · **Parent:** P4F-12-R, P4F-13-R · **Slug:** `p4f-scan-split`.

Lane: gated
Effort: xhigh

Findings: `022-medium-a5-partition-stable-per-position-not-per-peer.md`,
`024-low-a5-scan-bans-not-persisted-when-session-errors.md`,
`023-medium-a5-one-scan-peer-can-withhold-its-share-outside-the-defence-window.md` (option 2, Michael 11-07).

Start here: rl-spv `bloom/policy.rs` (~319-464); `live/mod.rs` `ordered_endpoints` (~924-960), `scan_batch`/
`close_batch` (~1329-1411), the session start (~1522-1536, ~1660-1707); `scan/scanner.rs` `begin_defence` (~902-918).

Owns: `crates/rl-spv/src/bloom/policy.rs`, `crates/rl-spv/src/live/mod.rs` (those functions only),
`crates/rl-spv/src/scan/scanner.rs`, their tests, `.cards/P4F-14.*`.

Decisions:
1. 022: a peer's share depends on its identity (peers ordered by `HMAC(key, host:port)` before partitioning);
   it changes only when the peer set changes.
2. 024: bans persist on every exit path and at each batch boundary.
3. 023 option 2: a random 10 % of each scan's batches is re-requested from a different peer under a re-salted
   split; a match missing from the first answer bans that peer and rescans the batch.
4. Tests: the same peers in a different connect order get the same shares; a session error keeps its bans; a
   scripted peer that withholds one match outside the defence window is caught by the re-check (seeded RNG).

Check: unit tests; `agent-cli test scan_core` and `scan_hardening`; `agent-cli test live_regtest` twice (LIVE);
mainnet-ro `sync` 3 runs, each < 15 s, and one full scan probe (time within +15 % of main's); G0 rl-spv.

Limit: 3 attempts.

Done when: one commit `[P4F-14] scan privacy: per-peer split, bans persisted, re-check batches`, `Card: P4F-14`,
pushed.

---

## P4F-15 — efficiency: one shared height index, fewer reopens, cheaper scanner bookkeeping

**Worker:** `worker-gpu1` · **Parent:** P4F-14-R · **Slug:** `p4f-efficiency`.

Lane: gated
Effort: medium

Findings: `030-medium-a8-per-peer-height-hash-index-over-whole-scan-range.md`,
`031-low-a8-store-reopened-and-full-tables-rebuilt-per-round.md`,
`032-low-a8-scanner-step-bookkeeping-is-linear-per-step.md`. Behaviour must not change.

Owns: the files those findings name (those items only), their tests, `.cards/P4F-15.*`.

Decisions: as the findings say: one shared `Arc` height index per session; one open store handle on
`LiveNet`/`SpvRuntime`; cached smartnode endpoints; per-peer owed counters with a debug consistency assert;
`Arc<Batch>`. Evidence in the commit body, before vs after (release): peak RSS of one full-history scan probe,
mainnet-ro `sync` times (3 runs), and `scan_core` time.

Check: `agent-cli test scan_core`, `scan_hardening`, `live_regtest` (LIVE); the evidence above; G0 rl-spv, rl-core.

Limit: 3 attempts.

Done when: one commit `[P4F-15] efficiency: shared index, fewer reopens, scanner bookkeeping`, `Card: P4F-15`,
pushed.

---

## P4F-17 — tests: txid sets in the fast-restore oracle; real-bytes fixtures

**Worker:** `worker-gpu1` · **Parent:** P4F-6-R · **Slug:** `p4f-fixtures`.

Lane: gated
Effort: medium

Findings: `034-low-a9-fast-restore-oracle-compares-counts-not-txid-sets.md`,
`035-low-a9-scripted-fixtures-mirror-the-code-under-test.md` (the fixtures; no mutation step, Michael 11-07).

Owns: `tools/suites/mainnet-ro.sh` (`section_fast_restore` and its selftest), the `scan_probe` output it needs,
`test-vectors/electrum/`, `test-vectors/block/`, `crates/rl-core/tests/fast_restore.rs`,
`crates/rl-core/tests/hidden_catchup.rs`, `crates/rl-spv/tests/full_block.rs`, `.cards/P4F-17.*`.

Decisions:
1. 034: the oracle compares txid sets (both differences printed) and per-utxo spent state; the derived count goes.
2. 035: capture real replies read-only from `x1.raptoreum.com` for one mainnet block with 3-5 txs (an odd count)
   and one real block holding a type-7 tx (from the local node by read-only RPC `getblock`), committed with their
   capture script and a `LOCK.sha256`; the tests use them in place of their own merkle code.

Check: `--selftest`, `--dry-run`, one real `--only fast_restore` (read-only); the changed tests; G0 rl-core,
rl-spv, tools.

Limit: 3 attempts.

Done when: one commit `[P4F-17] tests: txid-set oracle, real-bytes fixtures`, `Card: P4F-17`, pushed.

---

## P4F-T1 — e2e_regtest scenario 2: wait for the PoW frontier instead of reading after one sync

**Worker:** `worker-gpu1` · **Parent:** none (from main; finishes after P4F-18-R) · **Slug:** `p4f-final-wait`.

Lane: gated
Effort: medium

P4F-1's G0 rl-cli went red 3 of 3 at `e2e_regtest.rs` ~697 (scenario 2, "6 confirmations ⇒ final in mainnet mode"):
the row stayed "confirmed". P4F-8's G0 passed the same one-env sequence on main about an hour earlier, and P4F-1's
futures test keeps main's mining and mocktime exactly (23 mines; the same mocktime jumps). Claude's reading: in mainnet
mode there are no ChainLocks, so Final needs confs ≥ 6 AND the PoW-audited frontier ≥ h+5 (rl-wallet
`ledger/mod.rs` ~1255-1258). Since P4-G-F2 the audit runs in a pool that `synced` doesn't wait for, so one `sync`
right after mining can return before the last headers are audited, and how long that takes depends on machine load.
P4F-1's worker suspected a DKG gap; check both readings, don't assume either.

Start here: `e2e_regtest.rs` `scenario_2_mainnet` (~665-700) and `wait_tip_chainlocked` (the existing bounded
wait); the ledger finality rule (~1255); P4F-1's evidence, read-only: its card comment and
`/home/superinodez/src/raptor-lite/.worktrees/p4f-futures/RETRY-NOTES-p4f-futures.md`.

Owns: `crates/rl-cli/tests/e2e_regtest.rs` (scenario 2 and one new helper only), `.cards/P4F-T1.*`.

Decisions:
1. Confirm the cause first: at the failing assert, print the row's confirmations and the wallet's PoW frontier (a
   temporary debug line or `rl-cli` JSON). Frontier < h+5 → the reading above holds. Frontier ≥ h+5 and still not
   final → the cause is elsewhere: post what you found and block `needs_input` (no fix).
2. Fix in the test only: after the fifth block, a `wait_final(txid)` helper syncs in a bounded loop (up to 20
   syncs or 120 s, like `wait_tip_chainlocked`) until the row is "final"; before the fifth block, assert the row is
   not "final" (the 6-confirmation rule stays tested). The product rule doesn't change.
3. Evidence in the commit body: the gate's exact one-env sequence, `cargo test -p rl-cli -- --test-threads=1`,
   green twice, with the load average at the start of each run.

Check: the evidence above (LIVE); G0 rl-cli.

Limit: 3 attempts.

Done when: one commit `[P4F-T1] e2e_regtest: scenario 2 waits for the PoW frontier`, `Card: P4F-T1`, pushed.

---

## P4F-18 — PoW audit: the verified mark ratchets past the tip window

**Worker:** `worker-gpu1` · **Parent:** P4F-10-R · **Slug:** `p4f-audit-mark`.

Lane: closed
Effort: xhigh

P4F-T1 pinned it (measured, read its evidence first: its card comment and
`/home/superinodez/src/raptor-lite/.worktrees/p4f-final-wait/RETRY-NOTES-p4f-final-wait.md`). Once the stored chain
is more than the tip window (720, `params.rs` ~153) above the audit base, `pow_verified_through` never moves: driver.rs
step 3b (~821-870) requeues every stored header above the mark with fresh batch ids each pass, step 5's drain (~1056)
never waits in production, and step 7 (~1197) sets the mark to the lowest pending − 1. Settled items from earlier passes
no longer count, so each pass's fresh queue can't finish in its drain window. Measured at chain 872: 24 syncs, mark 0,
the row stays Confirmed. So in mainnet mode (no ChainLocks) nothing ever reaches Final on an aged chain. A fresh
regtest chain (≤ 720) hides it, which is why gates on a fresh harness pass. PLAN §5.5/§5.13 already require the mark
to advance; this restores it (no PLAN change).

Start here: `sync/driver.rs` steps 3b, 4b, 5 and 7 (lines above); the audit pool (`agent-cli where AuditPool`, the
`collect`/settle path); how `pow_verified_through` is stored and read by the ledger (rl-wallet `ledger/mod.rs` ~1250).

Owns: `crates/rl-spv/src/sync/driver.rs` (the audit steps only), the audit pool's file under `crates/rl-spv/src/pow/`
(not `drop_range`, which P4F-11 owns), their tests, `crates/rl-spv/tests/` (one new test), `.cards/P4F-18.*`.

Decisions:
1. The mark ratchets: audit results already settled (in the pool, or persisted per height) count in later passes and
   later runs, so repeated syncs and steady rounds carry `pow_verified_through` up to the tip-window base and on. It
   never passes an unfinished or failed audit; a late failure rolls back and bans as today (P4-G-F2's rules).
2. Headers this pass already gated synchronously (inside the tip window) are not queued for audit again.
3. One-shot sync timing doesn't change (mainnet-ro `sync` < 15 s). The mark may lag on a first run and catch up on
   later runs; say so in the commit body.
4. Tests: a scripted chain of tip window + 200 headers, where repeated passes advance the mark to the window base
   and a failing audit stops it and rolls back; live: a fresh regtest env mined past 720, then `rl-cli sync` twice,
   shows `pow_verified_through` past the window base and a 6-confirmation row Final in mainnet mode.
5. Evidence: mainnet-ro `sync` 3 runs, each < 15 s (read-only), with `pow_audited_through` in each run's output.

Check: unit tests; the live test twice (LIVE); `agent-cli test live_regtest`; G0 rl-spv.

Limit: 3 attempts.

Done when: one commit `[P4F-18] PoW audit: the verified mark ratchets past the tip window`, `Card: P4F-18`, pushed.

---

## P4F-19 — PoW audit: the mark only trusts window headers this run gated

**Worker:** `worker-gpu0` · **Parent:** P4F-18-R · **Slug:** `p4f-mark-window`.

Lane: closed
Effort: xhigh

Claude found this reading P4F-18 after its merge (main `f8945c66`). It is a code reading, not a repro yet: prove it
first. Step 7 of `sync/driver.rs` (~1318-1345) counts height `k` as verified when
`settled_passed.contains(&k) || (k >= window_lo && !live_now.contains(&k))`, with `window_lo = local + 1 − tip_window`.
But the synchronous gate (`classify`) and step 3b's requeue use the TARGET: a header is TipWindow only when
`height > ctx_tip − tip_window` (`window_hi`, ~891). The two agree once `local` reaches `ctx_tip`. Across runs they can
disagree when one run ends short of a high target and the next run's target is lower:

- Run A: target 2000; the deadline stops it at `local` 1200. Header 1100 is Audit class (≤ 1280) and unsettled; the
  process exits, so its pool is gone; the mark stays below 1100.
- Run B: target 1500. Step 3b requeues only up to `min(local, 1500 − 720)` = 780, so 1100 is not requeued. The download
  stores 1201..1500. Step 7: `window_lo` = 781 and 1100 is not live, so it counts as verified. Its PoW was never checked.

Honest peers don't shrink the target, so this needs a lying quorum in run A (≥ 2 /16s since P4F-10) that withdraws in
run B: the attacker the audit exists for. On mainnet (no ChainLocks) Final rests on this mark.

Start here: driver.rs step 3b (~866-905), step 5's collect (~1195-1250), step 7 (~1318-1350), `classify`;
`crates/rl-spv/tests/pow_mark_ratchet.rs` (P4F-18's scripted-chain harness).

Owns: `crates/rl-spv/src/sync/driver.rs` (steps 3b and 7, and `classify` only if needed),
`crates/rl-spv/tests/pow_mark_ratchet.rs`, `.cards/P4F-19.*`.

Decisions:
1. First a failing test in `pow_mark_ratchet.rs`: two runs over one store, each with a fresh pool (two processes).
   Run A has a high target and a deadline that stops it with Audit-class headers unsettled; run B has a lower target.
   Assert `pow_audited_through` stays below the first header that was never audited. If you can't make it fail, post
   on this card which assumption above is wrong, and commit the test alone as
   `[P4F-19] PoW audit: two-run target-drop test` (that is a valid finish).
2. The invariant: a height above the old mark counts only if its audit settled with a pass, or this run's gate checked
   it synchronously (downloaded during this run with `height > window_hi`). Suggested shape: step 3b requeues every
   stored height above the old mark that the pool doesn't hold, up to the stored tip from before the download (not
   `window_hi`); step 7's window clause becomes `k > tip_before_download && k > window_hi && !live`. If `classify`'s
   bound can move within a run, use the most conservative value. A persisted "gated through" record is fine instead
   if simpler; say which in the commit.
3. Keep P4F-18's gains: no re-audit of headers this run gated; the 4 s drain cap; rollback and ban on a failure. A run
   that starts with an unfinished gap may re-audit up to one tip window: measure it.
4. Evidence: mainnet-ro `sync` 3 runs, each < 15 s (read-only), with `pow_audited_through` in each run's output.

Check: the new test red before the fix and green after (both in the commit body); `pow_mark_ratchet`, `pow_policy`;
`agent-cli test live_regtest`; `e2e_regtest` once (the 6-confirmation row still reaches Final past 720); G0 rl-spv.
Commit WIP as you go: two P4F cards capped with all their work uncommitted.

Limit: 3 attempts.

Done when: one commit `[P4F-19] PoW audit: the mark only trusts window headers this run gated`, `Card: P4F-19`,
pushed (or the test-only commit from decision 1).

---

## P4F-6-F1 — fast restore: a server more than 2 blocks behind is a mismatch; the lag blocks get scanned

**Worker:** `worker-gpu0` · **Parent:** P4F-6-R (CHANGES REQUESTED) · dispatch `dir:` the `p4f-electrum` tree (branch
`swarm/p4f-electrum`, on top of P4F-6 and P4F-7).

Effort: xhigh

P4F-6-R found it. Read its two verdict comments on that board card first; its failing test is at
`~/.hermes/profiles/worker-gpu1/cache/scratch/p4f6r-f1-repro-fast_restore.rs`. Claude checked both points:

1. `electrum_tip_check` (`crates/rl-core/src/spv.rs` ~1754-1825): the "server behind us" arm accepts ANY lag whose tip
   hash is a stored header. Finding 013's decision is "a tip within 2 blocks of ours is accepted"; the doc also says
   "2+ behind = a disagreement", which contradicts it at lag 2.
2. A wider form of the same gap: even an accepted lag of 1-2 loses those blocks. `electrum_fast_restore` returns OUR
   tip as the resume point (~2019) and the caller (~1205-1222) clears `catchup_range`, so the blocks above the
   server's tip are never scanned: a payment in them is missed for good. The default 2-server config usually catches
   it through the cross-check; a single server, or two equally stale ones, don't.

Owns: `crates/rl-core/src/spv.rs` (`electrum_tip_check`, the fast-restore resume point and the caller's catch-up
handling only), `crates/rl-core/tests/fast_restore.rs`, `.cards/P4F-6-F1.*`.

Decisions:
1. A server ≤ 2 blocks behind is accepted; 3 or more is `TipMismatch` (P2P fallback). Make the doc say exactly that.
2. When the accepted server is behind, the resume point is the server's tip, and the blocks above it up to ours get
   the normal full-block catch-up (keep `catchup_range` for that span instead of clearing it). Equal or ahead:
   unchanged.
3. P4F-6-R's note (the cross-check against a lagging peer can force a P2P fallback): accept it; the end state is safe
   and the window is narrow. One sentence in `cross_check_completeness`'s doc says so. No code.
4. Tests in `fast_restore.rs`: the reviewer's repro (server at tip − 3 → fallback, nothing kept); server at tip − 2
   with a payment to a watched address in block tip − 1 → the wallet ends with that payment; server at tip − 1, no
   payment → kept, resume = the server's tip, no fallback.

Check: `cargo test -p rl-core --test fast_restore`; clippy; `tools/suites/mainnet-ro.sh --only fast_restore` once
(read-only; PASS, balance = the P2P reference); G0 rl-core. Commit WIP as you go.

Limit: 3 attempts.

Done when: one commit `[P4F-6-F1] fast restore: lag over 2 blocks is a mismatch; lag blocks are scanned`,
`Card: P4F-6-F1`, on `swarm/p4f-electrum`, pushed to local origin.

---

## P4F-20 — header sync: the PoW window keys off the lower quartile of peer tips

**Worker:** `worker-gpu0` · **Parent:** none (branch from main) · **Slug:** `p4f-tip-quartile`.

Lane: closed
Effort: xhigh

Claude found this timing mainnet syncs on 11-08 (19:13): one `sync_probe` run took 67 s where the runs around it took
12-15 s. Its stderr shows every 2000-header batch at `tip-window gate: ... ms=14376` (normally ~180 ms): all ~8.7k
headers went through the synchronous GhostRider gate instead of the last ~724. The cause is `net_tip` in
`crates/rl-spv/src/sync/driver.rs` (~504-512): the consensus height if tip agreement reached one, otherwise the
LOWEST announced tip (operator note 2026-10-29, "erring low only costs speed"). `TipAgreement::decide`
(`sync/tip_agreement.rs` ~110-175) reaches consensus only when we are already within 2 blocks of the peers, so every
catch-up sync takes the lowest tip. One peer that is far behind, or announces 0, makes `ctx_tip` collapse and every
downloaded header classifies TipWindow (`height > ctx_tip − 720`): +55 s from the newest checkpoint, minutes for a
wallet that was offline for weeks, and any single peer can force it.

**Michael's decision (11-08 19:3x): the lower quartile of the announced tips.** A quarter of the peers can lag without
slowing the sync; erring high (the real last 720 headers skipping the synchronous gate) still needs more than three
quarters of the connected peers to announce above the real tip.

Start here: driver.rs `net_tip` (~504-512), the module note (~58-62), its call (~820, `ctx_tip`) and `window_hi`
(~902); tip_agreement.rs `decide` (the `target` it returns); `crates/rl-spv/tests/sync_classification.rs` (its header
restates the old rule).

Owns: `crates/rl-spv/src/sync/driver.rs` (`net_tip`, its doc and the module note only),
`crates/rl-spv/tests/sync_classification.rs` (header comment and new cases), `.cards/P4F-20.*`. Nothing in
`tip_agreement.rs` changes.

Decisions:
1. Consensus path unchanged. Without consensus: sort the per-peer announced heights ascending and take index
   `(n − 1) / 4` (lower quartile, integer division; n ≤ 4 gives the lowest, as today), then
   `min(that, decision.target)` so `ctx_tip` never exceeds the run's quorum target. No tips: the fallback, unchanged.
   One entry per peer (not per distinct height).
2. Rewrite the two notes (driver.rs module note and `net_tip`'s doc, plus `sync_classification.rs`'s header) to the
   new rule, citing Michael's 11-08 decision; keep "erring low only costs speed; erring high lets the real last 720
   skip the synchronous gate".
3. Tests first (red on main where the rule changes): 17 tips, 16 at T and 1 at 0 → T; 4 laggards → T; 5 laggards →
   a laggard height; 12 at T + 1000 with 5 at T → T; 13 at T + 1000 with 4 at T → T + 1000 (the documented boundary);
   a case where the quartile exceeds `decision.target` → the target; consensus present → the consensus height. If
   `net_tip` is private, test it in driver.rs's own test module or expose a `pub(crate)` helper; don't widen the API.
4. P4F-19's invariant still holds: `ctx_tip` is fixed per run and `window_hi` follows it; step 7 counts only what this
   run gated or settled. Say in the commit body why nothing in steps 3b/7 needs to change.
5. Evidence: mainnet-ro `sync` 3 runs, each < 15 s, with the load average beside each (read-only).

Check: the new tests red before and green after (both in the commit body); `sync_classification`, `sync_segments`,
`pow_mark_ratchet`, `pow_policy`; `agent-cli test live_regtest` once; G0 rl-spv. Commit WIP as you go.

Limit: 3 attempts.

Done when: one commit `[P4F-20] header sync: the PoW window keys off the lower quartile of peer tips`,
`Card: P4F-20`, pushed to local origin.

---

## P4F-21 — restore: the watch window covers the restored chain counters

**Worker:** `worker-gpu1` · **Parent:** none (branch from main) · **Slug:** `p4f-gap-counter`.

Lane: gated
Effort: xhigh

P4F-4's e2e found this (11-08, scenario 6, live on regtest): a wallet restored from a Core dump with
`# external chain counter: 1005` swept its imported coin to HD index 1005 (the restored counter, send.rs sweep step 5);
the sweep mined, the wallet synced the tip twice, and the coin stayed Pending for good. The cause: `CoreRuntime` builds
`gap: GapPolicy::new()` every process (`crates/rl-core/src/wallet_runtime.rs` ~155) and nothing seeds it from the
wallet db, so the watch set (`spv.rs` ~3771, `rt.gap.window`) and `mark_paid` (~4286) cover only `0..50` until a payment
inside that range moves the window. PLAN §3.13 and §6.x say the dump's chain counters give the exact scan range; the
counters are persisted (`counter/0/external|internal`, wallet_runtime.rs ~779-790) and `next_external_index` /
`next_internal_index` (~873-915) honour them, so the wallet hands out receive and change addresses at 1005 and up that
it never watches. A Core keypool is 1000 keys, so most Core dumps carry counters near 1000. The same gap hits a plain
wallet across restarts: `receive` marks its index used in memory only (~512), so after a restart the window is back
to `0..50` and an address handed out past 49 is invisible until a payment below it extends the window.

Start here: wallet_runtime.rs ~140-165 (runtime construction), the function that sets `self.db` (~585-597), the
restore path that writes the counters (~770-790), `receive` (~489-512), `next_external_index` /
`next_internal_index`; rl-wallet `keys/gap.rs` (`mark_used`, `window`); rl-cli `tests/e2e_regtest.rs` scenario 6 (its
dump writes counters 1/1 with a comment explaining this bug).

Owns: `crates/rl-core/src/wallet_runtime.rs` (gap seeding only), `crates/rl-wallet/src/keys/gap.rs` (only for a small
helper if you need one), `crates/rl-core/src/spv.rs` (`mark_paid` only, and only under decision 4),
`crates/rl-cli/tests/e2e_regtest.rs` (scenario 6's counters and its comment), new rl-core tests, `.cards/P4F-21.*`.

Decisions:
1. Wherever the runtime gets a wallet db (open, create, restore), and right after restore writes the counters, seed
   the gap policy per chain from the persisted next index: `next_external_index(db)` / `next_internal_index(db)`;
   when it is > 0, `gap.mark_used(chain, next − 1)`. That is the rule `receive` already applies in memory ("an
   allocated address is a known address"), so the window becomes `0..max(50, next − 1 + 50)`. No schema change,
   nothing new persisted. A wallet with no counter and no address rows still watches `0..50`.
2. Tests first (red on main): a wallet with counters 1005/1004 in its settings, reopened in a fresh runtime, watches
   through index 1054 external and 1053 internal; a wallet that allocated 60 receive addresses, reopened, watches index
   59 + 50; `mark_paid` with index 1004's hash160 marks it used and stores its row.
3. e2e scenario 6 writes the capture's real counters (1005/1004) and drops the workaround comment; the swept coin at
   index 1005 reaches Confirmed in the wallet. Run it twice (LIVE).
4. Cost: time scenario 6's sync with counters 1005/1004 against 1/1 and put both in the commit body, with the bloom
   filter size at 2 % for the ~2,100 elements. If `mark_paid`'s per-payment re-derivation of the whole window is the
   cost, build the hash160 → (chain, index) lookup once per call (spv.rs `mark_paid` only); otherwise leave spv.rs alone.
5. PLAN is unchanged (§5.8: the elements are the gap window; §3.13: counters are the scan range). Say so in the
   commit body.

Check: the new tests red before and green after (both in the commit body); `E2E_ONLY=6 cargo test -p rl-cli --test
e2e_regtest` twice; `agent-cli test e2e_regtest`; G0 rl-core, rl-cli, and rl-wallet if gap.rs changed. Commit WIP as
you go.

Limit: 3 attempts.

Done when: one commit `[P4F-21] restore: the watch window covers the restored chain counters`, `Card: P4F-21`,
pushed to local origin.

---

## P4F-14-F1 — finish P4F-14: probe result, merge main, G0, squash

**Worker:** `worker-gpu1` · **Parent:** P4F-14 (3 attempts used, blocked) · dispatch `dir:` the `p4f-scan-split` tree
(branch `swarm/p4f-scan-split`, WIP `c19f8e87` on base `d1bb0ab6`).

Effort: medium

P4F-14's code is done. Its third attempt ran out of steps after the work was green: WIP `c19f8e87` holds all three
findings (022 canonical peer order, 023 audit pass with the stripped-proof catch, 024 bans drained at every batch
boundary) and the three card tests. Verified there: clippy `-D warnings`, lib 63/63, scan_core 16/16, bloom_policy
22/22, scan_hardening 9/9, `live_regtest` 9/9 twice. Read its last comments on t_36720a3c and
`RETRY-NOTES-p4f-scan-split.md`. Change no code unless a check below forces it, and say why in the commit body.

What is still open:
- The full scan probe started at 05:53 is still running (`mainnet-ro.sh --only watch`, scan_probe pid 3599759, output
  `/tmp/watch1.txt`, which ends with `EXIT=` when done). Don't start a second one.
- The branch predates P4F-20 (main `fe3bcf31`, header sync's lower-quartile tip). One of its 5 mainnet syncs took
  19.0 s, likely the old lowest-tip rule. Main has also moved by P4F-3 and P4F-16; none of them touch this card's
  files (Claude checked the file lists).
- The regtest harness is still up in this tree (`regtest-run/p4f-scan-split/run-1794221127`).

Owns: the files P4F-14 owns (`.cards/P4F-14.owns`), `.cards/P4F-14-F1.*`.

Decisions:
1. Wait for `/tmp/watch1.txt` to end (check every few minutes). Compare its wall time with main's 11-07 baseline
   (26.5 min at 1,467,968 blocks, so ≤ ~30.6 min at today's tip for +15 %). Put both in the commit body. If it's
   over, report the numbers on the card and still finish; don't tune.
2. `git fetch origin && git merge --no-edit origin/main`. Then on the merged tree: lib, scan_core, bloom_policy,
   scan_hardening, and mainnet-ro `sync` ×3, each < 15 s (read-only).
3. `cargo xtask regtest status`, then G0 `cargo xtask gate card --crate rl-spv --card P4F-14` on the merged tree
   (harness up; about 25 min), then `cargo xtask regtest down`.
4. Squash: delete `RETRY-NOTES-p4f-scan-split.md` and drop it from `.cards/P4F-14.owns`, `git add -A`,
   `git reset --soft origin/main`, one commit `[P4F-14] scan privacy: per-peer split, bans persisted, re-check
   batches` with trailers `Card: P4F-14` and `Finished-by: P4F-14-F1`. Its body: the three findings, the
   removed listed-but-undelivered ban (why), the flake fix, the tests, the probe and sync numbers, the privacy cost
   (the card asked for it). Push `swarm/p4f-scan-split` to local origin; check with `ls-remote`.

Check: decisions 1-4; nothing else.

Limit: 2 attempts.

Done when: the one P4F-14 commit is on `swarm/p4f-scan-split` at local origin, on top of current main, and G0 is green.

---

## P4F-17-F1 — mainnet-ro oracle: a txid-set selftest case, the real wallet path; no pyc in test-vectors

**Worker:** `worker-gpu0` · **Parent:** P4F-17-R (CHANGES REQUESTED) · dispatch `dir:` the `p4f-fixtures` tree (branch
`swarm/p4f-fixtures`, on top of P4F-17).

Effort: medium

P4F-17-R found three things; read its comments on that board card first (F1, F2, F3). Claude checked them:

1. F1: the selftest can't tell the txid-set oracle from the old count oracle. Case 8 fails under both, and with the
   two `FR_OK` lines put back to `[ "$FR_N" = "$FR_NREF" ] || FR_OK=0` all 12 cases still pass. The equal-count
   substitution is exactly finding 034's case.
2. F3: the per-utxo spent-state check reads `$FR_DIR/mainnet/wallets/main.sqlite` (mainnet-ro.sh ~1245), but the data
   dir layout is `main/wallets/main.sqlite` (`Chain::Mainnet.name()` is `main`; mainnet-spend.sh ~231 uses it). The
   stub writes the same wrong path, so the selftest passes and every live run prints "check skipped".
3. F2: the tools gate's Python syntax step (`python3 -m py_compile`, xtask/src/gate.rs ~194) writes gitignored
   `__pycache__/*.pyc` under `test-vectors/{block,electrum}/`; the next crate gate's vectors LOCK step
   (`vectors_files`, xtask/src/checks.rs ~778) walks the disk and fails with "on disk but not in LOCK". After the
   merge this hits every tree that runs the tools gate before a crate gate.

Owns: `tools/suites/mainnet-ro.sh` (the FR_DB path, the stub's path, a new selftest case), `xtask/src/gate.rs` (the
Python syntax step only), `xtask/src/checks.rs` (`vectors_files` only), `.cards/P4F-17-F1.*`.

Decisions:
1. F3: `FR_DB=$FR_DIR/main/wallets/main.sqlite`, and the stub writes `main/wallets` too.
2. F1: selftest case 13: history {SA, SB, SD} against reference {SA, SB, SC}, counts and balance equal → rc 1, and the
   output names SD as extra in the restore and SC as missing from it. Show it red under count gating (a scratch copy
   with the two `FR_OK` lines reverted, as the reviewer did) and green on the real script; both in the commit body.
3. F2: the syntax step checks without writing anything: compile each file in memory (`compile(src, path, "exec")` in
   one `python3 -I -c` call), not `py_compile`. `PYTHONDONTWRITEBYTECODE` doesn't stop `py_compile`, which writes the
   `.pyc` on purpose. Also make `vectors_files` skip `__pycache__` directories, so a stray cache can't fail the LOCK.
   The LOCK contents don't change.
4. Proof for F2: in the same tree, run the tools gate, then G0 rl-core, and show no `__pycache__` under `test-vectors/`
   and G0 rl-core green. If xtask has unit tests for `vectors_files`, add a `__pycache__` case.

Check: `tools/suites/mainnet-ro.sh --selftest` (13/13), `--dry-run`, one real `--only fast_restore` (read-only) where
the utxo spent-state check runs (its line printed, no "check skipped"); the F2 proof; G0 tools and rl-core. Commit WIP
as you go.

Limit: 3 attempts.

Done when: one commit `[P4F-17-F1] mainnet-ro: txid-set selftest case, real wallet path; no pyc in test-vectors`,
`Card: P4F-17-F1`, on `swarm/p4f-fixtures`, pushed to local origin.

---

## P4F-I0 — before G1: three small fixes on main

**Worker:** `worker-gpu1` · **Parent:** none (runs while P4F-15 builds on gpu0) · dispatch `dir:` the main tree
`/home/superinodez/src/raptor-lite` (branch `main`).

Effort: medium

These are the three small commits Claude queued on P4F-I's card (t_a6a4f5c3: the comments from 11-08 21:2x, 11-09
01:4x and 11-09 10:3x). Doing them now leaves P4F-I with G1 only. Read those three comments first; they're the spec.
Nobody else writes to the main tree until P4F-15-R merges, and that comes after you.

1. `tools/regtest/rl_env.py` `rpc()`: catch `urllib.error.HTTPError`, read and JSON-parse its body, and raise
   `RuntimeError('RPC %s failed: %s' % (method, error))` like the existing branch (the raw body if it isn't JSON).
   Commit `[P4F-I] harness: surface Core RPC error bodies`.
2. `crates/rl-spv/src/sync/tip_agreement.rs` `decide()`: `heights.len().checked_sub(1).and_then(|i|
   heights.get(i / 2)).copied()`, plus a unit test that an empty tip list gives `target == local` and no consensus.
   Nothing else in that file changes. Commit `[P4F-I] tip_agreement: no underflow on an empty tip list`.
3. `crates/rl-core/src/wallet_runtime.rs` tests module: `create_wallet_keeps_default_window` and
   `xpub_restore_keeps_default_window` (no counters → `0..50` on both chains, and again after a reopen). Tests only;
   they must pass on main as it stands. Commit `[P4F-I] wallet_runtime: guard tests for the default window`.

Owns: those three files (those items only). Stage each commit by path (`git add <file>`). Leave `docs/PROGRESS.md`
and `docs/progress/HISTORY.md` as you find them, and add no `.cards` files.

Check: rl_env.py compiles in memory (`python3 -I -c "compile(open(p).read(), p, 'exec')"`);
`cargo test -p rl-spv --lib tip_agreement`; `cargo test -p rl-core --lib -- --test-threads=1` (green, including the
two new tests); `cargo clippy -p rl-spv -p rl-core --all-targets -- -D warnings`. Don't start the regtest harness. Then
`git push origin main` and check with `git ls-remote origin main`. If the push is refused, post why and block
`dependency`.

Limit: 2 attempts.

Done when: the three `[P4F-I]` commits are on main at local origin. P4F-I's G1 covers them.

---

## Review cards

| Review | Covers | Focus |
|---|---|---|
| P4F-1-R | P4F-1, P4F-2 | Re-derive Core's rules yourself (`agent-cli core`: tx_verify.cpp future maturity; the spork 22 fee) and check the code matches; a date converts to a positive duration and past dates are refused; the unlock line never prints `lock_time` as a date; >1 year needs one override and >10 years both, at the exact boundaries (seconds and blocks); negative triggers refused; e2e_futures green twice. Closed lane: Claude reads your verdict before the merge. |
| P4F-3-R | P4F-3 | Rule 3 now matches Core's `combineUniqueIdPairs` on both sides; pass A can't underflow (try the boundary values); the change output is sized from its real script; e2e_assets green. |
| P4F-4-R | P4F-4 | An uncompressed WIF gives Core's address (check the vector yourself), signs and sweeps; compressed keys unchanged; the sweep skips asset/immature/frozen coins and warns; the e2e green twice. Closed lane: Claude reads your verdict before the merge. |
| P4F-5-R | P4F-5 | With Electrum off nothing connects (the test proves it); with it on, held assets resolve to `Verified` only through a merkle proof; asset send still refuses anything unverified; `asset resolve` works; `ROOT\|sub`; run the mainnet-ro section yourself. Closed lane: Claude reads your verdict before the merge. |
| P4F-8-R | P4F-8, P4F-9 | Every `start_core` caller passes the proxy; a dead proxy makes services fail, never go direct; body caps hold on chunked and Content-Length bodies; URL checks refuse the bad cases. |
| P4F-13-R | P4F-13 | Payments past the gap are seen in follow mode (rerun the test twice); the re-scan is bounded; a quiet round opens ≤ 1 connection per peer; mainnet-ro sync < 15 s three times yourself. |
| P4F-16-R | P4F-16 | The oracle comparison covers equal timestamps, futures, assets and labels; results identical; the timing evidence reproduces. |
| P4F-6-R | P4F-6, P4F-7 | The reply cap and deadline fire (tests); server 2 is tried on server-1 errors; same-block order by proven position; one burst; the second-server check falls back on a mismatch and only warns when unreachable; proofs unchanged; mainnet-ro fast_restore PASS yourself. |
| P4F-6-R2 | P4F-6, P4F-7, P4F-6-F1 | Rerun P4F-6-R's repro yourself (red on 6ac2781c, green now); lag 2 is accepted and its blocks are scanned (the tip − 2 payment test); lag 3 falls back; the first review's focus still holds (fast_restore tests, both G0s, mainnet-ro fast_restore PASS yourself). |
| P4F-10-R | P4F-10 | A lone over-announcing peer can't fail sync (rerun the stub and live tests); the quorum target; at-tip detection doesn't hide a real stall from a peer that serves more; mainnet-ro sync < 15 s three times yourself. |
| P4F-11-R | P4F-11 | No vote without headers; more chainwork is computed from validated headers; the ChainLock floor holds; the regtest reorg still works; orphaned audits are dropped. Closed lane: Claude reads your verdict before the merge. |
| P4F-12-R | P4F-12 | `grep -rn "Proxy::None" crates/rl-spv/src` leaves only test or no-proxy paths; with a proxy set nothing goes direct (rerun both tests); hostnames go to the proxy unresolved; mainnet-ro sync < 15 s without a proxy. |
| P4F-14-R | P4F-14 | Shares depend on peer identity, not order; bans survive errors; the re-check catches the withholding peer; privacy cost stated in the commit; scan time within +15 %. |
| P4F-15-R | P4F-15 | Behaviour identical (scan_core, scan_hardening, live_regtest green); the RSS and time numbers reproduce. |
| P4F-17-R | P4F-17 | The oracle compares txid sets; fixtures are real captures with their script and lock; the tests no longer build the merkle data themselves. |
| P4F-T1-R | P4F-T1 | The cause is shown, not assumed (the frontier at the assert); the wait is bounded and only after the fifth block; "not final before 6 confirmations" is still asserted; rerun the one-env sequence yourself once. |
| P4F-18-R | P4F-18 | Rerun the >720 test and the live repro yourself: the mark reaches the window base over repeated syncs; it never passes an unfinished or failed audit (try a failing item); rollback and ban unchanged; no duplicate audits inside the window; mainnet-ro sync < 15 s three times. Closed lane: Claude reads your verdict before the merge. |
| P4F-20-R | P4F-20 | Recompute the quartile index yourself for n = 1..17 and check the code matches `(n − 1) / 4` and the `min` with the target; a lone peer at 0 no longer collapses `ctx_tip` (rerun the tests); erring high needs > 3/4 of the peers (the boundary test); consensus path untouched; nothing in steps 3b/7 needs to change (check P4F-19's invariant against the code); mainnet-ro sync < 15 s three times. Closed lane: merge on CLEAN; Claude reads your verdict after the merge. |
| P4F-17-R2 | P4F-17, P4F-17-F1 | Rerun P4F-17-R's three repros yourself: count gating now fails the selftest (case 13); a live `--only fast_restore` runs the utxo spent-state check (no "check skipped"); tools gate then a crate gate in one tree stays green with no `__pycache__` under `test-vectors/`. The first review's focus still holds (real fixtures with script and LOCK, the three real-bytes tests, selftest, live fast_restore PASS); G0 tools, rl-core, rl-spv. Merge on CLEAN. |
| P4F-21-R | P4F-21 | Run the new tests red on main and green on the branch yourself; a reopened wallet with counters 1005/1004 watches through 1054/1053; a wallet with 60 allocated receive addresses still watches index 59 after a restart; a wallet with no counter and no rows still watches `0..50`; scenario 6 with the real counters green twice (the swept coin reaches Confirmed); the cost numbers reproduce; spv.rs touched only in `mark_paid`, if at all. |
| P4F-19-R | P4F-19 | Run the two-run test yourself on main (red) and on the branch (green), then a variant (target drops by 1; run B fully synced); the mark never passes a header with no settled audit, no gate this run and no checkpoint; rollback and ban unchanged; the P4F-18 live repro still reaches Final; mainnet-ro sync < 15 s three times. If the card finished test-only, check its reasoning against the code. Closed lane: merge on CLEAN; Claude reads your verdict after the merge. |

---

## P4F-I — integration: every fix on main, G1 green

**Worker:** `worker-gpu1` · **Parent:** every P4F review · dispatch `dir:` main tree.

Effort: medium

1. Confirm every `swarm/p4f-` branch is merged (`git branch --no-merged main | grep p4f-` is empty) and the main
   tree is clean.
2. `cargo xtask regtest down`, then G1 once (`cargo xtask gate workspace`, output in a log) with the harness free:
   green to the last step. Then `regtest down`.
3. Copy `/mnt/d/Qwen3.8-27B/raptor-lite/handoffs/p4f-staging/P4F.md` to `docs/cards/P4F.md`; add a PROGRESS entry;
   commit `P4F-I: integration`, push to local origin.
4. Any failure: post the last 30 lines and block `needs_input`.
