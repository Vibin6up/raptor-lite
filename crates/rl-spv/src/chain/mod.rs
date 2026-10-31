//! In-memory chain state for `rl-spv` (PLAN §5.4): [`header_chain`] plus
//! the chain-work math in [`work`].

pub mod header_chain;
pub mod work;

pub use header_chain::{ChainError, HeaderChain};
pub use work::block_work;
