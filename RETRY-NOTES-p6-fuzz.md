# RETRY-NOTES — P6-A1a (fuzz campaign, 10 min/target, three new targets)

## State (2026-11-16 ~13:56)
- All 7 targets ran 10 min (`-max_total_time=600`), built via `cargo +nightly fuzz build`,
  run as `${CARGO_TARGET_DIR}/x86_64-unknown-linux-gnu/release/<bin>` from each crate's fuzz dir.
- **Two crashers, ONE root cause** — `SmlEntry::decode` in `crates/rl-p2p/src/mn.rs:209`:
  `is_valid: d.u8()? == 1` accepts only 0x01 as true. Core `develop@458a069` `src/serialize.h:368-371`
  (`Unserialize(bool&)`: `char f = ser_readdata8(s); a = f;`) treats ANY nonzero byte as true
  (`CSimplifiedMNListEntry::isValid` is a bool, `simplifiedmns.h:33`). So isValid=0x26 (say) →
  Core: valid=true; raptor-lite: valid=false (semantic divergence), and re-encode writes 0x00 →
  breaks the byte-exact mnlistdiff round-trip the p2p_frame target asserts (its own invariant,
  written with the codec in P1-A3).
- Crashers (both reproduce deterministically; tmin'd — p2p_frame could not shrink below 702 B,
  mnlistdiff minimized 271→242 B):
  - `crates/rl-p2p/fuzz/regressions/p2p_frame/crash-0897fd11c5d5e93344fd173cf84f5eb18049925a` (702 B)
    — a frame with command `mnlistdiff` (name `mnlistdiff\0\0` normalizes to the known name) whose
    SmlEntry carries isValid=0xff. Panic: `p2p_frame.rs:58` "round-trip byte 682 differs: wire=00 input=ff".
  - `crates/rl-p2p/fuzz/regressions/mnlistdiff/minimized-isValid-nonzero.bin` (242 B)
    — raw mnlistdiff payload, one SmlEntry, isValid=0x26. Panic: `mnlistdiff.rs:25` "re-encode must be
    byte-identical".
- dumpwallet first run died at startup on an ASAN odr-violation (double sqlite3 static, vendored
  rusqlite) — tooling false positive; cargo-fuzz itself sets `ASAN_OPTIONS=detect_odr_violation=0`.
  Re-run with that env: clean 10 min (22,259,227 runs).
- New targets added: `tx`, `uri` (rl-primitives fuzz crate), `mnlistdiff` (rl-p2p fuzz crate).
  Corpora seeded from test vectors (gitignored, local only). `tools/suites/fuzz-smoke.sh` extended
  4→7 targets (it does NOT auto-discover; the card body assumed it would — reported).
- G0 rl-primitives + rl-p2p: PASS (pre-regression-dir; re-run after scratch-tree probe build, see below).

## If you retry
1. DO NOT re-implement anything; branch `swarm/p6-fuzz` has everything committed+pushed.
2. The card is BLOCKED needs_input — Claude writes the fix card for `mn.rs:209` (`== 1` → `!= 0`),
   which will also need an ERRATA/spec note and a vector for non-canonical isValid bytes.
3. Scratch probe tree at /home/superinodez/.hermes/profiles/worker-gpu0/cache/scratch/p6-fuzz-probe
   (detached at this branch; test file crates/rl-p2p/tests/mnlistdiff_probe.rs is TEMP — do not port).
   Because it built rl-p2p/rl-primitives in the SHARED $CARGO_TARGET_DIR: run
   `cargo clean -p rl-p2p -p rl-primitives` in THIS tree before any gate.
4. Then re-gate both crates, squash WIP if a fix lands here, delete this file before final commit.

## Campaign numbers (for the completion summary)
- header 26,416,656 runs / 601 s (43,954 exec/s, cov 193, 42 files/3.0 KB) clean
- pmt 2,034,654 / 601 s (3,385, cov 330, 51/142 B) clean
- tx 16,200,897 / 601 s (26,956, cov 808, 344/112 KB) clean
- uri 12,380,235 / 601 s (21,235, cov 228, 205/16 KB) clean
- p2p_frame crashed at ~1,710,650 runs (~132 s; cov 2874, 790/331 KB)
- mnlistdiff crashed at ~93,391 runs (~3 s; cov 998, 348/29 KB)
- dumpwallet 22,259,227 / 601 s (37,036, cov 221, 64/2.2 KB) clean
