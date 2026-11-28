#![forbid(unsafe_code)]
//! Key layer of `rl-wallet` (PLAN §4.2, spec 13): BIP39 mnemonics,
//! BIP32/44 HD derivation, gap management, watch-only and imported keys.
//!
//! Modules:
//! - [`keys::mnemonic`] — BIP39 (12/24 words, CSPRNG generation, checksum
//!   validation, entropy↔words, seed with optional passphrase).
//! - [`keys::derivation`] — BIP32/44 keychain on
//!   `m/{44'}/{coin'}/{account'}/{chain}/{index}` with per-network coin
//!   types (mainnet 200', regtest 1') and per-account chain counters.
//! - [`keys::gap`] — gap-limit scan windows (default gap 50).
//! - [`keys::watch_only`] — xpub/tpub import → derived addresses, no keys.
//! - [`keys::imported`] — WIF ingest API for the imported pseudo-account.
//! - [`import`] — the import surface (P2-B3): `dumpwallet` parser,
//!   standalone WIF import, birthday computation. Labels / scan ranges /
//!   birthday ride in a result struct for B4-1 to persist.
//! - [`smartnode`] — the smartnode collateral lock (P6-X88).
//!
//! Storage is out of scope here (B4-1 owns persistence); this module is the
//! in-memory key layer that reads/writes it.

pub mod builder;
pub mod coinselect;
pub mod import;
pub mod keys;
pub mod ledger;
pub mod smartnode;
