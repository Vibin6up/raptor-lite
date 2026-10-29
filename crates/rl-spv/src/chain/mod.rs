//! In-memory chain state for `rl-spv` (PLAN §5.4): [`header_chain`] plus
//! the chain-work math in [`work`] and hash byte-order normalization in
//! [`hashes`].

pub mod hashes;
pub mod header_chain;
pub mod work;

pub use hashes::wire_to_display;
pub use header_chain::{ChainError, HeaderChain};
pub use work::block_work;
