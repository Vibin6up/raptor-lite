# Phase 1 report — 2026-10-28
Commits: `0a6ec2f5` (all six P1 branches merged to main by P1-I) · `4f899365` (gate wiring by this card) + three P1-G commits (fuzz-harness fixes / codec fixes / this report) · Tag: `phase-1` (points at this report commit) · Gate profile: P1 (`phase-1`)

## Result: GREEN

`cargo xtask gate phase --phase 1` → **exit 0** (run 7 of 7; full log `/home/superinodez/.hermes/profiles/worker-gpu1/cache/scratch/p1g_g2g.log`).
Profile P1 = G1 workspace gate + ADR-0004 present (PLAN §11) + fuzz-smoke 60 s × 3 targets.
`cargo +nightly fuzz` (cargo-fuzz 0.13.2) was available, so the fuzz smoke **ran** — no documented skip.
Fail closed: no suite was skipped; every in-scope step ran and passed in the final run.

| Suite | Result | Notes |
|---|---|---|
| fmt / clippy -D / doc -D | PASS | `cargo fmt --check`; clippy `--workspace --all-targets -- -D warnings`; `RUSTDOCFLAGS=-D warnings` |
| unit + property tests | 199 passed | 0 failed, 0 ignored across 38 binaries (incl. rl-primitives 110/110 with the n32bitVersion + non-canonical compact-size regression tests) |
| vectors (LOCK verified) | 69/69 PASS | `cargo xtask vectors check` — all 69 corpus files byte-match `test-vectors/LOCK.sha256` |
| regtest E2E | PASS | 5-node env (fresh after run 1's `regtest down`, reused since); CL block @170 chainlocked, fresh tx IS-locked in 0.5 s; env left running (gate design) |
| cargo deny / deps-check / unsafe-check | PASS | deny clean; 13 members vs 30 allowlist entries; FFI confined to `rl-ghostrider/src/ffi.rs` |
| ADR-0004 (bech32 HRP) | PASS | `docs/adr/ADR-0004.md` present, non-empty — closes P0 open item N1 (bech32 HRP ungrounded) |
| fuzz-smoke (60 s × 3) | PASS | `header`, `pmt` (rl-primitives), `p2p_frame` (rl-p2p): 60 s elapsed each, no crash |
| mainnet-ro / mainnet-spend / bench / upstream-watch | n/a | not in the P1 profile; fail-closed wiring already in `xtask/src/gate.rs` (phase 2) |

## Gate run history — why seven runs

The phase gate is fail-closed; four real defects surfaced across runs 3–6 and were fixed
on `main` (P1-I precedent: gate-level defects land in coordinator commits):

1. **Run 1 (`p1g_g2`) — RED at regtest E2E** (stale environment, not code). The e2e step reused a
   14-hour-old `rl_env.py _serve` env (pid 71974, run dir `run-1793140075`, chain @185): the fresh
   tx (lock time 91) was rejected `bad-txns-premature-spend-of-future` by every node, so no
   instantlock voted within the 120 s window. Code path: `cmd_e2e` in `tools/regtest/rl_env.py`
   skips `cmd_up`'s stale-env teardown whenever a live runner exists. Fixed with the supported
   `cargo xtask regtest down`; survivors verified (only the unrelated mainnet node pid 335457
   remained, left alone).
2. **Run 2 (`p1g_g2b`) — RED at fuzz-smoke**: all three targets crashed at fixed inputs — three
   **harness** bugs, none a library defect (details in *Fuzz findings*).
3. **Run 3 (`p1g_g2c`) — RED at fuzz-smoke (p2p_frame only)**: G1 fully green for the first time on
   the merged tree (incl. E2E on the clean room) and both rl-primitives targets survived 60 s, but
   the fuzzer found a **real codec defect** in `RawTx` — `tx_type` truncation (details below).
4. **Run 4 (`p1g_g2d`) — instant RED**: wrong invocation `cargo xtask gate phase-1` (unknown
   target). The P0 form is `cargo xtask gate phase --phase N`; every later run used it.
5. **Run 5 (`p1g_g2e`) — RED at fuzz-smoke (p2p_frame)**: a second **real codec defect** —
   `rl-primitives::tx::read_compact_size` accepted non-canonical widened forms (crash
   `52ca1ba1…`); fixed by rejecting them, mirroring `merkle::read_csize` (details below).
6. **Run 6 (`p1g_g2f`) — RED at fuzz-smoke (p2p_frame)**: the same lenient class in
   `rl-p2p::cs::read_compact_size` (crash `878e4c0f…`, a `getaddr` payload `0xFD 00 00`); fixed the
   same way, plus a regression test.
7. **Run 7 (`p1g_g2g`) — GREEN** end to end. All six crash artifacts from this phase replay clean.

## Fuzz findings (the smoke earns its keep)

Three fuzz-target harness bugs (fixed on `main`; the original crash artifacts replay clean afterwards):

- **`header.rs`** — asserted a non-zero `nTarget` for exponent windows up to 32 including 0–3.
  `arith_uint256::SetCompact` takes the right-shift branch for exponent < 4 where a small mantissa
  legitimately produces the all-zero target (exponent 0 always does). Invariant window narrowed to
  exponents **3..=32**.
- **`pmt.rs`** — `seed[1..].copy_from_slice(&(i as u32).to_le_bytes())`: an 8-byte destination slice
  filled from a 4-byte source → panic on every non-trivial input. Fixed to `seed[1..5]`.
- **`p2p_frame.rs`** — byte-identical round-trip assertion vs the `version` command's bool fields:
  Core decodes any non-zero byte as `true` (`ss >> bool`, real nodes send 0/1) and re-encodes
  canonical `0x01`, so a non-canonical input byte (e.g. `0x48`) normalizes by design. Documented
  exception for `version` only (`relay` / `smartnode_connection`); **every other command remains
  byte-exact with zero tolerance**.

Four real library defects (all found by the `p2p_frame` target across runs 3/5/6):

- **`RawTx.tx_type` truncated Core's `uint16_t` `nType` to 8 bits** (run 3, crash `5d173d4f…`).
  Spec 04: `int32 n32bitVersion = nVersion | (nType << 16)`; Core reads `nType = (uint16_t)((n32bitVersion >> 16) &
  0xffff)` (`src/primitives/transaction.h:284-285`). The Rust codec stored the upper half in a
  `u8`, silently dropping bit 24 and up: input `0x01640000` re-encoded as `0x00640000` — a
  non-canonical round trip that would diverge from Core's `txid` for any such payload. Fixed:
  `tx_type: u8 → u16` (`tx.rs` field + decode; `sighash.rs` vector-loader cast) plus a new
  byte-for-byte round-trip regression test
  `n32bit_version_16_bit_type_roundtrips_losslessly` over `0x01640000 / 0x01000003 / 0xFFFFFFFF /
  0x00FF0001`. Real transactions (types 0–10) are unaffected — the change widens, never narrows,
  what the codec accepts.
- **`rl-primitives::tx::read_compact_size` accepted non-canonical widened forms** (run 5, crash
  `52ca1ba1…`): a 3-byte `0xFD 00 00` count re-encodes as one byte, so a lenient read would change
  the payload length and break byte-exact round trips. Now rejects widened bodies below their form
  minimum (253 / 0x10000 / 0x100000000), mirroring `merkle::read_csize` and Core
  `ReadCompactSize` (which throws on the same inputs); regression test
  `compact_size_rejects_non_canonical_forms`.
- **`rl-p2p::cs::read_compact_size` — the same lenient class in the p2p layer's reader** (run 6,
  crash `878e4c0f…`: `getaddr` payload `0xFD 00 00`). Every known payload count in rl-p2p funnels
  through this one reader (`payload.rs::read_vec`); the identical strict rejection was applied,
  with a canonical-minimum regression test.

All four are decode-side width/strictness fixes: valid Core data is unaffected, because Core's
writers only emit canonical forms.

Crash artifacts (kept under each fuzz crate's `artifacts/`): p2p_frame `crash-ac964df7…` (version
bool normalization), `crash-5d173d4f…` (tx_type truncation), `crash-52ca1ba1…` (tx compact-size),
`crash-878e4c0f…` (p2p cs compact-size); header `crash-c742206e…`; pmt `crash-adc83b19…`. Standard
cargo-fuzz `.gitignore`s (`/corpus /artifacts /coverage`) added to both fuzz crates. Note: the main
gate's `clippy --workspace` does not cover the `crates/*/fuzz` sub-workspaces — a separate nightly
clippy pass was run (component installed for the toolchain); clean. Wiring this into the gate is a
P2 improvement, not a phase-1 defect.

## Merged cards (P1 wave)

| Card | Title | Branch tip → merge commit | Review |
|---|---|---|---|
| P1-A1 | Header + merkle + PMT | `7fdfda26` → `ef7ea12d` (fix round `b74129d2`; corpus-corruption repair `afdfec94`) | R → fix (P1-A1-F) → clean |
| P1-A2 | Special payloads: ProTx + CoinbaseV2 + SML | `a19b0b05` → `fc1ed5b5` (+ `c5cea40d`) | clean cycle |
| P1-A3 | RL-P2P codec | `d4236428` → `261021f6` (fix `4c4b1665`) | R: F1 — `Version` was the 9-field Bitcoin layout vs Core's 11-field `CNetMsgVersion` (missing `mnauthChallenge` uint256 + trailing optionals) → fix verified against Core source → R2 FINAL CLEAN |
| P1-B1 | TX core: txid + types 5–10 payloads | `04ea2e9f` → `7cd9f4ff` (fix `a3e8a52d` → `d1b2fff9`) | R: F1 — `asset_transfer.json` "source" slot named the transfer's own txid instead of the asset id → fix pair (vector + lock re-lock) → clean |
| P1-B2 | Script + address/WIF/URI (+ ADR-0004) | `d528e415` → `b949a932` (fix `59bfdb26` → `e6c148fb`) | clean cycle; produced ADR-0004 (bech32 HRP); P1-B2-F removed 11 stale checklist rows (counters 59→48) |
| P1-B3 | Legacy sighash + ECDSA | `b9a5bd62` → `d1021e68` | clean cycle |
| P1-I | Integrate → main | — → `0a6ec2f5` | all six branches verified in main (merged during review cycles); three integration-level G1 fixes in one commit: ecdsa `sighash::legacy_sighash` doc-link → `crate::` path; cargo-deny `wildcards=deny` — rl-p2p's rl-primitives path dep needed `version = "0.0.0"`; P1-B1-F reworded `tx/asset_transfer.json` without re-locking → `cargo xtask vectors lock` (exactly 1 line changed, 68 byte-identical) |
| P1-G | Phase gate (this card) | `4f899365` | gate wiring: created `tools/suites/fuzz-smoke.sh` (60 s × 3 targets; skip-if-no-nightly = exit 0 per PLAN §9.5) + ADR-0004 presence check in the phase-1 arm of `xtask/src/gate.rs`; the gate's own stub `reports/PHASE_1_REPORT.md` is replaced by this report |

## Vector coverage (69 locked files)

| Category | Files | Notes |
|---|---|---|
| tx | 12 (+README) | types 0–10 + `asset_transfer.json` (regtest capture, re-locked in P1-I) |
| isdlock | 11 (+README) | instantlock capture set |
| headers | 8 (+README) | checkpoints 0005145/0035000/0061900/0394273/1352257 + genesis/recent/recent_window |
| mnlistdiff | 6 (+README) | full + incremental with recomputed SML roots |
| sighash | 5 (+README) | type0 normal/multi-input + type7 future ×2 + `generate.py` |
| addresses | 3 (+README) | legacy/bech32/WIF/URI forms (ADR-0004 HRP) |
| assets | 3 (+README) | asset meta/mint captures |
| ghostrider | 3 (+README) | PoW vector set |
| dgw | 2 (+README) | difficulty adjustment |
| clsig | 1 (+README) | mainnet CLS signature |
| mainnet | 1 (+README) | watch-tx capture |
| sporks | 1 (+README) | spork vector |
| top-level | `.state.json` | corpus state ledger |

56 data files + 12 READMEs + 1 `.state.json` = 69, all byte-matched against `LOCK.sha256`
(69 entries). Corpus grew from 54 (phase 0) to 69.

## Checklist / `unimplemented!` state

`docs/spec/P1-CHECKLIST.md`: **zero P1-scoped rows remain** — the row-drop protocol emptied them.
18 `unimplemented!()` bodies survive, all P2-scoped by design: 1 in rl-primitives
(`check_pow`, P2-A3) + 17 in rl-core `api.rs` stubs — verified against the actual tree (count and
locations match the checklist). No silent drops.

## Open issues / residuals

- **GitHub push remains a human step**: main + tag `phase-1` pushed to the LOCAL origin
  (`/home/superinodez/git/raptor-lite.git`) only. Michael runs `git push github main --follow-tags`.
- **`phase-2` out of scope** (P2 cards pending dispatch).
- **18 P2-scoped `unimplemented!()` bodies** (above) — the expected residual surface, not defects.
- **Stale-regtest-env pitfall**: `cmd_e2e` reuses a live `_serve` runner without the stale-env
  teardown that `cmd_up` performs. Worked around here via `regtest down`; making `cmd_e2e` call the
  same staleness check is a P2 candidate (one-line fix in `tools/regtest/rl_env.py`).
- **Fuzz sub-workspace lint**: `crates/*/fuzz` are outside the main gate's clippy scope; covered
  manually this phase (clean). Consider a `fuzz-clippy` gate suite in phase 2.
- **p0-04 mainnet node (pid 335457) left running** (ports 18775/18776, tip ~1.46 M and advancing) —
  reuse target for phase-2 capture work, untouched by this gate.

## Screenshots (P5+)

(none)
