#![forbid(unsafe_code)]
#![deny(missing_docs)]
//! Consensus primitives for the Raptoreum network (PLAN §4.2). No I/O.
//!
//! This crate is the shared contract both build lanes sit on (PLAN §4.3):
//! `rl-primitives` sits under everyone. Frozen in P0-06:
//!
//! - [`encoding`] — varint + `Encodable`/`Decodable` (implemented);
//! - [`hash`] — `Hash256` (reversed display), sha256d, hash160 (implemented);
//! - [`network`] — mainnet/regtest chain params per spec 01-networks (implemented);
//! - [`events`] — the values `rl-wallet` consumes from the SPV lane (implemented).
//!
//! The remaining modules ([`block`], [`merkle`], [`special`], [`tx`], [`script`],
//! [`address`], [`sighash`]) freeze the §3 type shapes (fields and signatures);
//! their behaviour bodies are `unimplemented!()` and tracked in
//! `docs/spec/P1-CHECKLIST.md` with the owning P1 card. After P0-06 these files
//! change only through a contract-change card (PLAN §4.7).
//!
//! Byte-order convention (AGENTS.md rule 7): a `Hash256`/`Hash160` holds
//! **Core's internal (wire) bytes** — `Hash256::of` is the natural sha256d
//! digest — and is **printed reversed** (the hex string Core RPC and the
//! genesis-hash tables use). Only `Display`/`FromStr`/`to_display_hex`/
//! `from_display_hex` reverse. See [`hash::Hash256`].
//!
//! `bitcoin`-crate types are banned here (AGENTS.md rule 6); from `bitcoin` only
//! `bip32`, `secp256k1`, `hashes`, `base58` may be used. The [`ecdsa`] module
//! takes a direct `secp256k1` dep (the same 0.29 family `bitcoin` re-exports)
//! for RFC 6979 sign/verify; all other hashing is implemented in-tree
//! (see [`hash`]).

pub mod address;
pub mod amount;
pub mod asset_tx;
pub mod block;
pub mod ecdsa;
pub mod encoding;
pub mod events;
pub mod hash;
pub mod merkle;
pub mod network;
pub mod script;
pub mod sighash;
pub mod special;
pub mod tx;

/// Re-exported error types shared by the encoding layer and every parse API.
pub use encoding::{Decodable, DecodeError, Encodable, EncodeError, Encoder};
/// Re-exported core hash types (see the byte-order convention above).
pub use hash::{Hash160, Hash256};
