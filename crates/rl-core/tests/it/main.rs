//! One integration-test binary for rl-core.
//!
//! Every `.rs` file directly under a crate's `tests/` is its own test binary, and
//! each links the whole dependency graph; folding the non-live files into the
//! single binary below cuts the link count and disk by about the file count.
//! The files left at the `tests/` root (midseq_wallet, restart_regtest,
//! restore_regtest, send) stay separate because they drive the live regtest
//! harness — each brings it down and up as a child process around its run and
//! takes it down again on every exit, which must not happen inside a shared
//! binary.
//!
//! rl-core keeps one runtime in a process-wide slot: nine of these modules
//! start a `Core`, so under `--test-threads=1` each test drops its Core before
//! the next one starts, as it already did inside its own file.
//!
//! Run this binary: `cargo test -p rl-core --test it -- --test-threads=1`.
//! Pick one test from a former standalone file by its name, e.g.
//! `cargo test -p rl-core --test it driver <filter>`.
//!
//! P6-E1c (card: swarm/p6-tests-core): move only — no test renamed, deleted,
//! skipped or left out of the run. Module scope keeps each former file's
//! helpers and its module-level temp-name counters apart.

mod api_gui;
mod asset_create;
mod asset_issue_label;
mod asset_issue_restore;
mod asset_meta;
mod asset_mint;
mod collateral_lock;
mod core_guard;
mod driver;
mod dust;
mod events;
mod fast_restore;
mod fee_ceiling;
mod fetch_many_endpoints;
mod first_round;
mod fork_rescan_crash;
mod futures_outgoing;
mod futures_triggers;
mod header_prune_cover;
mod header_times;
mod hidden_catchup;
mod hidden_list;
mod live_scan;
mod mainnet_shape;
mod queries;
mod restore_coverage;
mod runtime;
mod scan_cancel;
mod scan_resume;
mod send_change;
mod send_change_reuse;
mod send_golden;
mod single_instance;
mod spv_startup;
mod wallet_status;
mod x108_firstscan;
mod x69_settle;
mod xpub_binding;
