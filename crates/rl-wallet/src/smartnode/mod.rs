//! Smartnode helpers (spec `SMARTNODE-CORE-SPEC.md`, F5).
//!
//! - [`lock`] — the smartnode collateral lock (P6-X88, Tier 1 row T1-1):
//!   a coin of exactly the payable collateral is locked by default, so no
//!   send path selects it until the user unlocks that one coin.
//! - [`reward`] — the reward tagging of a coinbase output (P6-X111, spec
//!   §1.4-1.5), brought from the v1.1 branch unchanged.

pub mod lock;
pub mod reward;
