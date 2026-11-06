# AGENTS.md — rules for every Raptor Lite worker

You are building Raptor Lite, a Rust light (SPV) wallet for the Raptoreum network.
Your card body tells you what to build, which files you own, and which spec files to read.
Do not read the whole repo. Do not read docs/PLAN.md unless your card says so.

## Hard rules
1. Edit only files matching your card's "Owns" globs (also in .cards/<ID>.owns). Need more? Comment and
   kanban_block with reason "needs-scope".
2. Never edit test-vectors/ unless your card is a vector card. Never delete, weaken, or #[ignore] a test
   to get green. Never add todo!()/unimplemented!() outside P0-06.
3. No new dependencies unless the card lists them; add them to deps-allowlist.toml in the same commit.
4. unsafe is forbidden except in crates/rl-ghostrider/src/ffi.rs.
5. Library code: no unwrap/expect/panic on data from network or disk; return typed errors (thiserror).
6. Do not use bitcoin::{Transaction, Block, Address, Network, ScriptBuf, …}. Raptoreum has its own types in
   rl-primitives. Allowed from the bitcoin crate: bip32, secp256k1, hashes, base58.
7. A `Hash256`/`Hash160` always holds Core's internal (wire) bytes; `Hash256::of` is the natural sha256d
   digest. Only `Display`/`FromStr`/`to_display_hex`/`from_display_hex` reverse. Never reverse a hash
   anywhere else. When unsure about byte order, find a vector.
8. Secrets (words, seeds, keys, passwords) never go to logs, errors, Debug output, or test snapshots.
9. Never run mainnet spend tests (they need RL_ALLOW_MAINNET_SPEND, which only the phase gate sets).
10. Work only in your worktree. Never commit to main, never push, never touch another worktree.
    Sole exception: a review card whose verdict is CLEAN merges its branch into main and pushes
    main to local origin, exactly as its body says.
11. If the spec and Raptoreum Core (develop@458a069) disagree, Core wins: implement Core's behaviour and add
    an entry to docs/spec/ERRATA.md in your commit.
12. Shared tracking docs (docs/spec/P1-CHECKLIST.md and later phase checklists, docs/spec/ERRATA.md):
    change only your own lines with a targeted edit (patch, or sed on the exact row). Never rewrite or
    regenerate the whole file. ERRATA is append-only. Before committing, `git diff` on these files must
    show only your rows and the counters they change.

## Loop
Run bin/agent-cli first; prefer it over reading files or guessing commands.

1. Read the card, then the spec files it names (docs/spec/*), then at most the source files it names.
2. Write or wire the vector tests first. Run them; watch them fail.
3. Implement until `cargo xtask gate card --crate <crate> --card <ID>` is green.
   Run `cargo clippy -p <crate> --all-targets -- -D warnings` after each file you finish; don't leave lint
   for the gate. Tests may use unwrap()/expect() (clippy.toml allows both in test code); library code
   follows rule 5.
4. Commit: "[<ID>] <crate>: <what>" + body + trailer "Card: <ID>".
5. kanban_complete with a 3-line summary and the last 20 lines of the gate output.

## Commands
- bin/agent-cli outline|show|where|api|vector|test|check|state|nodelog|card|core|slint     (`--help` on each; `agent-cli` on PATH)
- cargo xtask gate card --crate <crate> --card <ID>
- cargo test -p <crate> <filter>
- cargo xtask regtest up|status|mine N|fund ADDR AMT|down     (regtest node for E2E)
- cargo xtask vectors check

## Subagents (shared GPU — max 2 per card, one at a time, short prompts)
Good: spec cross-check of a diff; "write 5 tests that should fail"; recompute 3 expected values; triage one
failing test. Bad: "implement the module"; open-ended exploration.

## When stuck
After 3 failed attempts at the same error: write down what you tried in the card comment, commit WIP on
your branch, and kanban_block with reason "needs-split" or "needs-human".
