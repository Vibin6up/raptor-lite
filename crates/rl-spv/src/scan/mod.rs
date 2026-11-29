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
//! P3-A4-4 delivers [`tcp::TcpScanPeer`] — the live-network `ScanPeer`
//! over rl-p2p's TCP transport (`filterload`, `getdata`, `filteradd`,
//! `merkleblock` / `tx` / `notfound`; NODE_BLOOM-only peers) — and
//! [`tcp::fetch_headers`], the header-chain fetch the scan runs against
//! a node first.
//!
//! P3-A4-5 delivers the scan hardening (PLAN §5.8): the missing-tx
//! defence — after a full scan, a second peer re-scans the last 2,000
//! blocks with a different filter partition, and a txid the main scan
//! never delivered warns ([`scanner::ScanEvent::Warning`]) and triggers
//! a re-scan on a third peer — plus mid-scan watch-set growth
//! ([`scanner::Scanner::extend_watch`]): new elements go out by
//! `filteradd` and the affected range is re-scanned as its own pass.
//! `A4-6` continues here: mempool/tx handling.

pub mod headers;
pub mod peer;
pub mod scanner;
pub(crate) mod speed;
pub mod tcp;

pub use headers::{HeaderProvider, MemoryHeaders};
pub use peer::{MempoolPeer, PeerError, ScanMessage, ScanPeer};
pub use scanner::{
    BAN_DURATION_SECS, BATCH_SIZE, DEFENSE_WINDOW, MAX_INFLIGHT_BATCHES, MAX_SCAN_PEERS, ScanError,
    ScanEvent, ScanSink, Scanner, VecSink,
};
pub use tcp::TcpScanPeer;
