#![forbid(unsafe_code)]
//! Header store + checkpoints, DGW, PoW policy, SML/quorums, ChainLock/IS
//! verification, sporks, bloom scanning (PLAN §4.2).
//!
//! P2-A2 delivers the header-side persistence and chain state:
//!
//! - [`store`] — `headers.dat` (mmap'd 80-byte records, PLAN §4.6),
//!   `chain.sqlite` (schema v1 with forward-only migrations), the embedded
//!   mainnet checkpoint table (spec 15), and the [`store::Store`] facade;
//! - [`chain`] — chainwork math ([`chain::work`]) and [`chain::HeaderChain`]
//!   (linkage validation, most-work fork choice, ChainLock `pin` primitive).
//!
//! The whole chain directory is a disposable cache (PLAN §4.3): deleting it
//! must always be safe — re-sync rebuilds it from peers + checkpoints. No
//! `blocks` table exists by design (PLAN 467–468).

pub mod chain;
pub mod store;
