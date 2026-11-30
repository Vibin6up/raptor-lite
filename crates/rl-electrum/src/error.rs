//! Typed failures of the Electrum client (AGENTS.md rule 5: a malformed
//! reply is an error, never a panic).

use thiserror::Error;

use crate::proof::Unproven;

/// One failure mode of an [`crate::ElectrumClient`] operation.
#[derive(Debug, Error)]
pub enum ElectrumError {
    /// TCP (or SOCKS5) connect failed (refused, timeout, no route).
    #[error("connect to {host}:{port} failed: {reason}")]
    Connect {
        /// Host name used.
        host: String,
        /// Port used.
        port: u16,
        /// OS-level reason.
        reason: String,
    },
    /// The SOCKS5 exchange with the proxy failed (reject, auth, timeout).
    #[error("socks5 proxy error: {0}")]
    Socks(#[source] tokio_socks::Error),
    /// A TLS-layer failure: the handshake (surfaced by `tokio-rustls` as
    /// `std::io::Error`), setting up the untrusted-cert verifier
    /// (`rustls::Error`), or a pin policy refusing the server's key
    /// ([`crate::CertRefused`], P6-V31; read it back with
    /// [`crate::CertRefused::from_error`]). No public CA is consulted —
    /// see [`crate::UntrustedServerCert`]; integrity comes from proof
    /// (A1-2).
    #[error("tls error: {0}")]
    Tls(Box<dyn std::error::Error + Send + Sync>),
    /// The server stopped replying within the per-request read timeout
    /// (default [`crate::READ_TIMEOUT`]).
    #[error("electrum read timeout while waiting for a reply")]
    Timeout,
    /// The caller ended the burst itself (P6-X113: the app is closing
    /// while a long proof burst runs).
    #[error("the electrum exchange was stopped")]
    Stopped,
    /// The server closed the connection before answering.
    #[error("electrum server closed the connection")]
    Disconnected,
    /// A reply that is not valid JSON-RPC for what we sent (bad JSON, wrong
    /// id, missing result, a field with the wrong shape).
    #[error("malformed electrum response: {0}")]
    Malformed(String),
    /// A reply that failed verification against what we hold (PLAN §5.11,
    /// A1-2): the fact is dropped — it never becomes a wallet event.
    #[error("unproven electrum fact: {0}")]
    Unproven(#[from] Unproven),
    /// The server listed more history than the caps allow (finding 041,
    /// P6-V40a): over [`crate::MAX_HISTORY_PER_ADDRESS`] entries for one
    /// address, or over [`crate::MAX_HISTORY_PER_BURST`] across one burst.
    /// The server is refused (nothing it said is kept) and the fast
    /// restore falls back to the P2P scan, the trusted path.
    #[error("electrum history too large: over the {cap}-entry cap ({detail})")]
    HistoryTooLarge {
        /// The cap that was exceeded.
        cap: usize,
        /// What exceeded it (counts only, no secrets).
        detail: String,
    },
    /// The server returned a JSON-RPC error object.
    #[error("electrum rpc error (code {code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// I/O error on the socket.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
