//! The [`ScanPeer`] abstraction the scanner core runs over (P3-A4-3).
//!
//! The scanner never touches sockets: it drives any implementation of
//! [`ScanPeer`]. The in-memory peers used by `tests/scan_core.rs` implement
//! the trait directly; P3-A4-4 wires the real rl-p2p TCP session behind it
//! ([`super::tcp::TcpScanPeer`]) and runs the live regtest acceptance
//! (`tests/scan_regtest.rs`).
//!
//! A peer is a BIP37 scan peer: it accepts a `filterload`, answers
//! `getdata` of `MSG_FILTERED_BLOCK` heights with `merkleblock` payloads,
//! answers `getdata` of txids with `tx` / `notfound`, and pushes `tx`
//! messages that its filter matched.

use rl_p2p::{Inv, IsLockPayload, MerkleBlock};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::RawTx;

use crate::bloom::BloomFilter;
use crate::scan::HeaderProvider;

/// Why a peer operation failed. Transport-agnostic: the real A4-4
/// adapter maps session errors into this.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PeerError {
    /// The peer could not perform the operation (connect, send, or the
    /// peer rejected the request).
    #[error("peer operation failed: {0}")]
    Failed(String),
    /// The session is dead (the worker is gone, or a send hit a closed
    /// channel). Expected during a scan — the peer marks itself dead and
    /// the scanner retires it (re-partitioning across the survivors)
    /// instead of aborting; a scan with fewer than
    /// [`crate::bloom::policy::MIN_SCAN_PEERS`] peers left stops with
    /// [`crate::scan::ScanError::TooFewPeersAfterDeath`].
    #[error("{0}")]
    Dead(String),
}

/// One message the scanner can receive from a scan peer. The variants
/// mirror the wire messages a BIP37 scan peer produces.
#[derive(Clone, Debug)]
pub enum ScanMessage {
    /// A `merkleblock` payload (BIP37) for one requested height.
    MerkleBlock(MerkleBlock),
    /// A full `tx` message (a filter match the peer delivers, or the
    /// answer to a txid re-request).
    Tx(RawTx),
    /// P6-X162: a full `tx` message whose id was computed ONCE on the
    /// bytes that arrived. The peer's frame payload is exactly the
    /// decoded transaction's bytes — the decoder consumed all of them
    /// (a trailing byte is a decode error) and every length prefix it
    /// read is canonical (`read_varint` rejects non-canonical compact
    /// sizes) — so re-encoding is byte-identical and `txid` equals
    /// `tx.txid()`. Carrying it spares the scan/live path from
    /// serialising and hashing the whole transaction again (a big
    /// smartnode-reward tx is ~6.4 KB hashed per call).
    TxWithId {
        /// The decoded transaction.
        tx: RawTx,
        /// `Hash256::of` of the frame's exact payload bytes.
        txid: rl_primitives::tx::Txid,
    },
    /// A `notfound` response naming a txid the peer will not deliver
    /// (pruned, or withheld).
    NotFound(Hash256),
    /// A batch of `inv` entries (PLAN §5.9): the reply to a `mempool`
    /// request, or a relay announcement (new txs, new locks). An inv is
    /// ONLY an announcement — the caller must `getdata` it and verify
    /// (a lock's signature, a PMT match) before believing any of it; any
    /// peer could fake an inv.
    Inv(Vec<Inv>),
    /// An InstantSend lock frame (`islock`/`isdlock`; spec 09). Core
    /// broadcasts EVERY lock under the `islock` command
    /// (net_processing.cpp:1679), so both wire forms arrive here — match
    /// on the payload variant, never on the command name.
    IsLock(IsLockPayload),
}

/// A BIP37 scan peer as seen by the scanner (PLAN §5.8 pipeline).
///
/// Implementations must deliver messages deterministically:
/// `next_message` returns the next message that is pending *right now*
/// (`None` = nothing pending at this instant; the driver decides when to
/// poll again).
pub trait ScanPeer {
    /// Install the peer's bloom filter (`filterload`). Called on connect,
    /// after every ban-triggered reload, and on every 500 scanned blocks
    /// (PLAN §5.8).
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError>;

    /// Request `MSG_FILTERED_BLOCK`s for these heights (`getdata`).
    /// Heights are a contiguous batch of at most [`super::scanner::BATCH_SIZE`]
    /// (500); the peer must answer each with one `merkleblock`.
    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError>;

    /// Request specific txids (`getdata` `MSG_TX`) — the re-request path
    /// for a matched txid that a peer never delivered (PLAN §5.8:
    /// "Txs listed in the PMT but not delivered are re-requested from
    /// another peer").
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError>;

    /// Add elements to the peer's current filter (`filteradd`). The
    /// scanner calls this when a delivered tx pays a watched hash160:
    /// the new outpoint (its 36 wire bytes) is added so the peer reports
    /// later spends of it (PLAN §5.8). Called on every non-banned peer.
    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError>;

    /// The next message pending from this peer, if any.
    fn next_message(&mut self) -> Option<ScanMessage>;

    /// The last session-error text this peer reported, if any (the real
    /// reason the session died: a misparsed payload, a reset, a read
    /// timeout). The scanner folds these into [`super::scanner::ScanError::Stalled`]
    /// so "all peers exhausted" names the cause instead of hiding it.
    ///
    /// In-memory peers have no session; they report `None`.
    fn failure_reason(&self) -> Option<String> {
        None
    }

    /// Whether this peer's session is dead and further requests to it
    /// would hard-fail (a dead socket's send errors out and aborts the
    /// scan). A scripted peer whose queue is merely drained is NOT dead:
    /// asking it for a re-requested tx is a harmless no-op whose miss is
    /// recorded when it stays dry (the two-strike withhold path).
    /// In-memory peers report `false`.
    fn dead(&self) -> bool {
        false
    }

    /// Whether this peer will ever send another message: its session is
    /// dead, or its scripted queue is drained. When `false`, a silent
    /// round from this peer is an in-flight network round-trip, not a
    /// stall (PLAN §5.3 measures peer stalls in seconds, not polls), so
    /// the scanner keeps polling instead of giving up on the first quiet
    /// round. Synchronous scripted peers default to `true`: their message
    /// queue is their whole future, so a silent round is terminal.
    fn exhausted(&self) -> bool {
        true
    }

    /// Tear down this peer's session WITHOUT banning it (PLAN §5.3):
    /// the scanner retires a peer that has not advanced a requested
    /// range for [`crate::bloom::policy::STALL_SECS`] seconds and disconnects
    /// it — slowness is not misbehaviour, but a connected session that
    /// will not confirm its share keeps the wallet's elements in the
    /// view of one observer. After this call [`Self::dead`] should
    /// report `true`, so the peer is retired into the survivors exactly
    /// like a naturally dead session. In-memory scripted peers have no
    /// session to tear down; the default is a no-op.
    fn disconnect(&mut self) {}
}

/// A scan peer that also answers the `mempool` command (PLAN §5.9).
///
/// The mempool watcher drives these after [`ScanPeer::load_filter`]:
/// request the peer's mempool, then `getdata` what it announces. The
/// extra surface is on a separate trait so scanner-only peers (and the
/// scripted in-memory peers of the scan-core tests) stay untouched.
pub trait MempoolPeer: ScanPeer {
    /// Send the empty `mempool` command; the peer replies with `inv`s of
    /// its unconfirmed txs, filtered by the installed bloom filter
    /// (net_processing.cpp MEMPOOL). Call only after `Self::load_filter`
    /// — Core disconnects non-NODE_BLOOM peers on the request and an
    /// unfiltered reply would be noise.
    fn request_mempool(&mut self) -> Result<(), PeerError>;

    /// Request data by typed invs (`getdata`). Unlike
    /// [`ScanPeer::request_txs`] (which hardcodes `MSG_TX`), the type is
    /// carried: the watcher uses this to fetch InstantSend locks
    /// (`MSG_ISDLOCK`, net_processing.cpp:1859).
    fn request_invs(&mut self, invs: &[Inv]) -> Result<(), PeerError>;

    /// Make blocks mined after this peer connected requestable: extend
    /// the peer's height index from `headers`. A peer that snapshots its
    /// store at connect ([`crate::scan::tcp::TcpScanPeer`]) cannot resolve a new height
    /// without this; the default is an error so a custom transport can't
    /// silently accept unresolvable requests (reconnect it instead).
    fn extend_heights(&mut self, headers: &dyn HeaderProvider) -> Result<(), PeerError> {
        let _ = headers;
        Err(PeerError::Failed(
            "peer does not support extending its height index".to_string(),
        ))
    }
}
