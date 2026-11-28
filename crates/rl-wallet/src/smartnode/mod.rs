//! Smartnode helpers (spec `SMARTNODE-CORE-SPEC.md`, F5).
//!
//! - [`lock`] — the smartnode collateral lock (P6-X88, Tier 1 row T1-1):
//!   a coin of exactly the payable collateral is locked by default, so no
//!   send path selects it until the user unlocks that one coin.

pub mod lock;
