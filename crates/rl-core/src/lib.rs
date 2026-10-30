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

/// The `rl-primitives` types the [`api`] surface names (plus `Params`,
/// needed for `Address::display`), re-exported so consumers depend only
/// on `rl-core` (PLAN §4.3) — contract decision 2026-10-29 (card P2-B4-2).
///
/// Additive only: no new functions or types, no signature change.
pub use rl_primitives::address::Address;
pub use rl_primitives::block::BlockHash;
pub use rl_primitives::network::{Chain, Params};
pub use rl_primitives::tx::{AssetMeta, AssetTransfer, Txid};

/// v0 xpub read (the `rl-cli xpub` path): one additive free function outside
/// the frozen `Core` impl — it finds the wallet in `data_dir`, opens it
/// through B1's WAL-aware store (a corrupt store fails closed, P2-B4-R F1)
/// and returns the stored account xpub (`Ok(None)` for WIF-only wallets,
/// `Err` for a missing or unreadable store). v0 — superseded by the P3-B4
/// snapshot (contract change, card P2-B4-F; see ERRATA).
pub use crate::wallet_runtime::stored_account_xpub;
