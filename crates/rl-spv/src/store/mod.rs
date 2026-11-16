//! Persistence for `rl-spv`: `headers.dat` + `chain.sqlite` (PLAN §4.3/§4.6).
//!
//! - [`error`]: typed [`StoreError`] (no panics on data from disk/network);
//! - [`migrations`]: forward-migration framework (v1);
//! - [`checkpoints`]: embedded mainnet checkpoint table + loader;
//! - [`headers_dat`]: the 80-byte header records (in-process buffer over a
//!   pre-grown file — see `docs/spec/ERRATA.md` for why this is not an mmap);
//! - [`store`]: the [`store::Store`] facade tying both files together.
//
// The facade intentionally shares its parent module's name (store/store.rs).
#![allow(clippy::module_inception)]

pub mod checkpoints;
pub mod error;
pub mod headers_dat;
pub mod migrations;
pub mod prune;
pub mod store;

pub use checkpoints::{Checkpoint, CheckpointTable, MAINNET};
pub use error::StoreError;
pub use error::{RECORD_SIZE, U256};
pub use headers_dat::HeadersDat;
pub use store::Store;
