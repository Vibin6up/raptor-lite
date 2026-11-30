#![forbid(unsafe_code)]
//! Electrum 1.4 accelerator client (PLAN §5.11, §4.3).
//!
//! `rl-electrum` is the wallet's optional fast path: a newline-delimited
//! JSON-RPC client for one ElectrumX server, over plain TCP (the 50001
//! family), TLS (the 50002 family — no public CA is consulted; the leaf's
//! key is pinned per server, trust on first use, through a [`TlsPins`]
//! policy passed to [`ElectrumClient::connect_pinned`], P6-V31) or through
//! a SOCKS5 proxy (the target hostname is passed to the proxy, so DNS
//! resolves there — same rule as `rl-p2p`).
//!
//! **Layering (PLAN §4.3):** this crate depends on `rl-primitives` (hash
//! types, the scripthash definition) and later on `rl-spv` for the proof
//! layer; `rl-spv` cannot depend on it, so `rl-spv`'s own
//! `electrumx.rs` (used by `gen_checkpoints` and `scan_probe`) keeps a
//! small independent copy of the same helpers — they are copied here,
//! not moved.
//!
//! **Every result is verified before use (PLAN §5.11, A1-2):** a
//! transaction counts only after its `get_merkle` branch verifies against
//! a header we hold (`VerifiedEntry::prove`), or — for heights below the
//! header store's base — against the header-merkle root embedded with the
//! newest checkpoint (`CheckpointAnchor`, decision 2); a scripthash
//! status hash is an oracle input compared with the P2P scan. This crate
//! only transports and type-checks; it never trusts a reply's semantics.
//!
//! # Calls (protocol "1.4")
//!
//! * [`ElectrumClient::server_version`]
//! * [`ElectrumClient::scripthash_get_history`]
//! * [`ElectrumClient::scripthash_list_unspent`]
//! * [`ElectrumClient::scripthash_subscribe`] /
//!   [`ElectrumClient::scripthash_notification`] (status hash)
//! * [`ElectrumClient::tx_get_raw`]
//! * [`ElectrumClient::tx_get_merkle`]
//! * [`ElectrumClient::block_header_proof`]
//! * [`VerifiedEntry::prove`] / [`VerifiedHistory::prove_all`] — the
//!   verified facts (merkle + checkpoint-branch proof, A1-2)
//!
//! # Errors
//!
//! Failures are typed ([`ElectrumError`]): connect/timeout/disconnect
//! split out, JSON-RPC errors from the server land in
//! [`ElectrumError::Rpc`], and a malformed reply is
//! [`ElectrumError::Malformed`] — never a panic (AGENTS.md rule 5).

mod client;
mod endpoint;
mod error;
mod pin;
mod proof;
mod scripthash;
mod transport;

pub use client::{
    ElectrumClient, HeaderProof, HistoryEntry, MAX_HISTORY_PER_ADDRESS, MAX_HISTORY_PER_BURST,
    MerkleProof, PROOF_REPLY_CREDIT, PROTOCOL, ServerInfo, USER_AGENT, Utxo, decode_header_proof,
    decode_hex_string, decode_history_result, decode_listunspent, decode_merkle_result,
    decode_status, parse_version_result,
};
pub use endpoint::{Endpoint, ProxyAddr, TransportKind};
pub use error::ElectrumError;
pub use pin::{CertRefused, TlsPins, spki_fingerprint};
pub use proof::{
    CheckpointAnchor, HeldHeaders, Unproven, UnprovenKind, VerifiedEntry, VerifiedHistory,
    fold_branch, raw_tx_id, verify_checkpoint_header, verify_raw_tx_id, verify_tx_merkle,
};
pub use scripthash::scripthash_of_script;
pub use transport::{CONNECT_TIMEOUT, READ_TIMEOUT, UntrustedServerCert, cert_fingerprint};
