//! Filtered-block scanner (P3-A4-3..A4-6; PLAN §5.8).
//!
//! P3-A4-3 delivers the scanner core with no sockets:
//!
//! - [`peer::ScanPeer`] — the abstract BIP37 scan peer (load a filter,
//!   request filtered blocks / txids, receive `merkleblock` / `tx` /
//!   `notfound`);
//! - [`headers::HeaderProvider`] — the verified header store the scanner
//!   validates against, with [`headers::MemoryHeaders`] for tests;
//! - [`scanner::Scanner`] — the hardened pipeline: 500-height batches,
//!   ≤4 batches in flight per peer, ≤4 peers, PMT verification against
//!   the stored headers (a bad proof bans the peer for 24 h and moves its
//!   ranges to the survivors under a fresh load), matched-txid
//!   re-requests from another peer, events to a [`scanner::ScanSink`],
//!   and resume-from-height via the constructor's `start`.
//!
//! A4-4..A4-6 continue in this module: real network peers, mempool/tx
//! handling, and the missing-tx defence (the 2,000-block cross-peer
//! re-scan of PLAN §5.8).

pub mod headers;
pub mod peer;
pub mod scanner;

pub use headers::{HeaderProvider, MemoryHeaders};
pub use peer::{PeerError, ScanMessage, ScanPeer};
pub use scanner::{
    BATCH_SIZE, BAN_DURATION_SECS, MAX_INFLIGHT_BATCHES, MAX_SCAN_PEERS, ScanError, ScanEvent,
    ScanSink, Scanner, VecSink,
};
