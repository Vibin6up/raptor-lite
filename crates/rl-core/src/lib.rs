#![forbid(unsafe_code)]
//! `rl-core` — the API boundary for CLI/GUI (PLAN §4.2, frozen in P0-06).
//!
//! Owns the tokio runtime, wires `rl-spv` ↔ `rl-wallet`, and emits
//! [`api::Event`]s. The public surface is the §4.7 contract in
//! [`api`]; after P0-06 it changes only through a contract-change card
//! reviewed by both lanes.

pub mod api;
mod core;
mod wallet_runtime;
