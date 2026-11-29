//! One integration-test binary for rl-wallet (P6-E1d).
//!
//! Every `.rs` file directly under a crate's `tests/` is its own test binary,
//! and each links the whole dependency graph; folding the non-standalone files
//! into the single binary below cuts the link count and disk by about the
//! file count. The one file left at the `tests/` root (`secret_scan`) stays a
//! separate binary: the gate runs it by name (`cargo test -p rl-wallet
//! --test secret_scan`), it scans the whole repo against the checked-in
//! `secret_scan_allow.txt`, and it takes process-wide state that must not
//! share a binary with the ledger/builder suites.
//!
//! Run this binary: `cargo test -p rl-wallet --test it -- --test-threads=1`.
//! Pick one test from a former standalone file by its name, e.g.
//! `cargo test -p rl-wallet --test it coinselect <filter>`.
//!
//! Move only — no test renamed, deleted, skipped or left out of the run.
//! Module scope keeps each former file's helpers and its module-level
//! counters apart; `ledger_props`'s proptest regression file
//! (`ledger_props.proptest-regressions`) moved with it, since proptest
//! resolves it relative to the source file.

mod asset_build;
mod assets_held;
mod builder;
mod coinselect;
mod coinselect_edges;
mod coinselect_forced;
mod coinselect_locked_props;
mod consolidate;
mod dust;
mod fee_monotonic_props;
mod future_build;
mod future_spend;
mod future_vector;
mod import_vectors;
mod keys_vectors;
mod ledger_core;
mod ledger_fp;
mod ledger_own_broadcast;
mod ledger_props;
mod selectable_utxos;
mod verify_strict;
