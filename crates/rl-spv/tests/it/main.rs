//! One integration-test binary for rl-spv.
//!
//! Every `.rs` file directly under a crate's `tests/` is its own test binary, and
//! each links the whole dependency graph; folding the non-live files into the
//! single binary below cuts the link count and disk by about the file count.
//! The files left at the `tests/` root (chainlock_live, filteradd_live, full_block,
//! live_regtest, mempool_regtest, scan_regtest, sporks) stay separate because they
//! drive the live regtest harness — several bring the harness up and down as a
//! child process around their run, which must not happen inside a shared binary.
//!
//! Run this binary: `cargo test -p rl-spv --test it`.
//! Pick one test from a former standalone file by its name, e.g.
//! `cargo test -p rl-spv --test it bloom_policy`.
//!
//! P6-E1a (card: swarm/p6-tests-spv): move only — no test renamed, deleted,
//! skipped or left out of the run. Module scope keeps each former file's
//! helpers and its module-level temp-name counters apart.

mod bloom_policy;
mod bloom_vectors;
mod chain_forks;
mod chainlock;
mod checkpoint_validation;
mod commitment_decode;
mod dgw_vectors;
mod full_block_batch;
mod gen_checkpoints;
mod header_backfill;
mod header_prune;
mod isdlock;
mod isdlock_pool;
mod mempool_bad_lock;
mod mempool_forged;
mod mempool_rescan;
mod mempool_two_peers;
mod peer_limits;
mod peer_order;
mod peers_persist;
mod pow_mark_ratchet;
mod pow_policy;
mod scan_core;
mod scan_hardening;
mod sml_history;
mod sml_robust;
mod sml_sync;
mod sml_update;
mod sml_vectors;
mod store_roundtrip;
mod sync_classification;
mod sync_segments;
mod torn_tail;
mod warm_window;
