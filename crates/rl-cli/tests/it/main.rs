//! One integration-test binary for rl-cli (P6-E1e): every non-live suite
//! lives here as a module, so the crate links one dependency graph instead
//! of one per file. The live-harness suites (e2e_assets, e2e_futures,
//! e2e_regtest, follow_regtest, socks5_p2p) stay separate binaries: they
//! bring up the regtest env themselves and the gate runs `e2e_regtest` by
//! name on a fresh harness.

mod cli;
mod consolidate;
mod fast_import;
mod secrets;
mod socks5_services;
mod startup_stderr;
mod twofa;
