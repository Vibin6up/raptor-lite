//! One integration-test binary for rl-p2p (P6-E1d).
//!
//! Every `.rs` file directly under a crate's `tests/` is its own test binary,
//! and each links the whole dependency graph; folding the non-standalone files
//! into the single binary below cuts the link count and disk by about the
//! file count. The two files left at the `tests/` root stay separate because
//! they need what a shared binary must not have: `alloc_bounds` re-runs
//! itself as a child process (via `current_exe()`) to read the child's
//! `VmPeak`, which would re-run the whole `it` binary if it lived inside one,
//! and `wire_effect` drives the live regtest harness.
//!
//! Run this binary: `cargo test -p rl-p2p --test it -- --test-threads=1`.
//! Pick one test from a former standalone file by its name, e.g.
//! `cargo test -p rl-p2p --test it framing <filter>`.
//!
//! Move only — no test renamed, deleted, skipped or left out of the run.
//! Module scope keeps each former file's helpers and its module-level
//! counters apart.

mod filteradd;
mod framing;
mod headers;
mod merkleblock_vectors;
mod passthrough;
mod peers;
mod rate;
mod transport_cancel_safe;
mod vectors;
mod version;
mod wire_capture;
// `pub`: the former standalone binary exposed `corpus_hex` at its crate root,
// where a `pub` fn counts as reachable; inside a private module it would be
// dead code (clippy -D warnings). A `pub` module restores that reachability.
pub mod wire_vectors;
