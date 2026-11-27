//! raptor-lite-cli: every feature scriptable, --json output (PLAN §4.2).
//!
//! Layering (PLAN §4.3): this crate depends only on `rl-core` (plus the
//! allowlisted `clap`/`serde_json`/`tokio`); the wallet itself is reached
//! exclusively through the frozen `rl_core::api` surface.
//!
//! Exit codes (documented in the `--help` epilogue):
//! - `0` ok
//! - `1` usage error (clap argument errors, missing input, invalid name, a
//!   new password the rule refuses, a backup target inside the data
//!   directory)
//! - `2` vault / wrong password / Two-Factor Authentication (2FA) code /
//!   closed sending window (at `restore-backup`, a wrong password and a
//!   backup damaged in its header look the same)
//! - `3` store error (I/O, no wallet, wallet or backup file already exists,
//!   runtime)
//! - `4` import parse error (restore/import source content or backup file
//!   is malformed, damaged, or from an early test build or a newer version)
//! - `5` sync timed out before reaching steady state

#![forbid(unsafe_code)]

mod cli;

pub use cli::run;
