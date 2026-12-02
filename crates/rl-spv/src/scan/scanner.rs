//! The hardened BIP37 scan pipeline (P3-A4-3; PLAN §5.8) — scanner core
//! over an abstract [`super::peer::ScanPeer`], no sockets yet.
//!
//! [`Scanner`] drives 2–4 scan peers across a verified header range
//! `[start ..= tip]`:
//!
//! - each peer carries its own share of the [`super::super::bloom::policy`]
//!   partition (decoys included) — no peer ever sees the full element set;
//! - batches of [`BATCH_SIZE`] (500) `MSG_FILTERED_BLOCK`s, at most
//!   [`MAX_INFLIGHT_BATCHES`] (4) batches in flight per peer, at most
//!   [`MAX_SCAN_PEERS`] (4) peers;
//! - every `merkleblock` is verified before its txs are accepted: the
//!   80-byte header must decode to the wallet's stored header at a height
//!   that peer was actually asked for, and its PMT
//!   (`rl_primitives::merkle::PartialMerkleTree::extract_matches`) must
//!   reproduce the stored `merkle_root` (P2-BO-3 vectors cover this path);
//! - a bad proof **bans the peer for 24 h** ([`BAN_DURATION_SECS`]) and the
//!   peer's ranges move to the survivors: everything not yet confirmed is
//!   re-requested from them under a **fresh load** (re-partitioned with a
//!   fresh random `nTweak`), so the banned peer's element share is covered
//!   again;
//! - a matched txid a peer never delivers (a live session has 3 s for it,
//!   P6-X120) is re-requested from another peer; if the second peer also
//!   withholds it, the tx is recorded in [`Scanner::withheld`];
//! - progress flows to a [`ScanSink`]: [`ScanEvent::Tx`],
//!   [`ScanEvent::Progress`] per fully-scanned height, then
//!   [`ScanEvent::Done`]; a new [`Scanner`] at a higher `start` resumes;
//! - a delivered tx that pays a watched hash160 mints a wallet outpoint:
//!   its 36 wire bytes are `filteradd`ed to the ONE peer whose current-load
//!   share holds the outpoint (the same HMAC split as the load — never to
//!   every live peer, P4-A2-3); if that peer is gone the element waits for
//!   the next reload. The outpoint is recorded. If pass 1 minted anything, a **second pass**
//!   then rescans from the lowest mint height to the tip with fresh
//!   filters (a new `nTweak`) holding the hash160s plus every minted
//!   outpoint, so spends of coins that arrived while their batches were
//!   already requested are still found (P3-A4-4C);
//! - the watch set may grow mid-scan (`Self::extend_watch`): new
//!   elements go out by `filteradd` to every live peer, and every
//!   height whose batch was requested before the growth is re-scanned
//!   as its own pass once the running one finishes (PLAN §5.8,
//!   P3-A4-5);
//! - after a full scan, the missing-tx defence (PLAN §5.8, P3-A4-5,
//!   P3-A4-12): every live peer re-scans the last [`DEFENSE_WINDOW`]
//!   (2,000) blocks under a fresh filter partition; a txid the main
//!   scan never delivered that touches watched material emits
//!   [`ScanEvent::Warning`] once and runs one more pass of the same
//!   kind (at most once per scan); then the audit re-check (P4F-14,
//!   finding 023): a random 10% of the main pass's batches is
//!   re-requested by every live peer under a re-salted split — a match
//!   the first answer's PMTs never listed (a stripped proof) that
//!   touches watched material warns, bans its holder (quorum-guarded)
//!   and gets its batch rescanned under the post-ban load. The passes
//!   chain — pass 1,
//!   pass 2, the growth rescans, the defence, the audit, the audit
//!   rescan — no [`ScanEvent::Progress`]
//!   height ever repeats or goes backwards, each tx is delivered once
//!   across all passes, and [`ScanEvent::Done`] fires once, after the
//!   last pass.
//!
//! Filters are reloaded on every ban-triggered reload and at every 500
//! scanned blocks (PLAN §5.8, via [`super::super::bloom::policy::reload_due`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
// Only the debug-build open-height check times itself (open_heights_now): a
// release build would warn about an unused import (P6-W32, seen in dist).
#[cfg(debug_assertions)]
use std::time::Instant;

use thiserror::Error;

use rl_p2p::peer::manager::BadData;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{DecodeError, Decoder, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::PartialMerkleTree as PrimPmt;
use rl_primitives::tx::{OutPoint, RawTx, Txid};
use rl_primitives::{Decodable, Encodable};

use crate::bloom::policy::{self, RandomSource, WatchSet, outpoint_bytes};

use super::headers::HeaderProvider;
use super::peer::{PeerError, ScanMessage, ScanPeer};

/// Heights requested in one `getdata` batch (PLAN §5.8).
pub const BATCH_SIZE: u64 = 500;
/// At most this many batches in flight per peer (PLAN §5.8).
pub const MAX_INFLIGHT_BATCHES: usize = 4;
/// At most this many scan peers (PLAN §5.8).
pub const MAX_SCAN_PEERS: usize = 4;
/// How long a bad-data peer is banned (PLAN §5.8; Core's 24 h misbehavior
/// ban).
pub const BAN_DURATION_SECS: u32 = 24 * 60 * 60;
/// The defence re-scan window (PLAN §5.8, P3-A4-12): after a full
/// scan, every live peer re-scans this many trailing blocks under a
/// fresh filter partition.
pub const DEFENSE_WINDOW: u64 = 2000;
/// P6-X120: how long a live session has for a txid it owes, from its
/// `merkleblock` or from being asked for it. An empty inbox only says that
/// the next frame is not here yet. (None in the unit tests: the sessions
/// they script run on a clock that stands still.)
const TX_GRACE_MS: u64 = if cfg!(test) { 0 } else { 3_000 };
/// P6-X120: the most one step adds to [`Scanner::polled_ms`].
const POLL_STEP_MS: u64 = 1_000;
/// Debug builds re-walk `mask` in the quiet branch to verify the
/// [`Scanner::open_heights`] counter ONLY while the pass is this small
/// (P6-F013, finding 013 item 1): the walk is exactly the O(heights)
/// cost being removed, so scripted suites (small passes) verify the
/// counter on every quiet round, while a full-scale pass (mainnet:
/// ~1.47 M heights) never pays it and `quiet_walks` stays zero.
pub const OPEN_WALK_MAX: usize = 1024;

// --------------------------------------------------------------------
// Scan stop flags (P5-A0-3 + P5-FX-004a): stop / cancel a scan in flight
// --------------------------------------------------------------------

// Two process-wide flags, one publisher at a time (one Core per process —
// the core slot is process-wide — and one driver per Core; the stale driver
// machinery (P5-A0-F2) keeps a restarted-away thread from republishing):
//
// SHUTDOWN_FLAG — the driver's shutdown flag (P5-A0-3). rl-core's
// `spv_startup_with_stop` publishes it before the sequence runs and clears
// it on every exit path; header sync (rl-spv's live side) reads it between
// rounds, and each scan session copies it into its [`ScanControl`] at start
// (P6-F017b — the scanner itself reads only its own control, never this).
// A stop is a SHUTDOWN: startup and pump stop for the session (Fable 004
// item a).
//
// PAUSE_FLAG — the driver's scan-pause token (P5-FX-004a, the owner's D5).
// `cancel_scan` sets it: the wallet stays and the driver keeps running, but
// every scan path (startup batch loop, pump round, appeared-wallet rescan)
// stops at the current batch boundary until `resume_scan` clears it. It is
// published around each scan window by rl-core (the startup sequence and
// `spv_pump`), and it is NOT the shutdown flag: a paused scan resumes, a
// shut-down one does not.
//
// Both are process-wide rather than thread-local (P5-FX-004a): the
// appeared-wallet scan runs on the driver's PUMP thread, a different
// thread from the startup sequence — a thread-local flag is invisible
// there, so the pump's appeared scan ran to completion in one shot while
// the user's cancel sat unobserved (Fable 004 item c).
//
// P6-F017b (finding 017 item 2): these statics are now ONLY the hand-over
// point between rl-core and the live layer. The scanner reads its own
// per-scanner [`ScanControl`] (the live layer builds one per session from
// the published tokens via [`published_control`]) and never the statics,
// so one test's stop or pause can no longer cancel another scan running in
// the same process (the 7 `Cancelled` failures when rl-spv's scan suites
// ran in parallel, and in the product a publisher clearing the flag on
// exit cleared it for everyone).
static SHUTDOWN_FLAG: Mutex<Option<Arc<AtomicBool>>> = const { Mutex::new(None) };
static PAUSE_FLAG: Mutex<Option<Arc<AtomicBool>>> = const { Mutex::new(None) };

/// Publish (or clear, with `None`) the driver's shutdown flag for the
/// duration of a scan window — see the flag note above.
pub fn set_stop_flag(flag: Option<Arc<AtomicBool>>) {
    *SHUTDOWN_FLAG.lock().unwrap_or_else(|e| e.into_inner()) = flag;
}

/// Whether a published stop flag is set (a stop was requested mid-sequence).
/// `false` when no flag is published. Since P6-F017b the scanner reads its
/// own [`ScanControl`]; this is checked between header rounds in the live
/// side (and by other driver-level paths) only.
pub fn stop_requested() -> bool {
    let flag = SHUTDOWN_FLAG.lock().unwrap_or_else(|e| e.into_inner());
    flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// Publish (or clear, with `None`) the driver's scan-pause token for the
/// duration of a scan window — rl-core publishes the driver's token around
/// each scan (the startup sequence and `spv_pump`) and clears it on every
/// exit path. See the `PAUSE_FLAG` note above.
pub fn set_scan_pause(flag: Option<Arc<AtomicBool>>) {
    *PAUSE_FLAG.lock().unwrap_or_else(|e| e.into_inner()) = flag;
}

/// Whether a published pause token is set (Fable 004 item a, the owner's
/// D5): every scan path stops at the next batch boundary — finished batches
/// keep their persisted resume point — and nothing scans until the token is
/// cleared (`resume_scan`) or the driver is stopped. All scan paths honour
/// it: the startup batch loop and the pump round check it at batch
/// boundaries; since P6-F017b the scanner checks its own [`ScanControl`]
/// (built from this token by the live layer) at its boundaries.
pub fn scan_paused() -> bool {
    let flag = PAUSE_FLAG.lock().unwrap_or_else(|e| e.into_inner());
    flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// P6-X107: a live peer that holds the main pass up, kept by the floor of
/// [`policy::MIN_SCAN_PEERS`] (see [`Scanner::held_peers`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldPeer {
    /// The peer's index in the scanner's list.
    pub peer: usize,
    /// Since when (the scanner's clock).
    pub since: u32,
    /// It owes and says nothing, so no batch will complete.
    pub silent: bool,
}

/// P6-X107: how long a peer needed for the heights it served: the time it
/// owed something. Not wall time: a fast peer waits for a slow one.
#[derive(Clone, Debug, Default)]
struct Pace {
    /// The milliseconds it owed something, up to `since`.
    owed_ms: u64,
    /// It owes something since then.
    since: Option<u64>,
    /// `owed_ms` when it confirmed every [`PACE_STEP`]th height, ascending,
    /// the last [`PACE_STEPS`] of them.
    ends: VecDeque<(u64, u64)>,
}

impl Pace {
    /// It owes something from `now` on, or nothing.
    fn owes(&mut self, owes: bool, now: u64) {
        self.owed_ms = self.owed_ms(now);
        self.since = owes.then_some(now);
    }

    /// The milliseconds it owed something by `now`.
    fn owed_ms(&self, now: u64) -> u64 {
        self.owed_ms + self.since.map_or(0, |t| now.saturating_sub(t))
    }

    /// The milliseconds it needed for the heights `from + 1 ..= to`.
    fn needed(&self, (from, to): (u64, u64)) -> Option<u64> {
        let at = |height: u64| {
            let i = self.ends.binary_search_by_key(&height, |(h, _)| *h).ok()?;
            Some(self.ends[i].1)
        };
        Some(at(to)? - at(from)?)
    }
}

/// See [`Pace`].
const PACE_STEP: u64 = 10;
const PACE_STEPS: usize = 64 * (BATCH_SIZE / PACE_STEP) as usize;

/// Blocks in 1,000 s, for `heights` served in `ms`.
fn pace_rate((from, to): (u64, u64), ms: u64) -> u64 {
    (to - from) * 1_000_000 / ms.max(1)
}

/// P6-X107: whether a peer in reserve that serves `reserve` blocks in 1,000 s
/// is worth more than one that serves `rate`: 1.5 times as fast.
pub(crate) fn outdone(rate: u64, reserve: u64) -> bool {
    reserve > 0 && reserve * 2 >= rate * 3
}

/// Per-scanner stop and pause control (P6-F017b, finding 017 item 2): the
/// scanner reads ONLY these two tokens at its batch boundaries — never the
/// process-wide statics above — so a stop or pause set on one scanner's
/// control can no longer cancel another scanner in the same process (the 7
/// `Cancelled` failures when rl-spv's scan suites ran in parallel). The
/// live layer builds one per session from the driver's published tokens
/// (via `published_control`); tests build their own — a [`Default`] control
/// never stops or pauses.
#[derive(Clone, Debug)]
pub struct ScanControl {
    /// The stop token: when set, the scanner ends at its next batch
    /// boundary with [`ScanError::Cancelled`] and does not resume.
    pub stop: Arc<AtomicBool>,
    /// The pause token: when set, the scanner ends at its next batch
    /// boundary with [`ScanError::Cancelled`] and resumes once it is
    /// cleared (a pause is not a shutdown).
    pub pause: Arc<AtomicBool>,
}

impl Default for ScanControl {
    /// A control whose tokens never trip: the scanner runs to completion.
    fn default() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            pause: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ScanControl {
    /// A stop was requested on this control (its stop token is set).
    #[inline]
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// A pause was requested on this control (its pause token is set).
    #[inline]
    pub fn paused(&self) -> bool {
        self.pause.load(Ordering::SeqCst)
    }
}

/// Snapshot the tokens rl-core has published for the current scan window
/// into a [`ScanControl`] — the hand-over point the live layer calls when
/// it starts a session (P6-F017b). A token not yet published becomes a
/// fresh never-set flag. The control holds ARC CLONES of the published
/// tokens, so a driver that sets them later (a cancel pressed mid-scan)
/// is still observed by the running session — same underlying atomics.
pub(crate) fn published_control() -> ScanControl {
    let stop = SHUTDOWN_FLAG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let pause = PAUSE_FLAG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    ScanControl { stop, pause }
}

/// P3-A4-11 repro trace: `eprintln!` gated on the `RL_SCAN_TRACE` env var.
macro_rules! tlog {
    ($($arg:tt)*) => {
        if std::env::var_os("RL_SCAN_TRACE").is_some() {
            eprintln!($($arg)*);
        }
    };
}

/// Scanner output, delivered to a [`ScanSink`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanEvent {
    /// A wallet-relevant transaction found at `height` (block `block_hash`).
    Tx {
        /// The full transaction.
        tx: RawTx,
        /// The height it was found in.
        height: u64,
        /// The stored block hash of that height (wire-order internal bytes).
        block_hash: Hash256,
        /// P6-X162: the tx's id, computed once on the wire bytes where
        /// they arrived (the peer's `TxWithId` message) — equals
        /// `tx.txid()` (the decoder consumes exactly those bytes and they
        /// are canonical), carried so matching, booking and the ledger
        /// write never re-hash the transaction.
        txid: Txid,
    },
    /// Every scan peer has confirmed `height` and all its matched txs were
    /// delivered (or recorded withheld).
    Progress {
        /// The fully-scanned height.
        height: u64,
    },
    /// A missing-tx defence disagreement (PLAN §5.8): a re-scanning peer
    /// matched a txid the main scan never delivered (emitted once per
    /// txid).
    Warning {
        /// Human-readable detail (peer, height, txid).
        message: String,
    },
    /// The whole range is scanned.
    Done,
}

/// Where [`Scanner`] events go.
pub trait ScanSink {
    /// Deliver one event.
    fn event(&mut self, ev: ScanEvent);
}

/// A [`ScanSink`] that collects events in memory (tests, small drivers).
#[derive(Clone, Debug, Default)]
pub struct VecSink(pub Vec<ScanEvent>);

impl ScanSink for VecSink {
    fn event(&mut self, ev: ScanEvent) {
        self.0.push(ev);
    }
}

/// Why the scanner refused to build, or must stop.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ScanError {
    /// Fewer than [`policy::MIN_SCAN_PEERS`] peers given.
    #[error("scan needs at least {min} peers, got {have}")]
    TooFewPeers {
        /// Peers given.
        have: usize,
        /// [`policy::MIN_SCAN_PEERS`].
        min: usize,
    },
    /// More than [`MAX_SCAN_PEERS`] peers given.
    #[error("scan supports at most {max} peers, got {have}")]
    TooManyPeers {
        /// Peers given.
        have: usize,
        /// [`MAX_SCAN_PEERS`].
        max: usize,
    },
    /// Nothing to scan: the watch set has no elements.
    #[error("the watch set is empty — nothing to scan")]
    EmptyWatchSet,
    /// No stored headers at or above `start`.
    #[error("no stored headers at or above height {start}")]
    NoHeaders {
        /// The requested start height.
        start: u64,
    },
    /// The header store is missing a height inside the scan range.
    #[error("header store missing height {height}")]
    MissingHeader {
        /// The missing height.
        height: u64,
    },
    /// Banning a bad peer left fewer than [`policy::MIN_SCAN_PEERS`] scan
    /// peers; the scan cannot continue safely and must reconnect first.
    #[error("banning peer {peer} leaves {have} scan peers (need {min})")]
    TooFewPeersAfterBan {
        /// The banned peer index.
        peer: usize,
        /// Survivors left.
        have: usize,
        /// [`policy::MIN_SCAN_PEERS`].
        min: usize,
    },
    /// A scan peer's session died (not misbehaviour — it is not banned)
    /// and fewer than [`policy::MIN_SCAN_PEERS`] live peers remain to
    /// carry the filter partition: one survivor would hold the wallet's
    /// whole element set, which the split exists to prevent. Progress is
    /// intact — the caller reconnects and resumes.
    #[error("peer {peer} died{reason}; {have} scan peers remain (need {min})")]
    TooFewPeersAfterDeath {
        /// The dead peer index.
        peer: usize,
        /// Live peers left.
        have: usize,
        /// [`policy::MIN_SCAN_PEERS`].
        min: usize,
        /// The dead peer's last session-error text, pre-formatted with
        /// surrounding parens (e.g. ` (read: peer closed connection)`)
        /// — names the cause; empty when the peer reported none.
        reason: String,
    },
    /// A peer operation failed (mapped from [`PeerError`]).
    #[error(transparent)]
    Peer(#[from] PeerError),
    /// Every poll round was silent while heights stay unconfirmed: no
    /// peer can deliver the remaining proofs (e.g. a withheld
    /// `merkleblock`) and there is no dead peer to retire into two or
    /// more live survivors. The driver should reconnect/re-pick peers.
    #[error("all peers exhausted with {unconfirmed} unconfirmed heights{reasons}")]
    Stalled {
        /// Heights still unconfirmed.
        unconfirmed: u64,
        /// Suffix naming each peer's last session-error text, or empty
        /// when no peer reported one — e.g. ` (0: payload: …; 1: read
        /// timeout)`. Keeps the real failure visible.
        reasons: String,
    },
    /// The stop flag was set at a batch boundary (P5-A0-3): a cancel,
    /// not a failure. Finished batches keep their confirmations — the
    /// scan mark advances only on finished batches — so the caller
    /// resumes from its last persisted boundary without losing
    /// progress.
    #[error("scan cancelled by the stop flag")]
    Cancelled,
}

/// One requested batch: a contiguous height chunk plus its stored-header
/// hash → height index (so an arriving `merkleblock` is matched to the
/// height it was requested for).
#[derive(Debug)]
struct Batch {
    /// Batch index within the scan (sequential from 0).
    idx: usize,
    /// Heights in this batch (ascending).
    heights: Vec<u64>,
    /// Stored header hash → height, for this batch's heights.
    by_hash: HashMap<Hash256, u64>,
}

/// A matched txid still owed to us: which height it belongs to, which peer
/// owes it delivery, and whether it was already re-requested once.
#[derive(Debug)]
struct Expectation {
    /// The height the txid was matched in.
    height: u64,
    /// That height's stored block hash (for [`ScanEvent::Tx`]).
    block_hash: Hash256,
    /// A full `tx` for it has been delivered.
    delivered: bool,
    /// The second peer it was re-requested from (one re-request; after
    /// that a miss lands in `withheld`).
    requeued: Option<usize>,
    /// It was given up ([`Scanner::mark_withheld`]): its height does not
    /// wait for it any more (P6-X120).
    withheld: bool,
}

/// P6-X120: why a peer will not deliver a txid it owes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    /// It said so (`notfound`).
    NotFound,
    /// Its session is gone, or its script is at its end.
    Gone,
    /// Its time ([`TX_GRACE_MS`]) ran out.
    Late,
}

/// One recorded filter load (P3-A4-8): what a share's filter was sized
/// for and what it actually is on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadTrace {
    /// The peer the filter was loaded onto (peer index).
    pub peer: usize,
    /// Element count the constructor was given — the share's padded
    /// element count (reals + decoys, ≥
    /// [`super::super::bloom::policy::MIN_SCAN_FILTER_ELEMENTS`]).
    pub elements: u32,
    /// REAL elements in this share (hash160s + outpoints, decoys excluded)
    /// — the per-peer privacy stat (P4-A2-4).
    pub real_elements: u32,
    /// Decoy elements in this share (padding only, never watch material) —
    /// the per-peer privacy stat (P4-A2-4).
    pub decoys: u32,
    /// The wire bytes ACTUALLY SENT for this filterload (P4-A2-4): the whole
    /// payload — compact-size-prefixed filter data plus `nHashFuncs`,
    /// `nTweak`, `nFlags` (`BloomFilter::to_bytes`), byte-identical to what
    /// `TcpScanPeer::load_filter` puts on the socket. Not just the raw
    /// filter bits.
    pub bytes: u32,
    /// Hash functions per element ([`BloomFilter::n_hash_funcs`](super::super::bloom::BloomFilter::n_hash_funcs)).
    pub n_hash_funcs: u32,
}

/// The hardened scan pipeline (P3-A4-3). See the module docs for the
/// behaviour contract.
///
/// `H` is the verified header store; `R` is the caller-supplied RNG the
/// privacy policy (fresh `nTweak`, decoys, re-partitions) draws from.
pub struct Scanner<H: HeaderProvider, R: RandomSource> {
    /// The verified header store (read-only for the scanner).
    headers: H,
    /// The scan peers (index == peer id).
    peers: Vec<Box<dyn ScanPeer>>,
    /// The wallet's watch set (re-partitioned on every load).
    watch: WatchSet,
    /// The per-wallet partition key (P4-A2-3): every element's share is
    /// HMAC-SHA256(this key, element) mod the peer count, so the split is
    /// stable across loads and runs; only the nTweak and decoys are random
    /// per load.
    partition_key: policy::PartitionKey,
    /// Policy randomness source (caller-supplied, seeded by the driver).
    rng: R,
    /// Unix-time source for ban expiry.
    clock: Box<dyn Fn() -> u32>,
    /// This scan's stop/pause control (P6-F017b): read at every batch
    /// boundary, never the process-wide statics — see [`ScanControl`].
    control: ScanControl,
    /// First height scanned (inclusive).
    start: u64,
    /// Last height scanned (inclusive) — the store tip at construction.
    tip: u64,
    /// Total batches in the range.
    nbatches: usize,
    /// Per peer: `Some((unix expiry, reason))` while banned.
    banned: Vec<Option<(u32, BadData)>>,
    /// Per peer: in-flight batches (front == oldest).
    inflight: Vec<VecDeque<std::sync::Arc<Batch>>>,
    /// Per peer: next batch index to request (one past the highest
    /// already requested for that peer).
    next_batch: Vec<usize>,
    /// Per peer: clock time (unix seconds) when it last advanced a
    /// height it owes — a verified merkleblock confirmation, or a
    /// tx/notfound settling one of its owed txids. PLAN §5.3 retires a
    /// peer that has not advanced for [`policy::STALL_SECS`] seconds
    /// (its range moves to the survivors, see [`Self::retire_stalled`]);
    /// the initial value is the construction time, so a peer that never
    /// answers stalls STALL_SECS seconds after its first request.
    /// P6-X107: the clock of a peer that owes nothing starts anew when
    /// it begins to owe ([`Self::note_owing`]). A fast peer confirms its
    /// window, then waits for a slow one; the time it waited is not a
    /// stall of its own, and judging it by that retired the fast peers
    /// the moment the next batch was requested.
    last_advance: Vec<u32>,
    /// Per peer: the clock time at which the peer first stood lagging
    /// the group — every other confirming peer had already confirmed
    /// [`policy::LAG_SHARE_PERCENT`] percent of the heights it still
    /// owes — or `None` while it is caught up (P6-A2o). A dribble
    /// confirmation does NOT clear the mark (that is the hole
    /// [`policy::STALL_SECS`] alone leaves open): it clears only when
    /// the peer catches back up (the share drops below the threshold)
    /// or the debt structure changes (a re-partition or a new pass
    /// rebuilds the counters and resets the marks, see
    /// [`Self::rebuild_counters`]). [`Self::retire_lagging`] retires a
    /// peer whose mark has stood for [`policy::LAG_SECS`] seconds.
    lagging_since: Vec<Option<u32>>,
    /// Per peer (P6-X107): how long it has kept the others waiting in the
    /// main pass, and since when that counts as holding the scan up — see
    /// [`Self::note_held`].
    waited_for: Vec<u32>,
    held_since: Vec<Option<u32>>,
    /// Per peer (P6-X107): silent for [`policy::STALL_SECS`] seconds while
    /// another live peer is not, and kept only by the floor of
    /// [`policy::MIN_SCAN_PEERS`]. Cleared when it advances.
    silent_since: Vec<Option<u32>>,
    /// Per peer (P6-X107): retired in the main pass for a stall or a lag,
    /// and whether it is far slower than the rest (see
    /// [`Self::far_slower`]; a stalled one is).
    slow_retired: Vec<Option<bool>>,
    /// P6-X167: how many seconds a peer may go without advancing before
    /// [`Self::retire_stalled`] retires it outside the defence and audit
    /// passes: [`policy::STALL_SECS`] unless the caller raised it for a
    /// stretch of heavy blocks ([`Self::set_stall_secs`]).
    stall_secs: u32,
    /// P6-X167: the height of each main-pass stall retirement not yet taken
    /// by the caller ([`Self::take_stalls`]), one entry per round that
    /// retired peers (so at most one per peer).
    stalls: Vec<u64>,
    /// Per peer (P6-X107): how fast it serves.
    pace: Vec<Pace>,
    /// [`Self::clock`] in milliseconds, where seconds are too coarse.
    ms_clock: Option<Box<dyn Fn() -> u64>>,
    /// What the fastest peer that the caller has in reserve serves (blocks
    /// in 1,000 s); 0: none (P6-X107, [`Self::set_reserve`]).
    reserve: u64,
    /// The clock second in which [`Self::retire_lagging`] last walked the
    /// open heights (P6-A2o-F1). The walk is O(heights in `mask`), and
    /// `mask` keeps every height of the pass, so a walk on every step made
    /// a full-history scan quadratic (mainnet: 210 -> 30 blocks/s by height
    /// 179,500). Lag marks count whole clock seconds and a retirement waits
    /// [`policy::LAG_SECS`], so one walk per second retires the same peers,
    /// at most one second later.
    lag_checked_at: Option<u32>,
    /// How many lag walks ran (see [`Self::lag_walks`]).
    lag_walks: u64,
    /// How many times the quiet branch's debug agreement check re-walked
    /// [`Self::mask`] to verify [`Self::open_heights`] (P6-F013, finding
    /// 013 item 1). Release builds never walk — the quiet branch reads
    /// the counter.
    quiet_walks: u64,
    /// Nanoseconds spent in those debug walks ([`Self::quiet_walk_ns`]).
    quiet_walk_ns: u64,
    /// Per height: the peers that must confirm it (bit per peer index)
    /// under the current load.
    mask: HashMap<u64, u8>,
    /// Per height: peers that confirmed it (bit per peer index).
    confirmed: HashMap<u64, u8>,
    /// Per peer: heights whose mask bit is set but its confirmation bit
    /// is not yet — the counter mirror of [`Self::owes_confirmation`]
    /// (P4F-15, finding 032): makes the per-step debt check O(1)
    /// instead of a walk over every `mask` entry. Debug builds
    /// re-derive it from the maps each call and assert agreement.
    owed: Vec<u64>,
    /// Per batch index: how many of its heights are fully confirmed
    /// under the current mask — the counter that makes
    /// [`Self::batch_complete`] O(1) (P4F-15, finding 032). Rebuilt
    /// from the maps whenever a peer death rewrites the mask bits.
    batch_done: Vec<u64>,
    /// Built batches shared across peers (P4F-15, finding 032): each
    /// batch is read and hashed ONCE, then `Arc`-shared — before, every
    /// peer's request rebuilt it (four times per batch on a 4-peer
    /// session). Entries are evicted at the lowest batch no peer will
    /// request again (the audit pass keeps its whole selection).
    batch_cache: HashMap<usize, std::sync::Arc<Batch>>,
    /// Matched txids we are owed: txid → expectation.
    expected: HashMap<Hash256, Expectation>,
    /// Per peer: txids it still owes delivery of, and the
    /// [`Self::polled_ms`] at which each became pending there (P6-X120).
    pending_from: HashMap<usize, Vec<(Hash256, u64)>>,
    /// P6-X120: for how long the scanner has been polled, in milliseconds.
    /// While its caller is busy (it books a batch) nothing is read from the
    /// peers, so that time is not theirs; nor is a clock that was set.
    polled_ms: u64,
    /// The clock ([`Self::now_ms`]) of the last step.
    polled_at: u64,
    /// Blocks each peer was asked for BEFORE the last re-partition and has
    /// not answered yet (P6-X107), with how often: those answers come first
    /// on the wire and were computed under the filter of that time, which
    /// did not hold the moved share, so they confirm nothing.
    stale_answers: Vec<HashMap<u64, u32>>,
    /// Peers retired or banned mid-pass (P6-X107): what still arrives from
    /// them is dropped ([`Self::reassign`] asked the others for it again).
    out: Vec<bool>,
    /// Txids delivered at least once (dedupes a second peer's copy).
    delivered: HashSet<Hash256>,
    /// Each delivered txid → the peer that FIRST delivered it (P4-A2-4):
    /// the probe attributes its false-positive census to the peer whose
    /// filter matched each one.
    delivered_by: HashMap<Hash256, usize>,
    /// Matched txids no peer delivered even on re-request
    /// (`txid, height`) — input for the missing-tx defence (later card).
    withheld: Vec<(Hash256, u64)>,
    /// Unsolicited relayed `tx`s dropped (no verified PMT match) —
    /// counted for the scan report, never delivered.
    unsolicited_tx: u64,
    /// Per height: matched txids still undelivered/unwithheld.
    remaining: HashMap<u64, usize>,
    /// Heights whose [`ScanEvent::Progress`] was emitted.
    progress: BTreeSet<u64>,
    /// Heights scanned since the last filter load (reload counter).
    blocks_since_load: u64,
    /// Number of `filterload` passes (reload *events* — the spec's
    /// "reloaded every 500 blocks scanned" is global, so a ban or death
    /// re-partition across a peer subset still counts one event). The
    /// initial load in [`Self::new`] counts as one; probe reports surface
    /// `filter_loads - 1` as the `bloom.reloads` figure.
    filter_loads: u64,
    /// Whether the whole range is scanned.
    done: bool,
    /// Which pass is in flight: `0` = pass 1 (hash160s only), `1` = the
    /// minted-outpoint rescan of [`Self::mint_height`]..=`tip`, `2` = a
    /// growth rescan (PLAN §5.8), `3` = the missing-tx defence.
    phase: u8,
    /// Lowest height at which a delivered tx minted a wallet outpoint —
    /// the pass-2 start; `None` until pass 1 finishes with mints.
    mint_height: Option<u64>,
    /// Outpoints minted by delivered txs so far; they join the watch set
    /// before the pass-2 filter load so
    /// [`super::super::bloom::policy::load`] sizes and partitions them
    /// like any other element.
    minted: Vec<OutPoint>,
    /// P6-X64a: set copies of the watch's element lists and of
    /// [`Self::minted`] for the per-tx membership checks (`handle_tx`'s
    /// touches/audit walk and the mint check, `extend_watch`). The
    /// `Vec`s keep the order callers rely on (filteradd order, the
    /// pass-2 load); the sets exist only so `contains` is O(1) instead
    /// of an O(n) walk on the hot path (X64-DIAG HashSets).
    watch_outpoints_set: HashSet<OutPoint>,
    watch_hash160s_set: HashSet<Hash160>,
    /// P6-X157: the watch's pubkeys as a set (`extend_watch` membership,
    /// and `handle_tx`'s scriptSig check for a spend matched by its key).
    watch_pubkeys_set: HashSet<Vec<u8>>,
    minted_set: HashSet<OutPoint>,
    /// P6-X157-f1: the highest height any pass has requested (0 before the
    /// first request): every block this scanner has delivered, or may still
    /// deliver from what is in flight, is at or below it.
    reach: u64,
    /// Heights fully confirmed under the CURRENT pass's loads. Reset when
    /// any later pass begins; [`Self::progress`] stays global so no
    /// height is reported twice and progress never goes backwards.
    pass_done: BTreeSet<u64>,
    /// How many heights in [`Self::mask`] are not yet in
    /// [`Self::pass_done`] — the open set the quiet branch of
    /// [`Self::step`] reads (P6-F013, finding 013 item 1). The quiet
    /// branch used to RECOMPUTE this by walking `mask` — every height of
    /// the pass, O(heights) with a `BTreeSet` probe per entry — on every
    /// quiet round; with the 10 ms poll that kept one core busy for the
    /// whole pass (91-100% `spv-startup` on the full-history run). Now it
    /// is O(1): [`Self::request_batch`] adds 1 when a height first enters
    /// `mask`, [`Self::complete_if_done`] subtracts 1 when a height
    /// enters `pass_done`, and [`Self::rebuild_counters`] re-derives it
    /// at pass boundaries and after a peer-death re-partition (the only
    /// other paths that mutate those two structures).
    open_heights: u64,
    /// The open heights themselves — in [`Self::mask`], not yet in
    /// [`Self::pass_done`] — maintained at the same three places as the
    /// [`Self::open_heights`] counter (P6-X33). The once-per-second lag
    /// check ([`Self::retire_lagging`]) walks THIS set, which holds only
    /// the batches in flight, instead of `mask`, which keeps every height
    /// of the pass: on a full-history mainnet scan the `mask` walk (with a
    /// `pass_done` probe per entry) grew to about a second by height
    /// ~1.41 M, so every step paid one walk and the scan crawled at about
    /// 1 block/s.
    open: HashSet<u64>,
    /// The most heights one lag walk visited (see [`Self::lag_walk_max`]).
    lag_walk_max: u64,
    /// The session's shared bounded inbound channel (P6-F013, finding
    /// 013 item 2): built with [`super::tcp::session_inbound`] (a
    /// [`super::tcp::BoundedInbox`]), handed in via
    /// [`Self::attach_inbound`]. While attached, [`Self::step`] drains
    /// it before each round and the quiet branch BLOCKS on it for one
    /// beat instead of sleeping. `None` for scripted peers (in-memory
    /// [`ScanPeer`]s have no channel): the quiet branch keeps the 10 ms
    /// sleep.
    inbound: Option<Arc<super::tcp::BoundedInbox>>,
    /// Per-peer staging for messages drained from [`Self::inbound`]:
    /// each peer's payloads keep arrival order, ONE is consumed per peer
    /// per round (the fairness rule), the rest carry over to the next
    /// round. Sized like `peers` in [`Self::new`].
    inbound_stage: Vec<VecDeque<ScanMessage>>,

    /// The scan's original start — growth rescans never extend below
    /// it (PLAN §5.8).
    base_start: u64,
    /// The end of the current pass (main scan: `tip`; pass 2: the mint
    /// height range's end; growth rescans: the affected range's end;
    /// defence: `tip`). `start..=pass_end` is the pass's height domain.
    pass_end: u64,
    /// The highest height whose batch was requested so far (all passes):
    /// the end of the growth rescan's affected range — a requested PMT
    /// was computed under the filter of its time.
    max_requested: u64,
    /// The growth rescan to run after the current pass finishes: the
    /// `[lo, hi]` range requested before a mid-scan watch-set growth.
    grow_pending: Option<(u64, u64)>,
    /// The missing-tx defence's first pass started (at most once per
    /// scan, even when skipped — the scan is done and there is no
    /// later pass to retry it from; the disagreement's extra pass is a
    /// different branch and does not re-enter this one).
    defense_done: bool,
    /// Per peer: `filteradd`s sent since that peer's most recent
    /// [`Self::reload`] — a small wallet adds only a few before the next
    /// reload; each nudges the filter's realized rate slightly higher (more
    /// cover), never lower (P3-A4-8).
    filteradds_since_load: Vec<u64>,
    /// Every filter load recorded in order: one entry per peer per
    /// reload. Probes and tests read this to verify a filter's size
    /// against its false-positive budget (P3-A4-8).
    load_traces: Vec<LoadTrace>,
    /// The peer indices the most recent [`Self::reload`] partitioned
    /// across — the share positions of a minted outpoint's `filteradd`
    /// target resolve against THIS list (P4-A2-3: the element goes to the
    /// one peer whose current-load share holds it).
    last_load_peers: Vec<usize>,
    /// The missing-tx defence's re-scanning peers (PLAN §5.8, P3-A4-5,
    /// P3-A4-12) — every live peer when the pass began: under the
    /// defence's fresh disjoint partition each element sits in exactly
    /// one of their shares, so a window in which ALL of them re-request
    /// is what makes a lost delivery recoverable.
    defence_peers: Vec<usize>,
    /// A defence disagreement was recorded (a re-scanning peer matched
    /// a txid the main scan never delivered that touches watched
    /// material) while a defence pass is still draining; when that pass
    /// ends, one more pass of the same kind (fresh partition, all live
    /// peers) runs. Set in `handle_tx`, consumed in
    /// `maybe_begin_next_pass` — the extra pass never starts from
    /// inside `handle_tx`: `begin_rescan` would clear the expectation
    /// and confirmation state that call is still using.
    third_pending: bool,
    /// The disagreement's extra pass already started — at most one per
    /// scan; a further disagreement during it schedules nothing.
    third_used: bool,
    /// Txids the defence already warned about (once per txid).
    warned: HashSet<Hash256>,
    /// Txids a defence peer's PMT listed that the main scan never
    /// delivered. Whether each is a real disagreement is decided when
    /// its full tx arrives (P3-A4-10) — until then it is only a debt.
    defence_owed: HashSet<Hash256>,
    /// Defence matches that turned out to be bloom false positives
    /// (touch no watched material): counted, never warned (P3-A4-10).
    defence_fp: u64,
    // ── The audit re-check (P4F-14, finding 023, option 2) ──
    /// The audit pass started (at most once per scan — it runs after
    /// the whole pass chain above is done: main, second, growth,
    /// defence, third).
    audit_started: bool,
    /// The audit pass drained (it reached `done`) — its verdicts are
    /// applied once, on the next `maybe_begin_next_pass` round, whatever
    /// pass the loop takes after that (a growth rescan queued during the
    /// audit would otherwise change `phase` first and strand them).
    audit_drained: bool,
    /// The audit pass's re-salt: derived from the session partition key
    /// (`policy::audit_key`), so each element's holder peer DIFFERS from
    /// the main pass's last load (independent HMAC draws — the same
    /// peer wins only by collision, ≈ 1 in n): a match the first answer
    /// withheld surfaces in this pass. Stable across sessions of the
    /// same wallet (the key is wallet-stored).
    audit_key: policy::PartitionKey,
    /// The peers holding the audit load: every live peer when the pass
    /// began (defence-style — recovery comes from every peer
    /// re-requesting).
    audit_peers: Vec<usize>,
    /// Total heights of the selected audit batches: the pass's
    /// completion target (only those batches are requested).
    audit_total_heights: usize,
    /// The selected batch indices, sorted ascending: the random 10% of
    /// the MAIN pass's batches (`begin_audit` draws them).
    audit_selected: Vec<usize>,
    /// Per peer: how many of `audit_selected` it already requested
    /// (the audit window walk in `maybe_release`).
    audit_cursor: Vec<usize>,
    /// The peers the MAIN pass's last load partitioned across, snapshotted
    /// at `begin_audit` (before the audit reload replaces it): a catch's
    /// first-answer holder resolves against THIS list via
    /// `policy::share_of` under the main key.
    audit_main_load_peers: Vec<usize>,
    /// Txids first listed DURING the audit pass (the first answer's PMTs
    /// never listed them — stripped-proof candidates). Adjudicated when
    /// the full tx arrives (P3-A4-10 shape): a real withhold only if it
    /// touches watched material.
    audit_new: HashSet<Hash256>,
    /// Audit catches, `(first-answer holder peer, withheld txid)` —
    /// banned (quorum-guarded) when the audit drains; their batches go
    /// to `rescan_batches`.
    audit_catches: BTreeSet<(usize, Hash256)>,
    /// Audit matches that turned out to be bloom false positives
    /// (touch no watched material): counted, never warned.
    audit_fp: u64,
    /// The batches whose first answer missed a match — rescanned after
    /// the audit's verdicts (phase 5) under the post-ban load.
    rescan_batches: BTreeSet<usize>,
    /// The rescan pass was scheduled (at most once per scan).
    rescan_scheduled: bool,
}

impl<H: HeaderProvider, R: RandomSource> Scanner<H, R> {
    /// Build a scanner over `headers`, scanning `[start ..= tip]` (the
    /// store's tip) with `peers` (2–4), the wallet's `watch` set, the
    /// per-wallet `partition_key` (P4-A2-3 — the stable HMAC split; see
    /// [`policy::PartitionKey`]), the policy `rng`, `clock` (unix
    /// seconds; ban expiry), and `control` (P6-F017b — this scan's stop
    /// and pause tokens; a [`ScanControl::default`] never stops or
    /// pauses).
    ///
    /// Loads the initial filter partition onto every peer (stable element
    /// split under the key, fresh random `nTweak`, decoys per
    /// [`policy::load`]) and requests the first
    /// [`MAX_INFLIGHT_BATCHES`] batches from each.
    #[allow(clippy::too_many_arguments)] // 8 params — the scan's full context (P6-F017b added control)
    pub fn new(
        headers: H,
        peers: Vec<Box<dyn ScanPeer>>,
        watch: WatchSet,
        partition_key: policy::PartitionKey,
        rng: R,
        clock: Box<dyn Fn() -> u32>,
        start: u64,
        control: ScanControl,
    ) -> Result<Self, ScanError> {
        let n = peers.len();
        if n < policy::MIN_SCAN_PEERS {
            return Err(ScanError::TooFewPeers {
                have: n,
                min: policy::MIN_SCAN_PEERS,
            });
        }
        if n > MAX_SCAN_PEERS {
            return Err(ScanError::TooManyPeers {
                have: n,
                max: MAX_SCAN_PEERS,
            });
        }
        if watch.is_empty() {
            return Err(ScanError::EmptyWatchSet);
        }
        let Some(tip) = headers.tip() else {
            return Err(ScanError::NoHeaders { start });
        };
        if start > tip {
            return Err(ScanError::NoHeaders { start });
        }
        let total = tip - start + 1;
        let nbatches = total.div_ceil(BATCH_SIZE) as usize;

        // Construction time anchors every peer's PLAN §5.3 stall clock
        // (read before moving the clock into the struct).
        let t0 = (clock)();
        // P6-X64a: the set copies for the per-tx membership checks,
        // built before `watch` moves into the struct.
        let watch_outpoints_set: HashSet<OutPoint> = watch.outpoints.iter().copied().collect();
        let watch_hash160s_set: HashSet<Hash160> = watch.hash160s.iter().copied().collect();
        let watch_pubkeys_set: HashSet<Vec<u8>> = watch.pubkeys.iter().cloned().collect();
        let mut s = Self {
            headers,
            peers,
            watch,
            partition_key,
            rng,
            clock,
            control,
            start,
            tip,
            nbatches,
            banned: vec![None; n],
            inflight: (0..n).map(|_| VecDeque::new()).collect(),
            next_batch: vec![0; n],
            last_advance: vec![t0; n],
            lagging_since: vec![None; n],
            waited_for: vec![0; n],
            held_since: vec![None; n],
            silent_since: vec![None; n],
            slow_retired: vec![None; n],
            stall_secs: policy::STALL_SECS,
            stalls: Vec::new(),
            pace: vec![Pace::default(); n],
            ms_clock: None,
            reserve: 0,
            lag_checked_at: None,
            lag_walks: 0,
            quiet_walks: 0,
            quiet_walk_ns: 0,
            mask: HashMap::new(),
            confirmed: HashMap::new(),
            owed: vec![0; n],
            batch_done: vec![0; nbatches],
            batch_cache: HashMap::new(),
            expected: HashMap::new(),
            pending_from: HashMap::new(),
            polled_ms: 0,
            polled_at: 0,
            stale_answers: vec![HashMap::new(); n],
            out: vec![false; n],
            delivered: HashSet::new(),
            delivered_by: HashMap::new(),
            withheld: Vec::new(),
            unsolicited_tx: 0,
            remaining: HashMap::new(),
            progress: BTreeSet::new(),
            blocks_since_load: 0,
            filter_loads: 0,
            done: false,
            phase: 0,
            mint_height: None,
            minted: Vec::new(),
            watch_outpoints_set,
            watch_hash160s_set,
            watch_pubkeys_set,
            minted_set: HashSet::new(),
            reach: 0,
            pass_done: BTreeSet::new(),
            // The first requests below run `request_batch`, which
            // brings the counter up with the mask (P6-F013).
            open_heights: 0,
            open: HashSet::new(),
            lag_walk_max: 0,
            inbound: None,
            inbound_stage: (0..n).map(|_| VecDeque::new()).collect(),
            base_start: start,
            pass_end: tip,
            max_requested: start.saturating_sub(1),
            grow_pending: None,
            defense_done: false,
            filteradds_since_load: vec![0u64; n],
            load_traces: Vec::new(),
            last_load_peers: Vec::new(),
            defence_peers: Vec::new(),
            third_pending: false,
            third_used: false,
            warned: HashSet::new(),
            defence_owed: HashSet::new(),
            defence_fp: 0,
            audit_started: false,
            audit_drained: false,
            audit_key: [0u8; 32],
            audit_peers: Vec::new(),
            audit_total_heights: 0,
            audit_selected: Vec::new(),
            audit_cursor: Vec::new(),
            audit_main_load_peers: Vec::new(),
            audit_new: HashSet::new(),
            audit_catches: BTreeSet::new(),
            audit_fp: 0,
            rescan_batches: BTreeSet::new(),
            rescan_scheduled: false,
        };

        // Initial load: partition across all peers + fresh nTweak.
        s.reload(&(0..n).collect::<Vec<_>>())?;

        // First batches to every peer.
        let first = MAX_INFLIGHT_BATCHES.min(nbatches);
        for i in 0..n {
            for b in 0..first {
                s.request_batch(i, b)?;
            }
            s.next_batch[i] = first;
        }
        Ok(s)
    }

    /// Route the session's shared inbound channel into [`Self::step`]
    /// (P6-F013, finding 013 item 2): build it with
    /// [`super::tcp::session_inbound`], hand the same `Arc` to every
    /// peer's [`super::tcp::TcpScanPeer::connect_with_inbound`] (the
    /// message carries the peer's index in this scanner's list), and
    /// attach it here. Every round then drains it before the per-peer
    /// loop, and the quiet branch BLOCKS on it for one beat (a peer
    /// message arriving mid-wake is staged for the next round) instead
    /// of sleeping — the 10 ms walk-and-poll cycle that kept a core busy
    /// goes away. In-memory scripted peers never attach one: the quiet
    /// branch keeps its 10 ms sleep.
    #[must_use]
    pub fn attach_inbound(mut self, inbound: Arc<super::tcp::BoundedInbox>) -> Self {
        self.inbound = Some(inbound);
        self
    }

    /// P6-X107: the scanner's clock in milliseconds.
    #[must_use]
    pub(crate) fn with_ms_clock(mut self, clock: Box<dyn Fn() -> u64>) -> Self {
        self.ms_clock = Some(clock);
        self
    }

    fn now_ms(&self) -> u64 {
        match &self.ms_clock {
            Some(clock) => clock(),
            None => u64::from((self.clock)()) * 1000,
        }
    }

    /// Whether the scanner drains a session's shared inbound channel
    /// (P6-F013): a `true` answer means the quiet branch BLOCKS on the
    /// channel — waking on a peer message — instead of sleeping its 10 ms
    /// beat. A live session's scanner must report `true` (its peers all
    /// report their payloads into that one channel, so without it the
    /// scan would never see them). See [`Self::attach_inbound`].
    #[must_use]
    pub fn has_inbound(&self) -> bool {
        self.inbound.is_some()
    }

    /// Unix expiry of peer `p`'s ban, if it is currently banned.
    #[must_use]
    pub fn banned_until(&self, p: usize) -> Option<u32> {
        self.banned
            .get(p)
            .copied()
            .flatten()
            .map(|(until, _)| until)
    }

    /// The peers banned for bad data during this run, with their
    /// reasons `(index, why)`. The in-process ban dies with the process;
    /// the caller reports these so it can persist each one (the address
    /// book — P3-H7, F22).
    pub fn bans(&self) -> impl Iterator<Item = (usize, BadData)> + '_ {
        self.banned
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.as_ref().copied().map(|(_, r)| (i, r)))
    }

    /// Matched txids no peer delivered even after one re-request.
    #[must_use]
    pub fn withheld(&self) -> &[(Hash256, u64)] {
        &self.withheld
    }

    /// Unsolicited relayed `tx`s dropped (counted, never delivered).
    #[must_use]
    pub fn unsolicited_txs(&self) -> u64 {
        self.unsolicited_tx
    }

    /// Defence matches that turned out to be bloom false positives —
    /// matched by a defence peer but touching no watched material
    /// (counted, never warned; P3-A4-10).
    #[must_use]
    pub fn defence_false_positives(&self) -> u64 {
        self.defence_fp
    }

    /// Number of `filterload` passes (reload events) — the initial load
    /// counts as one; every later reload (periodic 500-block cadence, gap
    /// growth, missing-tx defence, peer ban/death re-partition) adds one.
    /// Probe reports use `filter_loads - 1` for the `bloom.reloads` figure.
    #[must_use]
    pub fn filter_loads(&self) -> u64 {
        self.filter_loads
    }

    /// How many times the lag check (`retire_lagging`) walked the open heights:
    /// at most once per clock second (P6-A2o-F1; the tests check the gate).
    #[must_use]
    pub fn lag_walks(&self) -> u64 {
        self.lag_walks
    }

    /// The most heights a single lag walk visited (P6-X33): the walk covers
    /// the open heights only (the batches in flight), so this stays far
    /// below the pass's height count however long the scan runs.
    #[must_use]
    pub fn lag_walk_max(&self) -> u64 {
        self.lag_walk_max
    }

    /// How many heights the current pass still owes a confirmation for —
    /// what the quiet branch of [`Self::step`] reads (P6-F013, finding
    /// 013 item 1): an O(1) counter instead of a per-round walk over
    /// the pass's height mask (`mask`). Zero means the pass's range is
    /// fully confirmed.
    #[must_use]
    pub fn open_heights(&self) -> u64 {
        self.open_heights
    }

    /// How many times the quiet branch's debug agreement check re-walked
    /// the pass's height mask (`mask`) to verify [`Self::open_heights`]
    /// (P6-F013, finding 013 item 1, the P4F-15 counter pattern): release
    /// builds never walk — the quiet branch reads the counter — so a
    /// full-scale pass shows ZERO walks here; debug builds walk only while the pass is small
    /// enough that the walk is cheap ([`OPEN_WALK_MAX`]), which keeps the
    /// counter verified in the scripted suites without paying the
    /// per-round cost the finding removed.
    #[must_use]
    pub fn quiet_walks(&self) -> u64 {
        self.quiet_walks
    }

    /// Nanoseconds spent in those debug walks ([`Self::quiet_walk_ns`]).
    #[must_use]
    pub fn quiet_walk_ns(&self) -> u64 {
        self.quiet_walk_ns
    }

    /// Messages drained from the shared inbox into the per-peer staging
    /// and not consumed yet, over all peers. The drain keeps it at most
    /// the inbox's capacity, plus the one message a quiet wait may add
    /// (P6-F013 review fix).
    #[must_use]
    pub fn staged_inbound(&self) -> usize {
        self.inbound_stage.iter().map(VecDeque::len).sum()
    }

    /// Every filter load recorded so far (one entry per peer per reload),
    /// in send order: the sizing element count, wire bytes and hash
    /// functions of what each peer's filter actually is (P3-A4-8).
    #[must_use]
    pub fn load_traces(&self) -> &[LoadTrace] {
        &self.load_traces
    }

    /// The peer index that FIRST delivered `txid` (`None` when it was
    /// never delivered) — per-peer attribution for the scan report's
    /// false-positive census (P4-A2-4).
    #[must_use]
    pub fn delivered_peer(&self, txid: &Hash256) -> Option<usize> {
        self.delivered_by.get(txid).copied()
    }

    /// Per peer: `filteradd`s sent since that peer's most recent filter
    /// load — the budget a filter's sizing headroom must cover before the
    /// next reload (P3-A4-8).
    #[must_use]
    pub fn filteradds_since_load(&self) -> &[u64] {
        &self.filteradds_since_load
    }

    /// Heights whose [`ScanEvent::Progress`] was emitted (sorted).
    #[must_use]
    pub fn progress(&self) -> &BTreeSet<u64> {
        &self.progress
    }

    /// Whether the whole range is scanned.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Drive one poll round: ask each non-banned peer for its next message
    /// and process it (verify, ban, re-request, emit events). Returns
    /// `true` when the range is fully scanned. A dead peer that still
    /// owes confirmations is retired (no 24 h ban) and its unfinished
    /// range re-partitioned across the live survivors, or
    /// [`ScanError::TooFewPeersAfterDeath`] when fewer than
    /// [`policy::MIN_SCAN_PEERS`] live peers remain. A round in which no
    /// non-banned peer can deliver any more ([`ScanPeer::exhausted`])
    /// while heights stay unconfirmed is [`ScanError::Stalled`]; a round
    /// that is merely quiet — a live peer mid round-trip — waits one beat
    /// (10 ms — BLOCKING on the session's shared inbound channel when
    /// [`Self::attach_inbound`] is attached, a sleep otherwise) and
    /// returns `false`.
    ///
    /// When a pass completes, the next one (pass 2, a growth rescan, or
    /// the missing-tx defence) begins within the same step; `done` then
    /// refers to it, so a finished pass returns `false` while a later
    /// pass still drains.
    pub fn step(&mut self, sink: &mut impl ScanSink) -> Result<bool, ScanError> {
        let mut acted = false;
        let now = self.now_ms();
        self.polled_ms += now.saturating_sub(self.polled_at).min(POLL_STEP_MS);
        self.polled_at = now;
        // P6-F013 (finding 013, items 2 and 4): drain the session's
        // shared BOUNDED inbound channel (every TCP peer of the session
        // reports its payloads into it, tagged with its index) into the
        // per-peer staging first. A peer's messages keep arrival order,
        // ONE is consumed per peer per round (the fairness rule), the
        // rest carry over to the next round. A full channel blocks the
        // peer's worker, so TCP pushes back instead of a peer queueing
        // without limit.
        //
        // The staging is bounded by the inbox's own capacity (P6-F013
        // review fix): the drain stops once that many messages wait in
        // the staging, so the rest stay in the inbox and a full inbox
        // does push back into TCP. Before, every round moved the whole
        // inbox into unbounded staging and the bound never bit. A
        // banned peer's messages are dropped, not staged: the round
        // skips that peer, so they would only pile up.
        if let Some(inbox) = self.inbound.as_ref() {
            let mut staged: usize = self.inbound_stage.iter().map(VecDeque::len).sum();
            while staged < inbox.cap() {
                let Some((i, msg)) = inbox.try_pop() else {
                    break;
                };
                if i < self.inbound_stage.len() && self.banned[i].is_none() && !self.out[i] {
                    self.inbound_stage[i].push_back(msg);
                    staged += 1;
                }
            }
        }
        for i in 0..self.peers.len() {
            if self.banned[i].is_some() || self.out[i] {
                continue;
            }
            // Shared-channel peers deliver their scan payloads through
            // the staging; `next_message` still runs — for in-memory
            // scripted peers it IS the payload source, and for a TCP
            // peer in shared mode it surfaces the worker's death report
            // (their private channel carries nothing else).
            let msg = self.inbound_stage[i]
                .pop_front()
                .or_else(|| self.peers[i].next_message());
            match msg {
                Some(msg) => {
                    acted = true;
                    match msg {
                        ScanMessage::MerkleBlock(mb) => self.handle_merkle_block(i, mb, sink)?,
                        ScanMessage::Tx(tx) => self.handle_tx(i, tx, sink)?,
                        ScanMessage::TxWithId { tx, txid } => {
                            self.handle_tx_id(i, tx, txid, sink)?
                        }
                        ScanMessage::NotFound(hash) => {
                            // A block it was asked for before a
                            // re-partition is answered by this too.
                            let height = self.inflight_height(i, &hash);
                            if let Some(height) = height {
                                self.take_stale_answer(i, height);
                            }
                            acted |= self.resolve_lost(i, hash, Lost::NotFound, sink)?;
                        }
                        // inv / islock (PLAN §5.9): the mempool watcher's
                        // surface, not the scanner's — the scanner drives
                        // its own getdata flow and ignores announcements.
                        _ => {}
                    }
                }
                None => acted |= self.flush_dry_peer(i, sink)?,
            }
        }
        self.retire_dead()?;
        self.retire_stalled()?;
        self.retire_lagging()?;
        if self.done {
            // The current pass just finished — by a confirming
            // round-trip above, or because a retirement (a dead or a
            // stalled peer, PLAN §5.3) re-partitioned the last unfinished
            // heights onto survivors that had already confirmed them —
            // and hand the chain to the next one: pass 2 (minted
            // outpoints), a growth rescan (if the watch set grew), the
            // missing-tx defence — which drops `done` back to false, so
            // `run` keeps polling.
            self.maybe_begin_next_pass(sink)?;
            return Ok(self.done);
        }
        if !acted {
            // P6-F013 (finding 013, item 1): the quiet branch's count is
            // the O(1) open-height counter, not a walk over `mask` (the
            // old walk was O(heights) with a `pass_done` probe per entry,
            // and ran on MOST rounds of a full-history pass).
            let unconfirmed = self.open_heights_now();
            if unconfirmed == 0 {
                self.done = true;
                self.maybe_begin_next_pass(sink)?;
                return Ok(self.done);
            }
            // A quiet round is not a stall while any non-banned peer can
            // still deliver: a live TCP peer is simply mid round-trip
            // (PLAN §5.3 measures stalls in seconds of non-advancement,
            // not single polls). Wait one beat and keep polling;
            // `retire_stalled` retires a peer that has not advanced for
            // STALL_SECS seconds (moving its range to the survivors),
            // and the peer's own read timeout bounds how long "live but
            // silent" can last before it reports dead and the check
            // below fires. In the defence and audit phases only the
            // pass's peers confirm the remaining heights, so "any peer"
            // narrows to them.
            let waiting = if self.phase == 3 || self.phase == 4 {
                let pass_peers = if self.phase == 3 {
                    &self.defence_peers
                } else {
                    &self.audit_peers
                };
                pass_peers
                    .iter()
                    .any(|&i| self.banned[i].is_none() && !self.peers[i].exhausted())
            } else {
                self.peers
                    .iter()
                    .enumerate()
                    .any(|(i, p)| self.banned[i].is_none() && !p.exhausted())
            };
            if waiting {
                self.quiet_wait();
                return Ok(false);
            }
            if self.phase == 3 || self.phase == 4 {
                // No defence/audit peer can confirm any further:
                // abandon the best-effort hardening pass and finish the
                // scan — it must not stall a scan the main pass already
                // completed. (In the audit that applies its verdicts
                // anyway on the next `maybe_begin_next_pass` round.)
                self.done = true;
                self.maybe_begin_next_pass(sink)?;
                return Ok(self.done);
            }
            // Surface each peer's last session error so the real reason
            // (a misparsed payload, a reset, a timeout) is visible instead
            // of the bare "all peers exhausted".
            let reasons: Vec<String> = self
                .peers
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.failure_reason().map(|r| format!("{i}: {r}")))
                .collect();
            let suffix = if reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", reasons.join("; "))
            };
            return Err(ScanError::Stalled {
                unconfirmed,
                reasons: suffix,
            });
        }
        Ok(self.done)
    }

    /// The quiet branch's open-height count (P6-F013, finding 013 item 1):
    /// the O(1) [`Self::open_heights`] counter, with a debug-build
    /// agreement check. Debug builds re-walk `mask` — exactly the work
    /// the finding removed — while the pass is small enough that the
    /// walk is cheap ([`OPEN_WALK_MAX`]), and assert the counter matches
    /// (the P4F-15 counter pattern), counting those walks
    /// ([`Self::quiet_walks`], [`Self::quiet_walk_ns`]). At full scale
    /// (a 200,000-height scripted scan; mainnet: ~1.47 M heights) the
    /// walk is skipped, so a full-history pass costs ZERO walks and no
    /// core sits busy in them (finding 013's 91-100% `spv-startup`).
    fn open_heights_now(&mut self) -> u64 {
        #[cfg(debug_assertions)]
        if self.mask.len() <= OPEN_WALK_MAX {
            let t0 = Instant::now();
            let walked = self
                .mask
                .keys()
                .filter(|h| !self.pass_done.contains(h))
                .count() as u64;
            self.quiet_walk_ns += t0.elapsed().as_nanos() as u64;
            self.quiet_walks += 1;
            assert_eq!(
                self.open_heights, walked,
                "open-height counter {} disagrees with the mask walk {walked}",
                self.open_heights
            );
        }
        self.open_heights
    }

    /// One quiet-round wait (P6-F013, finding 013 item 2): with the
    /// session's shared inbound channel attached ([`Self::attach_inbound`]),
    /// BLOCK on it for one beat — the scanner thread sleeps until a peer
    /// message arrives (or the beat runs out) instead of burning the core
    /// on the walk-and-poll cycle; a message that lands mid-wake is
    /// staged for the NEXT round, so the per-peer fairness and the
    /// per-height event order are untouched. Without a channel (in-memory
    /// scripted peers have none) the old 10 ms sleep stands.
    fn quiet_wait(&mut self) {
        let beat = Duration::from_millis(10);
        let Some(inbox) = self.inbound.as_ref() else {
            std::thread::sleep(beat);
            return;
        };
        if let Some((i, msg)) = inbox.recv_timeout(beat)
            && i < self.inbound_stage.len()
            && self.banned[i].is_none()
        {
            self.inbound_stage[i].push_back(msg);
        }
    }

    /// Run until the range is fully scanned, emitting
    /// [`ScanError::Stalled`] if every remaining peer goes quiet at once
    /// while heights stay unconfirmed, or
    /// [`ScanError::TooFewPeersAfterDeath`] when a dead peer leaves
    /// fewer than [`policy::MIN_SCAN_PEERS`] live peers. A peer that
    /// owes heights and has not advanced a requested range for
    /// [`policy::STALL_SECS`] seconds loses it to the survivors
    /// (PLAN §5.3): it is disconnected, not banned, and its share is
    /// re-partitioned under a fresh load. Live peers are polled through
    /// network round-trips instead. If pass 1 minted any
    /// outpoints, the minted-outpoint rescan (pass 2) runs before the
    /// scan ends; a mid-scan watch-set growth ([`Self::extend_watch`])
    /// likewise queues a growth rescan, and the missing-tx defence
    /// re-scans the last [`DEFENSE_WINDOW`] blocks with every live peer
    /// after a full scan (PLAN §5.8, P3-A4-12). Emits
    /// [`ScanEvent::Done`] exactly once, after the last pass.
    pub fn run(&mut self, sink: &mut impl ScanSink) -> Result<(), ScanError> {
        while !self.done {
            self.step(sink)?;
        }
        sink.event(ScanEvent::Done);
        Ok(())
    }

    /// Pass chain (PLAN §5.8), driven after every finished pass: pass 1
    /// → the minted-outpoint rescan → a growth rescan (if
    /// [`Self::extend_watch`] grew the watch set mid-scan) → the
    /// missing-tx defence (at most once per scan) →, if a defence
    /// disagreement was recorded, ONE extra pass of the same kind
    /// (fresh partition, all live peers) → the audit re-check (P4F-14,
    /// finding 023: a random 10% of the main pass's batches, re-salted,
    /// all live peers) →, if the audit caught withholdings, one rescan
    /// of those batches under the post-ban load → done. Returns with
    /// `done` false while a later pass is still draining.
    fn maybe_begin_next_pass(&mut self, sink: &mut impl ScanSink) -> Result<(), ScanError> {
        loop {
            if !self.done {
                break; // a later pass is draining
            }
            // The audit pass finished: mark it so its verdicts survive
            // whatever pass the loop takes next (a growth rescan queued
            // during the audit changes `phase` first).
            if self.phase == 4 {
                self.audit_drained = true;
            }
            if self.phase == 0 && self.mint_height.is_some() {
                self.begin_second_pass()?;
                continue;
            }
            if let Some((lo, hi)) = self.grow_pending.take() {
                self.begin_grow_pass(lo, hi)?;
                continue;
            }
            if !self.defense_done {
                self.begin_defence()?;
                continue;
            }
            if self.phase == 3 && self.third_pending {
                // A defence disagreement ended the pass: run one more
                // pass of the same kind (P3-A4-12) — fresh partition,
                // all live peers re-request the window. `third_used`
                // caps it at one per scan; a disagreement during this
                // pass schedules nothing more.
                self.third_pending = false;
                self.third_used = true;
                tlog!("TRACE defence-third starting");
                self.begin_defence()?;
                continue;
            }
            // P4F-14 (finding 023, option 2): the audit re-check pass —
            // once every pass above is done, re-request a random 10% of
            // the MAIN pass's batches under a re-salted split.
            if !self.audit_started {
                self.begin_audit()?;
                continue;
            }
            // The audit drained: apply its verdicts (quorum-guarded
            // bans of the withholding peers) and rescan the caught
            // batches under the post-ban load if there are any.
            if self.audit_drained && !self.rescan_scheduled {
                self.apply_audit_verdicts(sink)?;
                self.rescan_scheduled = true;
                let live = self.live_peers();
                if live.len() < policy::MIN_SCAN_PEERS {
                    // Not enough survivors to rescan soundly — the
                    // caught batches stay covered by the main pass.
                } else if let (Some(&first), Some(&last)) = (
                    self.rescan_batches.iter().next(),
                    self.rescan_batches.iter().next_back(),
                ) {
                    let lo = self.batch_range(first).start;
                    let hi = self.batch_range(last).end - 1;
                    tlog!("TRACE audit-rescan lo={lo} hi={hi} peers={live:?}");
                    self.begin_rescan(lo, hi, 5, &live, &live)?;
                    continue;
                }
            }
            break;
        }
        Ok(())
    }

    /// The dead-peer stop rule shared by pass 2 and a growth rescan:
    /// with fewer than [`policy::MIN_SCAN_PEERS`] live peers the split
    /// no longer hides the full element set, so the scan stops (progress
    /// is intact — the caller reconnects and resumes).
    fn too_few_live(&self, live: &[usize]) -> Option<ScanError> {
        if live.len() >= policy::MIN_SCAN_PEERS {
            return None;
        }
        let drained = (0..self.peers.len())
            .find(|&i| self.banned[i].is_none() && self.peers[i].exhausted())
            .unwrap_or_else(|| live.first().copied().unwrap_or(0));
        let reason = self.peers[drained]
            .failure_reason()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        Some(ScanError::TooFewPeersAfterDeath {
            peer: drained,
            have: live.len(),
            min: policy::MIN_SCAN_PEERS,
            reason,
        })
    }

    /// If pass 1 minted any outpoints, begin pass 2 (P3-A4-4C): a rescan
    /// of [`Self::mint_height`]..=`tip` under a fresh load across the
    /// live peers — a new `nTweak` — holding the hash160s plus every
    /// minted outpoint, which join the watch set so
    /// [`super::super::bloom::policy::load`] sizes and partitions them
    /// like any other element. Pass 2 gets its own confirmation state
    /// (see [`Self::begin_rescan`]); the global `progress` and
    /// `delivered` sets survive, so no height is reported twice and no
    /// tx is delivered twice. Pass 2 cannot mint anything pass 1
    /// missed, so this runs at most once. Pass 1's `filteradd`s stay in
    /// place (live mode uses them later); nothing depends on their
    /// timing.
    fn begin_second_pass(&mut self) -> Result<(), ScanError> {
        if self.phase != 0 {
            return Ok(());
        }
        let Some(lo) = self.mint_height else {
            return Ok(()); // pass 1 minted nothing: no rescan
        };
        let live = self.live_peers();
        if let Some(e) = self.too_few_live(&live) {
            return Err(e);
        }
        // The minted outpoints join the watch set before the filter
        // load.
        let mut watch = self.watch.clone();
        watch.outpoints = self.minted.clone();
        // P6-X168: `minted` holds every receive pass 1 delivered,
        // including coins the watch already had and keyed (P6-X168-R C1).
        // Those stay keyed: they were classified against this snapshot,
        // whose pubkeys the pass-2 load still carries. Only the keyed
        // outpoints outside `minted` go with the replacement. A coin first
        // minted in this session is keyed only if a watch growth classified
        // it before pass 2; its pubkey is then in this load (P6-X168-f1 R F1).
        watch.keyed.retain(|o| self.minted_set.contains(o));
        tlog!(
            "TRACE second-pass lo={lo} hi={} minted={} outpoints={}",
            self.tip,
            self.minted.len(),
            watch.outpoints.len()
        );
        self.watch = watch;
        // P6-X64a: the pass-2 load REPLACES the watch's outpoints (the
        // minted set), so rebuild the set copy from the new watch.
        self.watch_outpoints_set = self.watch.outpoints.iter().copied().collect();
        self.watch_hash160s_set = self.watch.hash160s.iter().copied().collect();
        self.begin_rescan(lo, self.tip, 1, &live, &live)
    }

    /// Begins a growth rescan (PLAN §5.8, P3-A4-5): the watch set grew
    /// mid-scan ([`Self::extend_watch`]), so re-scan the affected range
    /// `[lo ..= hi]` — every height whose batch was requested before the
    /// growth got its PMT under the pre-growth filter — under a fresh
    /// load that sizes and partitions the grown set.
    fn begin_grow_pass(&mut self, lo: u64, hi: u64) -> Result<(), ScanError> {
        let live = self.live_peers();
        if let Some(e) = self.too_few_live(&live) {
            return Err(e);
        }
        self.begin_rescan(lo, hi, 2, &live, &live)
    }

    /// Begins the missing-tx defence (PLAN §5.8, P3-A4-5, P3-A4-12):
    /// after a full scan, **every** live peer re-scans the last
    /// [`DEFENSE_WINDOW`] blocks under a fresh disjoint partition (one
    /// fresh load across all of them). Every element then sits in
    /// exactly one share that re-requests every block of the window, so
    /// a tx whose delivery was lost in an earlier pass always re-matches
    /// — a single peer under a fresh disjoint split holds only ~1/n of
    /// each element's landing spots and cannot recover it, while a
    /// full-set load would break PLAN §5.8's "never send the same full
    /// element set to two peers". Its matches are cross-checked against
    /// the main scan — a txid the main scan never delivered that touches
    /// watched material warns ([`ScanEvent::Warning`]) and, once this
    /// pass ends, runs one more pass of the same kind (`third_pending`).
    /// Best-effort: with fewer than [`policy::MIN_SCAN_PEERS`] live
    /// peers it is skipped silently — the scan is done, and hardening
    /// must not fail it.
    fn begin_defence(&mut self) -> Result<(), ScanError> {
        self.defense_done = true; // first pass started, even if skipped
        let live = self.live_peers();
        if live.len() < policy::MIN_SCAN_PEERS {
            return Ok(());
        }
        // The window covers at most [`DEFENSE_WINDOW`] trailing heights.
        let lo = self
            .base_start
            .max(self.tip.saturating_sub(DEFENSE_WINDOW - 1));
        // Every live peer re-requests the window (P3-A4-12): a lost
        // delivery is recoverable only because each element's holder
        // re-requests, not because one peer carries the full set.
        self.defence_peers = live.clone();
        tlog!("TRACE defence lo={lo} hi={} peers={live:?}", self.tip);
        self.begin_rescan(lo, self.tip, 3, &live, &live)
    }

    /// The audit re-check pass (P4F-14, finding 023, option 2): a random
    /// 10% of the MAIN pass's batches is re-requested by every live peer
    /// under a re-salted split (`audit_key` — derived from the session
    /// key, so it is stable across sessions and disjoint from the main
    /// pass's last load). Each element's holder peer differs from the
    /// first answer's, so a match the first answer's PMTs never listed
    /// (a stripped PMT) shows up here and is caught by `handle_tx`.
    /// Runs once per scan, after
    /// the whole pass chain (main, second, growth, defence, third), so
    /// the re-requests target a finished scan. Best-effort like the
    /// defence: with fewer than [`policy::MIN_SCAN_PEERS`] live peers it
    /// is skipped, and its verdicts (quorum-guarded bans + a rescan of
    /// the caught batches) can never fail or stall the completed scan.
    fn begin_audit(&mut self) -> Result<(), ScanError> {
        self.audit_started = true;
        let live = self.live_peers();
        if live.len() < policy::MIN_SCAN_PEERS {
            // Best-effort hardening cannot run: mark it drained so its
            // (verdict-less) exit still flows through `maybe_begin_next_pass`.
            self.audit_drained = true;
            return Ok(());
        }
        // Snapshot the main pass's holder mapping BEFORE the audit's
        // reload replaces it (a catch's first-answer holder resolves
        // against this list under the MAIN key).
        self.audit_main_load_peers = self.last_load_peers.clone();
        self.audit_peers = live.clone();
        self.audit_key = policy::audit_key(&self.partition_key);
        // The selection: a random 10% of the main pass's batches (floor
        // of one — a short scan still gets re-checked). Partial
        // Fisher-Yates over the batch indices under the scan RNG.
        let nb = (self.tip - self.base_start + 1).div_ceil(BATCH_SIZE) as usize;
        let n_audit = (nb / 10).max(1);
        let mut idx: Vec<usize> = (0..nb).collect();
        for i in 0..n_audit {
            let j = i + (self.rng.next_u32() % (idx.len() - i) as u32) as usize;
            idx.swap(i, j);
        }
        let mut selected: Vec<usize> = idx[..n_audit].to_vec();
        selected.sort_unstable();
        // Pass state: point at the FULL main range so `batch_range` maps
        // the selected indices as it did in the main pass, but only the
        // selected heights count toward completion (`complete_if_done`).
        // Set BEFORE `total_heights` — `batch_range` reads
        // `start`/`pass_end`, which still hold the DEFENCE pass's window
        // here (a short chain's last batch would otherwise measure zero
        // heights and the audit would complete before it drains).
        self.phase = 4;
        self.done = false;
        self.start = self.base_start;
        self.pass_end = self.tip;
        self.nbatches = nb;
        let total_heights = selected
            .iter()
            .map(|&b| (self.batch_range(b).end - self.batch_range(b).start) as usize)
            .sum();
        self.audit_selected = selected;
        self.audit_total_heights = total_heights;
        self.mask.clear();
        self.confirmed.clear();
        self.remaining.clear();
        self.pending_from.clear();
        for q in self.inflight.iter_mut() {
            q.clear();
        }
        self.stale_answers.iter_mut().for_each(HashMap::clear);
        self.next_batch = vec![0; self.peers.len()];
        self.audit_cursor = vec![0; self.peers.len()];
        self.pass_done.clear();
        self.blocks_since_load = 0;
        // P4F-15 (finding 032): the new pass's window is fresh — its
        // batches are unbuilt and its counters zero.
        self.batch_cache.clear();
        self.rebuild_counters();
        let audit_peers = self.audit_peers.clone();
        let key = self.audit_key; // Copy — bind before the mutable call
        self.reload_with_key(&audit_peers, &key)?;
        // First window of the selection: up to MAX_INFLIGHT_BATCHES
        // batches now; `maybe_release`'s audit walk tops the window up
        // from `audit_cursor` (which MUST count these — otherwise the
        // walk re-requests the same batches and their duplicate PMTs
        // arrive after the pass is done and ban the peer on an inflight
        // miss). Mirrors `begin_rescan`'s `next_batch` handoff.
        let selected = self.audit_selected.clone();
        let first = MAX_INFLIGHT_BATCHES.min(selected.len());
        for &b in &selected[..first] {
            for &i in &audit_peers {
                self.request_batch(i, b)?;
            }
        }
        for &i in &audit_peers {
            self.audit_cursor[i] = first;
        }
        tlog!(
            "TRACE audit batches={:?} total_heights={} peers={:?}",
            self.audit_selected,
            self.audit_total_heights,
            self.audit_peers
        );
        Ok(())
    }

    /// The audit pass's verdicts (P4F-14, finding 023): every
    /// stripped-proof holder is banned (24 h) — but only while the ban
    /// keeps at least [`policy::MIN_SCAN_PEERS`] live peers: the scan
    /// already completed, so a quorum-breaking catch warns instead of
    /// banning (the ban is lost with the process either way; the
    /// address book is the durable record, and 024 persists what we hold
    /// here). Each catch's batch joins `rescan_batches` for the
    /// post-ban rescan.
    ///
    /// Only STRIPPED proofs are caught: a txid the first answer's PMTs
    /// never listed, delivered in the audit pass, and touching watched
    /// material (recorded into `audit_catches` by `handle_tx`'s
    /// adjudication). A txid the first answer LISTED but never delivered
    /// is deliberately NOT a catch: a PMT lists everything the (bloom)
    /// filter matches, including false positives that touch no watched
    /// material, and a peer may honestly list a tx it cannot serve —
    /// judging those would ban innocent peers on ordinary scans. The
    /// legacy end-of-scan `withheld` record (the first answers'
    /// listed-but-undelivered txids) stays untouched by the audit.
    fn apply_audit_verdicts(&mut self, sink: &mut impl ScanSink) -> Result<(), ScanError> {
        let live = self.live_peers();
        let mut holders: BTreeSet<usize> = self.audit_catches.iter().map(|&(h, _)| h).collect();
        holders.retain(|h| live.contains(h));
        // Quorum guard: ban only while every ban keeps the live set at
        // or above MIN_SCAN_PEERS (bans are applied in order, so the
        // final survivor count is the binding one).
        let ban_ok = live.len().saturating_sub(holders.len()) >= policy::MIN_SCAN_PEERS;
        for &h in &holders {
            if ban_ok {
                // Bad-data ban: the audit proved this peer's first answer
                // stripped a match out of its PMT. `MalformedMessage` is
                // the closest reason rl-p2p's enum offers — the PMT lied
                // by omission (its four reasons predate the audit).
                self.ban(h, BadData::MalformedMessage)?;
            } else {
                sink.event(ScanEvent::Warning {
                    message: format!(
                        "audit: peer {h} withheld matches, but banning it would drop the scan below {} live peers — not banned",
                        policy::MIN_SCAN_PEERS
                    ),
                });
            }
        }
        Ok(())
    }

    /// Record one audit catch: holder `h` withheld `txid` (batch `b`).
    /// Warns once per txid; the holder joins the verdicts' ban set and
    /// the batch the post-ban rescan.
    fn note_audit_catch(
        &mut self,
        h: usize,
        txid: Hash256,
        batch: usize,
        sink: &mut impl ScanSink,
    ) {
        if self.audit_catches.insert((h, txid)) {
            self.rescan_batches.insert(batch);
        }
        if self.warned.insert(txid) {
            sink.event(ScanEvent::Warning {
                message: format!(
                    "audit: peer {h} stripped a match out of its PMT (txid {txid}, batch {batch}) — the re-check under a re-salted split found it; the batch will be rescanned"
                ),
            });
        }
    }

    /// The main pass's batch index of a height (batches are
    /// `BATCH_SIZE` tall from `base_start`).
    #[must_use]
    fn main_batch_of(&self, height: u64) -> usize {
        ((height - self.base_start) / BATCH_SIZE) as usize
    }

    /// The peer whose main-pass load held element `elem` (20-byte
    /// hash160 or 36-byte outpoint wire bytes): its share position under
    /// the main key, resolved against the snapshot of the main pass's
    /// last load. Approximation: an element `filteradd`ed mid-scan
    /// (P4-A2-3) may have been handed to a peer outside its share.
    #[must_use]
    fn main_holder(&self, elem: &[u8]) -> Option<usize> {
        let n = self.audit_main_load_peers.len();
        if n == 0 {
            return None;
        }
        Some(self.audit_main_load_peers[policy::element_share_of(&self.partition_key, elem, n)])
    }

    /// Shared pass setup: point the scanner at `[lo ..= hi]`, reset the
    /// per-pass confirmation state, load fresh filters (re-partition +
    /// new `nTweak`) across `reloads`, and request the first window of
    /// batches from `requesters` (banned or drained peers keep their
    /// previous pass's filter share and get nothing new). Pass 2, a
    /// growth rescan and the defence all reload and request the whole
    /// live set — the defence reloads every live peer so that each
    /// element's holder re-requests the window (P3-A4-12).
    fn begin_rescan(
        &mut self,
        lo: u64,
        hi: u64,
        phase: u8,
        requesters: &[usize],
        reloads: &[usize],
    ) -> Result<(), ScanError> {
        self.phase = phase;
        // The previous pass's done-exit reached us with `done` true;
        // drop it so `run` keeps polling while this pass drains.
        self.done = false;
        self.start = lo;
        self.pass_end = hi;
        self.nbatches = (hi - lo + 1).div_ceil(BATCH_SIZE) as usize;
        // Fresh confirmation state for the pass's range: the filters
        // were just reloaded, so the previous pass's confirmations no
        // longer apply to the new loads (the same rule `reassign`
        // applies after a ban).
        self.mask.clear();
        self.confirmed.clear();
        self.remaining.clear();
        self.pending_from.clear();
        for q in self.inflight.iter_mut() {
            q.clear();
        }
        self.stale_answers.iter_mut().for_each(HashMap::clear);
        self.next_batch = vec![0; self.peers.len()];
        self.pass_done.clear();
        self.blocks_since_load = 0;
        // P4F-15 (finding 032): the new pass's window is fresh — its
        // batches are unbuilt and its counters zero.
        self.batch_cache.clear();
        self.rebuild_counters();
        self.reload(reloads)?;
        // First batches to every requesting peer.
        let first = MAX_INFLIGHT_BATCHES.min(self.nbatches);
        for &i in requesters {
            for b in 0..first {
                self.request_batch(i, b)?;
            }
            self.next_batch[i] = first;
        }
        Ok(())
    }

    /// Grows the watch set mid-scan (PLAN §5.8, P3-A4-5): every hash160
    /// and outpoint in `new` not already watched joins the set and goes
    /// out by `filteradd` to the ONE peer whose current-load share holds
    /// each element (P4-A2-3 — the same stable split as the load, never
    /// every live peer), so that peer's filter gains the element
    /// immediately and batches requested from here on already match it —
    /// and the affected range is queued for a rescan
    /// (`Self::begin_grow_pass`): every height whose batch was
    /// requested before the growth got its PMT under the pre-growth
    /// filter. The rescan starts as its own pass when the running one
    /// finishes (`Self::maybe_begin_next_pass`).
    ///
    /// Call between [`Self::step`]s. On a finished scan the pending
    /// rescan is dropped — start a fresh scanner to re-scan.
    pub fn extend_watch(&mut self, new: &WatchSet) -> Result<(), ScanError> {
        let mut added: Vec<Vec<u8>> = Vec::new();
        // P6-X64a: membership via the set copies (the per-element
        // `Vec::contains` walks here were O(n²) across the growth
        // hand-overs — X64-DIAG HashSets); the sets track the `Vec`s,
        // which keep their order.
        for h in &new.hash160s {
            if self.watch_hash160s_set.insert(*h) {
                self.watch.hash160s.push(*h);
                added.push(h.as_bytes().to_vec());
            }
        }
        // P6-X157: a new key's pubkey goes out like its hash160, to the one
        // peer the load would give it (`send_to_share_peers` places it by
        // `policy::element_share_of`: the peer after its hash160's).
        for p in &new.pubkeys {
            if self.watch_pubkeys_set.insert(p.clone()) {
                self.watch.pubkeys.push(p.clone());
                added.push(p.clone());
            }
        }
        for o in &new.outpoints {
            if !self.watch_outpoints_set.insert(*o) {
                continue;
            }
            let mut e = Encoder::new();
            match o.encode(&mut e) {
                Ok(()) => {}
                // A fixed-size outpoint cannot fail to encode; if it
                // ever does, the peers keep the old share rather than
                // dropping the element.
                Err(_) => {
                    self.watch_outpoints_set.remove(o);
                    continue;
                }
            }
            self.watch.outpoints.push(*o);
            if new.keyed.contains(o) {
                // P6-X168: a keyed outpoint is never sent — its pubkey
                // is in this same growth (sent above like a hash160) or
                // already in the filters, and it stays out of every
                // later load in this session too (the spend is caught
                // by the pubkey). A growth of keyed outpoints alone
                // sends nothing and triggers no rescan: nothing its
                // spend could have matched is missing from the old
                // filters.
                self.watch.keyed.insert(*o);
            } else {
                added.push(e.finish());
            }
        }
        if added.is_empty() {
            return Ok(());
        }
        self.send_to_share_peers(&added, true)?;
        // Affected range: everything requested before the growth — a
        // requested PMT was computed under the pre-growth filter.
        if !self.done && self.max_requested >= self.base_start {
            self.grow_pending = Some((self.base_start, self.max_requested));
        }
        Ok(())
    }

    /// P4-A2-3 (Fable F25): send `elems` out by `filteradd`, each element
    /// to the ONE peer whose current-load share holds it — the same
    /// HMAC split as the load, resolved against `last_load_peers` (the
    /// peer list the latest reload partitioned across) — never to every
    /// live peer, so a peer never sees an element outside its 1/n share.
    /// An element whose share peer is gone is not sent now; the next
    /// reload (a peer death re-partitions across what remains) carries
    /// it. `count_filteradds` folds the send into the per-peer
    /// `filteradds_since_load` budget (growth yes; minted outpoints were
    /// never counted, and stay uncounted — P3-A4-8).
    fn send_to_share_peers(
        &mut self,
        elems: &[Vec<u8>],
        count_filteradds: bool,
    ) -> Result<(), ScanError> {
        let live = self.live_peers();
        let n = self.last_load_peers.len();
        if n == 0 {
            return Ok(());
        }
        let mut buckets: Vec<Vec<Vec<u8>>> = vec![Vec::new(); n];
        for e in elems {
            buckets[policy::element_share_of(&self.partition_key, e, n)].push(e.clone());
        }
        for (pos, bucket) in buckets.into_iter().enumerate() {
            if bucket.is_empty() {
                continue;
            }
            let i = self.last_load_peers[pos];
            if !live.contains(&i) {
                tlog!(
                    "TRACE filteradd peer={i} gen={} GONE: {} element(s) wait for the next reload",
                    self.filter_loads,
                    bucket.len()
                );
                continue;
            }
            match self.peers[i].add_elements(&bucket) {
                Ok(()) => {
                    if count_filteradds {
                        self.filteradds_since_load[i] += bucket.len() as u64;
                    }
                    tlog!(
                        "TRACE filteradd to peer={i} gen={} adds={} ok",
                        self.filter_loads,
                        bucket.len()
                    );
                }
                // Session died between the liveness check and the send —
                // `retire_dead` retires it; the retire's fresh load
                // re-splits the element.
                Err(PeerError::Dead(_)) => {
                    tlog!("TRACE filteradd to peer={i} gen={} DEAD", self.filter_loads);
                }
                Err(e) => return Err(ScanError::from(e)),
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------
    // Internals
    // -------------------------------------------------------------

    /// Live peer indices, ascending: non-banned and still able to
    /// deliver ([`ScanPeer::exhausted`] is false). A dead or drained
    /// peer can no longer confirm new heights, so it carries no mask
    /// bit for future requests and receives none.
    pub(crate) fn live_peers(&self) -> Vec<usize> {
        (0..self.peers.len())
            .filter(|&i| self.banned[i].is_none() && !self.peers[i].exhausted())
            .collect()
    }

    /// The confirmation mask of the current pass: in the defence
    /// (phase 3) only the peers holding the defence load
    /// (`defence_peers` — every live peer at the pass's start); a peer
    /// that connected later holds no defence filter and confirms
    /// nothing. In the audit (phase 4) the audit-load peers
    /// (`audit_peers`, same shape). In every other phase the peers of the
    /// current load, dead or not (P6-X107): each holds a share nobody else
    /// does, so a height asked for after one of them died must wait for
    /// the re-partition ([`Self::retire_dead`]), not go without its share.
    fn defence_mask(&self) -> u8 {
        let peers = match self.phase {
            3 => &self.defence_peers,
            4 => &self.audit_peers,
            _ => &self.last_load_peers,
        };
        peers.iter().fold(0u8, |m, &i| m | (1 << i))
    }

    /// The height range of batch `b` (clamped at the pass end).
    fn batch_range(&self, b: usize) -> std::ops::Range<u64> {
        let lo = self.start + (b as u64) * BATCH_SIZE;
        let hi = (lo + BATCH_SIZE).min(self.pass_end + 1);
        lo..hi
    }

    /// Build batch `b` (heights + stored-hash index).
    fn build_batch(&self, b: usize) -> Result<Batch, ScanError> {
        let range = self.batch_range(b);
        let heights: Vec<u64> = range.collect();
        let mut by_hash = HashMap::with_capacity(heights.len());
        for h in &heights {
            let hdr = self
                .headers
                .header_at(*h)
                .ok_or(ScanError::MissingHeader { height: *h })?;
            by_hash.insert(hdr.hash(), *h);
        }
        Ok(Batch {
            idx: b,
            heights,
            by_hash,
        })
    }

    /// Request batch `b` from peer `p`, registering it as in flight and
    /// recording the confirmation requirement for its heights.
    fn request_batch(&mut self, p: usize, b: usize) -> Result<(), ScanError> {
        // P5-A0-3 + P5-FX-004a + P6-F017b: batch boundary — a new batch is
        // about to be requested (the initial load, a top-up after a
        // finished batch, or a new pass). A stop request OR a scan pause
        // on THIS scanner's control ends the scan here: finished batches
        // keep their confirmations, so nothing is half-written and the
        // mark stays at a boundary the caller can resume from (a pause
        // resumes; a stop does not).
        if self.control.stopped() || self.control.paused() {
            return Err(ScanError::Cancelled);
        }
        // P4F-15 (finding 032): build each batch ONCE — a cache hit
        // shares the `Arc` across peers instead of re-reading and
        // re-hashing its 500 headers per peer.
        let batch = match self.batch_cache.get(&b) {
            Some(c) => std::sync::Arc::clone(c),
            None => {
                let arc = std::sync::Arc::new(self.build_batch(b)?);
                self.batch_cache.insert(b, std::sync::Arc::clone(&arc));
                // Evict batches no peer will request again: everything
                // below the lowest `next_batch`. The audit pass keeps
                // its whole selection (its cursor walks the selection,
                // not the sequential window).
                if self.phase != 3 && self.phase != 4 {
                    let floor = self.next_batch.iter().copied().min().unwrap_or(0);
                    self.batch_cache.retain(|&bb, _| bb >= floor);
                }
                arc
            }
        };
        tlog!(
            "TRACE batch peer={p} phase={} b={b} n={} lo={} hi={}",
            self.phase,
            batch.heights.len(),
            batch.heights.first().copied().unwrap_or(0),
            batch.heights.last().copied().unwrap_or(0),
        );
        if let Some(&top) = batch.heights.last() {
            self.reach = self.reach.max(top);
        }
        // Defence heights confirm against the defence peers only;
        // everything else against the live set.
        let mask = self.defence_mask();
        for h in &batch.heights {
            // P4F-15 (finding 032): count the NEWLY owed bits into the
            // per-peer debt counters (a height the pass already finished
            // is owed nothing). `or_insert` would hand back the value it
            // just inserted on the first request — `old` must be the
            // PRE-insert value or the first request's debt is lost.
            let old = match self.mask.entry(*h) {
                std::collections::hash_map::Entry::Occupied(o) => *o.get(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(mask);
                    // P6-F013 (finding 013, item 1): a brand-new height
                    // in `mask` is open unless the pass already finished
                    // it (a height re-requested under a reload or a new
                    // pass that `pass_done` covers owes nothing).
                    if !self.pass_done.contains(h) {
                        self.open_heights += 1;
                        self.open.insert(*h);
                    }
                    0
                }
            };
            let add = mask & !old;
            if add == 0 || self.pass_done.contains(h) {
                continue;
            }
            let conf = self.confirmed.get(h).copied().unwrap_or(0);
            for i in 0..self.peers.len() {
                if add & (1 << i) != 0 && conf & (1 << i) == 0 {
                    if self.owed[i] == 0 {
                        self.note_owing(i);
                    }
                    self.owed[i] += 1;
                }
            }
        }
        match self.peers[p].request_filtered_blocks(&batch.heights) {
            Ok(()) => {}
            // The session died on the send — the peer has marked itself
            // dead; `retire_dead` retires it and re-partitions across the
            // survivors (or stops below MIN_SCAN_PEERS). Not a scan
            // failure: the batch is simply not registered for a dead
            // peer, whose share the survivors take over.
            Err(PeerError::Dead(_)) => return Ok(()),
            Err(e) => return Err(ScanError::from(e)),
        }
        if let Some(&last) = batch.heights.last()
            && last > self.max_requested
        {
            self.max_requested = last;
        }
        self.inflight[p].push_back(batch);
        Ok(())
    }

    /// Build a fresh load (stable partition under the wallet key + fresh
    /// random `nTweak`, P4-A2-3) and send each share's filter to `ids`.
    /// Resets the reload counter.
    fn reload(&mut self, ids: &[usize]) -> Result<(), ScanError> {
        let key = self.partition_key; // Copy — bind before the mutable call
        self.reload_with_key(ids, &key)
    }

    /// The key the CURRENT pass's loads use: the audit pass runs under
    /// its re-salt (P4F-14, finding 023); every other pass under the
    /// session's partition key.
    fn pass_key(&self) -> &policy::PartitionKey {
        if self.phase == 4 {
            &self.audit_key
        } else {
            &self.partition_key
        }
    }

    /// [`Self::reload`] under an explicit partition key.
    fn reload_with_key(
        &mut self,
        ids: &[usize],
        key: &policy::PartitionKey,
    ) -> Result<(), ScanError> {
        // One reload *event* regardless of how many peers receive it
        // (the spec's cadence is global per scanned block).
        self.filter_loads += 1;
        let load = policy::load(&self.watch, ids, key, &mut self.rng).map_err(|e| match e {
            policy::PolicyError::TooFewPeers { have, min } => ScanError::TooFewPeers { have, min },
        })?;
        self.last_load_peers = ids.to_vec();
        let filters = load.filters();
        for (k, &i) in ids.iter().enumerate() {
            match self.peers[i].load_filter(&filters[k]) {
                Ok(()) => {
                    // Record what this peer's filter actually is (P3-A4-8):
                    // the sizing element count plus the wire size and
                    // hash-function count, and reset its filteradd counter.
                    // The bytes are the full payload actually SENT
                    // (P4-A2-4), not just the raw filter bits.
                    self.load_traces.push(LoadTrace {
                        peer: i,
                        elements: load.shares[k].element_count() as u32,
                        real_elements: load.shares[k].real_count() as u32,
                        decoys: load.shares[k].decoys.len() as u32,
                        bytes: filters[k].to_bytes().len() as u32,
                        n_hash_funcs: filters[k].n_hash_funcs(),
                    });
                    self.filteradds_since_load[i] = 0;
                    tlog!(
                        "TRACE reload gen={} peer={i} phase={} elems={} h160={} outpt={} pubkey={} decoy={} bytes={}",
                        self.filter_loads,
                        self.phase,
                        load.shares[k].element_count(),
                        load.shares[k].hash160s.len(),
                        load.shares[k].outpoints.len(),
                        load.shares[k].pubkeys.len(),
                        load.shares[k].decoys.len(),
                        filters[k].data().len(),
                    );
                }
                // A peer that dies mid-load cannot confirm new heights
                // anyway — skip its share; `retire_dead` re-partitions
                // across what remains (a fresh load replaces this one).
                Err(PeerError::Dead(_)) => {}
                Err(e) => return Err(ScanError::from(e)),
            }
        }
        self.blocks_since_load = 0;
        Ok(())
    }

    /// Ban peer `p` for 24 h (bad data) and move its ranges to the
    /// survivors: a fresh load across them (the banned peer's element
    /// share is re-partitioned into survivors, and the banned peer never
    /// sees the elements again) and every unfinished height starts over
    /// under it ([`Self::reassign`]). Only
    /// live peers can survive: a dead session cannot confirm and is
    /// retired separately (without a ban) by [`Self::retire_dead`].
    fn ban(&mut self, p: usize, reason: BadData) -> Result<(), ScanError> {
        tlog!("TRACE ban peer={p} reason={}", reason.as_str());
        let now = (self.clock)();
        self.banned[p] = Some((now.saturating_add(BAN_DURATION_SECS), reason));
        // P6-F013 review fix: drop what the banned peer had staged; the
        // drain drops its later messages too.
        if let Some(stage) = self.inbound_stage.get_mut(p) {
            stage.clear();
        }

        let survivors = self.live_peers();
        if survivors.len() < policy::MIN_SCAN_PEERS {
            return Err(ScanError::TooFewPeersAfterBan {
                peer: p,
                have: survivors.len(),
                min: policy::MIN_SCAN_PEERS,
            });
        }

        self.reassign(&[p], &survivors)
    }

    /// Move the unfinished work of `deads` (peers whose sessions died, were
    /// retired or banned) onto `survivors`: a fresh filter partition across
    /// the survivors only, so each dead peer's element share is in one of
    /// theirs, and every unfinished height starts over under it: it loses
    /// ALL its confirmations and is requested again from every survivor.
    ///
    /// P6-X107: a survivor's old confirmation must not stand. It proves the
    /// block, but the survivor looked at it with a filter that did not hold
    /// the moved share, so a payment to it would be passed over with the
    /// height reported as scanned. For the same reason the survivors'
    /// answers still on the way (asked before the new filters) are counted
    /// in `stale_answers` and confirm nothing. Finished heights keep their
    /// state: every share was looked at there.
    ///
    /// The cost is at most one window ([`MAX_INFLIGHT_BATCHES`]) per
    /// re-partition.
    fn reassign(&mut self, deads: &[usize], survivors: &[usize]) -> Result<(), ScanError> {
        // What a survivor was asked for and has not answered.
        for &i in survivors {
            let bit = 1u8 << i;
            for h in self.inflight[i].iter().flat_map(|b| &b.heights) {
                if self.confirmed.get(h).is_none_or(|c| c & bit == 0) {
                    *self.stale_answers[i].entry(*h).or_insert(0) += 1;
                }
            }
        }

        // Fresh partition across the survivors only, under the CURRENT
        // pass's key (the audit pass re-partitions its re-salt, not the
        // session key).
        let key = *self.pass_key(); // Copy — bind before the mutable call
        self.reload_with_key(survivors, &key)?;
        // The audit pass's holder set loses its dead peers.
        if self.phase == 4 {
            self.audit_peers.retain(|&i| survivors.contains(&i));
        }

        // Every unfinished height starts over.
        let survivor_mask: u8 = survivors.iter().fold(0, |m, &j| m | (1 << j));
        let unfinished: BTreeSet<u64> = self
            .mask
            .keys()
            .copied()
            .filter(|h| !self.pass_done.contains(h))
            .collect();
        for h in &unfinished {
            self.confirmed.insert(*h, 0);
            self.mask.insert(*h, survivor_mask);
        }
        // P4F-15 (finding 032): the rewrite changed who owes what —
        // rebuild the debt/completion counters from the maps.
        self.rebuild_counters();

        // The dead peers' in-flight work and owed txids are void. A txid no
        // survivor owes is listed anew by the block's next answer if it is
        // the wallet's; a false positive of a dead peer's filter is not, and
        // the height must not wait for it.
        let mut batches: BTreeMap<usize, std::sync::Arc<Batch>> = BTreeMap::new();
        for q in &self.inflight {
            batches.extend(q.iter().map(|b| (b.idx, std::sync::Arc::clone(b))));
        }
        for &p in deads {
            self.out[p] = true;
            if let Some(stage) = self.inbound_stage.get_mut(p) {
                stage.clear();
            }
            self.inflight[p] = VecDeque::new();
            for (txid, _) in self.pending_from.remove(&p).unwrap_or_default() {
                let owed = self.pending_from.keys().any(|&q| self.owes_tx(q, &txid));
                // P6-X120: one that was given up is settled already.
                if let Some(e) = self.expected.get(&txid)
                    && !e.delivered
                    && !e.withheld
                    && !owed
                {
                    let height = e.height;
                    self.expected.remove(&txid);
                    if let Some(c) = self.remaining.get_mut(&height) {
                        *c = c.saturating_sub(1);
                    }
                }
            }
        }

        // Ask every survivor again, batch by batch.
        let mut again: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        for h in &unfinished {
            if let Some(b) = self.batch_index(*h) {
                again.entry(b).or_default().push(*h);
            }
        }
        for (&b, heights) in &again {
            let batch = match batches.get(&b) {
                Some(batch) => std::sync::Arc::clone(batch),
                None => std::sync::Arc::new(self.build_batch(b)?),
            };
            for &i in survivors {
                let q = &mut self.inflight[i];
                if let Err(at) = q.binary_search_by_key(&b, |x| x.idx) {
                    q.insert(at, std::sync::Arc::clone(&batch));
                }
                match self.peers[i].request_filtered_blocks(heights) {
                    // Dead on the send: it owes these heights now, so
                    // `retire_dead` takes it next.
                    Ok(()) | Err(PeerError::Dead(_)) => {}
                    Err(e) => return Err(ScanError::from(e)),
                }
            }
        }
        Ok(())
    }

    /// Retire peers whose sessions died mid-scan. Death is not
    /// misbehaviour — no 24 h ban — but a dead peer cannot confirm the
    /// heights it was asked for, so its unfinished range moves to the
    /// live peers under a fresh partition. PLAN §5.8 keeps filters split
    /// across at least [`policy::MIN_SCAN_PEERS`] peers: with fewer live
    /// peers one would hold the wallet's whole element set, which the
    /// split exists to prevent, so the scan stops with
    /// [`ScanError::TooFewPeersAfterDeath`] (progress intact — the
    /// caller reconnects and resumes). A peer that confirmed everything
    /// it was asked for and only owes tx deliveries is not retired: the
    /// tx re-request path handles it.
    fn retire_dead(&mut self) -> Result<(), ScanError> {
        if self.phase == 3 || self.phase == 4 {
            // The defence/audit is best-effort: a dead pass peer simply
            // stops confirming. Its mask bits move to the surviving
            // pass peers (a PMT from another partition still
            // verifies the same heights); when none survive, `step`'s
            // quiet round abandons the pass — the main scan already
            // finished, and hardening must not stall it. So the dead
            // peer's share is NOT looked at a second time there (nor when
            // one stalls or lags in these passes): best effort, unlike the
            // main passes, where `reassign` scans the share again (P6-X107).
            let pass_peers = if self.phase == 3 {
                &self.defence_peers
            } else {
                &self.audit_peers
            };
            let deads: Vec<usize> = pass_peers
                .iter()
                .copied()
                .filter(|&i| self.banned[i].is_none() && self.peers[i].exhausted())
                .collect();
            for &d in &deads {
                let survivors: Vec<usize> = pass_peers
                    .iter()
                    .copied()
                    .filter(|&i| i != d && self.banned[i].is_none() && !self.peers[i].exhausted())
                    .collect();
                if survivors.is_empty() {
                    break; // no one left to confirm: `step` abandons
                }
                let bit_d = 1u8 << d;
                for (h, mask) in self.mask.iter_mut() {
                    if !self.pass_done.contains(h) && (*mask & bit_d) != 0 {
                        for &s in &survivors {
                            *mask |= 1u8 << s;
                        }
                    }
                }
            }
            // P4F-15 (finding 032): the survivors just took on new
            // debt bits — rebuild the counters from the maps (same as
            // the `reassign` case). Guarded: `retire_dead` runs every
            // step, and the O(heights) walk must stay off the hot path
            // when nobody died.
            if !deads.is_empty() {
                self.rebuild_counters();
            }
            if self.phase == 3 {
                self.defence_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            } else {
                self.audit_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            }
            return Ok(());
        }
        let deads: Vec<usize> = (0..self.peers.len())
            .filter(|&i| self.banned[i].is_none() && self.peers[i].exhausted())
            .filter(|&i| self.owes_confirmation(i))
            .collect();
        for &d in &deads {
            tlog!(
                "TRACE retire peer={d} reason={:?}",
                self.peers[d].failure_reason()
            );
        }
        if deads.is_empty() {
            return Ok(());
        }
        let survivors = self.live_peers();
        if survivors.len() < policy::MIN_SCAN_PEERS {
            // Every dead peer's reported cause (deduped) names what
            // actually killed the session — a bare "peer died" buries it.
            let mut reasons: Vec<String> = Vec::new();
            for &d in &deads {
                if let Some(r) = self.peers[d].failure_reason()
                    && !reasons.contains(&r)
                {
                    reasons.push(r);
                }
            }
            let reason = if reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", reasons.join("; "))
            };
            return Err(ScanError::TooFewPeersAfterDeath {
                peer: deads[0],
                have: survivors.len(),
                min: policy::MIN_SCAN_PEERS,
                reason,
            });
        }
        self.reassign(&deads, &survivors)
    }

    /// Retire peers that stalled without advancing (PLAN §5.3): a
    /// non-banned peer that still owes confirmations and has not
    /// advanced a requested range for [`policy::STALL_SECS`] seconds
    /// loses that range to the survivors — exactly as
    /// [`Self::retire_dead`] retires a dead peer: its share is
    /// re-partitioned across the survivors under a fresh load (one
    /// reload event) and its unfinished heights are asked again.
    /// Slowness is not misbehaviour: the peer is NOT banned — it is
    /// disconnected, with one log line naming it. If retiring would
    /// leave fewer than [`policy::MIN_SCAN_PEERS`] live peers, the
    /// peers are kept and the scan waits (no error path): they may
    /// still advance, and a true death still goes through
    /// [`Self::retire_dead`]. In the defence phase the same rule applies
    /// to the defence peers, whose mask bits move to the surviving
    /// defence peers as in the dead case.
    ///
    /// P6-X167: outside the defence and audit passes the limit is the
    /// caller's ([`Self::set_stall_secs`]: it raises it on a stretch of
    /// heavy blocks); those two passes keep [`policy::STALL_SECS`].
    fn retire_stalled(&mut self) -> Result<(), ScanError> {
        let now = (self.clock)();
        let limit = match self.phase {
            3 | 4 => policy::STALL_SECS,
            _ => self.stall_secs,
        };
        let stalled: Vec<usize> = if self.phase == 3 || self.phase == 4 {
            let pass_peers = if self.phase == 3 {
                &self.defence_peers
            } else {
                &self.audit_peers
            };
            pass_peers
                .iter()
                .copied()
                .filter(|&i| self.banned[i].is_none() && !self.peers[i].exhausted())
                .filter(|&i| self.owes_confirmation(i))
                .filter(|&i| now.saturating_sub(self.last_advance[i]) >= limit)
                .collect()
        } else {
            (0..self.peers.len())
                .filter(|&i| self.banned[i].is_none() && !self.peers[i].exhausted())
                .filter(|&i| self.owes_confirmation(i))
                .filter(|&i| now.saturating_sub(self.last_advance[i]) >= limit)
                .collect()
        };
        if stalled.is_empty() {
            return Ok(());
        }
        if self.phase == 3 || self.phase == 4 {
            // The defence/audit is best-effort: mirror the dead case —
            // move each staller's mask bits to the surviving pass peers
            // (a PMT from another partition still verifies the same
            // heights), drop it from the pass, and disconnect. When
            // none survive, `step`'s quiet round abandons the pass —
            // the main scan already finished, and hardening must not
            // stall it.
            let pass_peers = if self.phase == 3 {
                &self.defence_peers
            } else {
                &self.audit_peers
            };
            for &d in &stalled {
                let survivors: Vec<usize> = pass_peers
                    .iter()
                    .copied()
                    .filter(|&i| {
                        i != d
                            && self.banned[i].is_none()
                            && !self.peers[i].exhausted()
                            && !stalled.contains(&i)
                    })
                    .collect();
                if survivors.is_empty() {
                    break; // no one left to confirm: `step` abandons
                }
                tlog!(
                    "TRACE stall-retire peer={d} stalled_s={} (hardening pass)",
                    now.saturating_sub(self.last_advance[d])
                );
                self.peers[d].disconnect();
                let bit_d = 1u8 << d;
                for (h, mask) in self.mask.iter_mut() {
                    if !self.pass_done.contains(h) && (*mask & bit_d) != 0 {
                        for &s in &survivors {
                            *mask |= 1u8 << s;
                        }
                    }
                }
            }
            // P4F-15 (finding 032): the survivors just took on new
            // debt bits — rebuild the counters from the maps (same as
            // the `reassign` case).
            self.rebuild_counters();
            if self.phase == 3 {
                self.defence_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            } else {
                self.audit_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            }
            return Ok(());
        }
        let survivors = self.live_peers();
        if survivors.len().saturating_sub(stalled.len()) < policy::MIN_SCAN_PEERS {
            // Retiring would leave fewer than MIN_SCAN_PEERS live peers:
            // keep them and wait (PLAN §5.3) — no error path; they may
            // still advance, and a true death still goes through
            // `retire_dead` (which may then stop the scan with
            // TooFewPeersAfterDeath).
            // P6-X107: the live layer may replace them. Not when every
            // live peer is silent: that is the user's own line.
            if survivors.iter().any(|i| !stalled.contains(i)) {
                for &d in &stalled {
                    self.silent_since[d].get_or_insert(now);
                }
            }
            return Ok(());
        }
        let height = self.open.iter().min().copied().unwrap_or(self.tip);
        for &d in &stalled {
            self.slow_retired[d] = Some(true);
            tlog!(
                "TRACE stall-retire peer={d} stalled_s={}",
                now.saturating_sub(self.last_advance[d])
            );
            // One plain stderr line, as for a lag retirement (P6-X107).
            eprintln!("rl-spv retire_stalled: peer={d} height={height}");
            self.peers[d].disconnect();
        }
        // P6-X167: the caller's stall limit grows on a stretch of heavy
        // blocks; it reads where this round retired peers.
        self.stalls.push(height);
        let survivors: Vec<usize> = survivors
            .into_iter()
            .filter(|&i| !stalled.contains(&i))
            .collect();
        self.reassign(&stalled, &survivors)
    }

    /// Retire a peer that lags the group (P6-A2o, PLAN §5.3 companion):
    /// a non-banned peer that still owes confirmations while enough of
    /// the others ([`policy::MIN_SCAN_PEERS`], or every one of them when
    /// there are fewer) have each already confirmed
    /// [`policy::LAG_SHARE_PERCENT`] percent of the heights it owes is
    /// behind the group, not mid round-trip. P6-X107: it used to take
    /// EVERY other peer, so two equally slow peers hid each other and
    /// the scan ran at their pace for good; the peers that are ahead are
    /// as many as a scan needs, so the ones behind are retired together.
    /// This is the dribble hole
    /// [`Self::retire_stalled`] leaves open: a peer that confirms once
    /// every few seconds resets its [`policy::STALL_SECS`] total-silence
    /// clock on every confirmation and never stalls, so its unconfirmed
    /// mask bits would hold each batch open until the caller's
    /// wall-clock guard kills the scan (evidence: P6-A2l). It is
    /// retired exactly like a stalled one: disconnected, not banned
    /// (slowness is not misbehaviour), and its range re-partitioned to
    /// the survivors (one reload event; its batches are re-requested
    /// from them under the existing rules). If retiring would leave
    /// fewer than [`policy::MIN_SCAN_PEERS`] live peers, the peer is
    /// kept and the scan waits (the same too-few rule as
    /// [`Self::retire_stalled`]). In the defence and audit phases the
    /// same rule applies to the pass peers, whose mask bits move to the
    /// surviving pass peers as in the dead case (best-effort: when none
    /// survive, `step`'s quiet round abandons the pass).
    fn retire_lagging(&mut self) -> Result<(), ScanError> {
        let now = (self.clock)();
        // P6-A2o-F1: at most one walk per clock second (see
        // `lag_checked_at`). The marks and `LAG_SECS` count whole seconds,
        // so a mark set or cleared in the next second moves a retirement by
        // at most one second; walking on every step cost O(pass heights).
        if self.lag_checked_at == Some(now) {
            return Ok(());
        }
        self.lag_checked_at = Some(now);
        self.lag_walks += 1;
        // Who confirms what in the current pass — the same scope
        // `retire_stalled` uses (the defence/audit passes are held by
        // their pass peers; the main passes by the live set).
        let scope: Vec<usize> = if self.phase == 3 {
            self.defence_peers.clone()
        } else if self.phase == 4 {
            self.audit_peers.clone()
        } else {
            (0..self.peers.len()).collect()
        };
        // One walk over the open heights: for each peer still owing a
        // confirmation there, count per OTHER peer how many of those
        // heights that one has already confirmed. The denominator
        // is the per-peer `owed` counter mirror (O(1)); debug builds
        // re-derive it in `owes_confirmation` against the same maps.
        //
        // P6-X33: the walk covers `open` (the heights in `mask` not yet in
        // `pass_done` — the batches in flight), NOT `mask`: `mask` keeps
        // every height of the pass, so that walk grew with the scan until
        // it took about a second and every step paid one.
        debug_assert_eq!(
            self.open.len() as u64,
            self.open_heights,
            "open set diverged from the open-height counter"
        );
        self.lag_walk_max = self.lag_walk_max.max(self.open.len() as u64);
        let n = self.peers.len();
        let mut confirmed_by = vec![vec![0u64; n]; n];
        for h in &self.open {
            let Some(mask) = self.mask.get(h) else {
                continue;
            };
            let conf = self.confirmed.get(h).copied().unwrap_or(0);
            for (p, by) in confirmed_by.iter_mut().enumerate() {
                let bit = 1u8 << p;
                if *mask & bit == 0 || conf & bit != 0 {
                    continue;
                }
                let others = *mask & conf;
                for (q, count) in by.iter_mut().enumerate() {
                    *count += u64::from((others >> q) & 1);
                }
            }
        }
        // Update each scoped peer's lag mark: set when it stands behind
        // the group's share, cleared when it catches back up. The mark
        // is NOT touched by a confirmation in between — that is what
        // keeps a dribbler's mark alive across its trickles.
        let live: Vec<usize> = scope
            .iter()
            .copied()
            .filter(|&p| self.banned[p].is_none() && !self.peers[p].exhausted())
            .collect();
        for &p in &live {
            let owed = self.owed[p];
            let others = live.len() - 1;
            let ahead = live
                .iter()
                .filter(|&&q| {
                    q != p
                        && confirmed_by[p][q].saturating_mul(100)
                            >= owed.saturating_mul(policy::LAG_SHARE_PERCENT as u64)
                })
                .count();
            let behind = owed > 0 && others > 0 && ahead >= policy::MIN_SCAN_PEERS.min(others);
            match (behind, self.lagging_since[p]) {
                (true, None) => self.lagging_since[p] = Some(now),
                (false, Some(_)) => self.lagging_since[p] = None,
                _ => {}
            }
        }
        if self.phase == 0 {
            self.note_held(&live, now);
        }
        let lagging: Vec<usize> = live
            .iter()
            .copied()
            .filter(|&p| {
                let since = self.lagging_since[p].unwrap_or(now);
                let lags = now.saturating_sub(since);
                lags >= 2 * policy::LAG_SECS || lags >= policy::LAG_SECS && !self.replaceable(p)
            })
            .collect();
        if lagging.is_empty() {
            return Ok(());
        }
        if self.phase == 3 || self.phase == 4 {
            // The defence/audit is best-effort: mirror the dead case —
            // move each laggard's mask bits to the surviving pass peers
            // (a PMT from another partition still verifies the same
            // heights), drop it from the pass, and disconnect. When
            // none survive, `step`'s quiet round abandons the pass —
            // the main scan already finished, and hardening must not
            // stall it.
            let pass_peers = if self.phase == 3 {
                &self.defence_peers
            } else {
                &self.audit_peers
            };
            for &d in &lagging {
                let survivors: Vec<usize> = pass_peers
                    .iter()
                    .copied()
                    .filter(|&i| {
                        i != d
                            && self.banned[i].is_none()
                            && !self.peers[i].exhausted()
                            && !lagging.contains(&i)
                    })
                    .collect();
                if survivors.is_empty() {
                    break; // no one left to confirm: `step` abandons
                }
                tlog!(
                    "TRACE lag-retire peer={d} lagging_s={} (hardening pass)",
                    self.lagging_since[d]
                        .map(|t| now.saturating_sub(t))
                        .unwrap_or(0)
                );
                self.peers[d].disconnect();
                let bit_d = 1u8 << d;
                for (h, mask) in self.mask.iter_mut() {
                    if !self.pass_done.contains(h) && (*mask & bit_d) != 0 {
                        for &s in &survivors {
                            *mask |= 1u8 << s;
                        }
                    }
                }
            }
            // P4F-15 (finding 032): the survivors just took on new
            // debt bits — rebuild the counters from the maps (same as
            // the `reassign` case); the rebuild also resets the lag
            // marks under the new debt.
            self.rebuild_counters();
            if self.phase == 3 {
                self.defence_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            } else {
                self.audit_peers
                    .retain(|&i| !(self.banned[i].is_some() || self.peers[i].exhausted()));
            }
            return Ok(());
        }
        let survivors = self.live_peers();
        if survivors.len().saturating_sub(lagging.len()) < policy::MIN_SCAN_PEERS {
            // Retiring would leave fewer than MIN_SCAN_PEERS live
            // peers: keep them and wait (PLAN §5.3) — no error path;
            // they may still advance, and a true death still goes
            // through `retire_dead` (which may then stop the scan with
            // TooFewPeersAfterDeath).
            return Ok(());
        }
        let far: Vec<bool> = lagging.iter().map(|&d| self.far_slower(d)).collect();
        for (&d, far) in lagging.iter().zip(far) {
            self.slow_retired[d] = Some(far);
            tlog!(
                "TRACE lag-retire peer={d} lagging_s={}",
                self.lagging_since[d]
                    .map(|t| now.saturating_sub(t))
                    .unwrap_or(0)
            );
            // One plain stderr line per main-pass lag retirement — the
            // peer index and the open batch's frontier height — so a
            // long sync's log shows when and where the group retired a
            // laggard (P6-A2o measurement; neither value is a secret).
            eprintln!(
                "rl-spv retire_lagging: peer={d} height={}",
                self.open.iter().min().copied().unwrap_or(self.tip)
            );
            self.peers[d].disconnect();
        }
        let survivors: Vec<usize> = survivors
            .into_iter()
            .filter(|&i| !lagging.contains(&i))
            .collect();
        self.reassign(&lagging, &survivors)
    }

    /// Record that peer `i` just advanced a height it owes (a verified
    /// merkleblock, or a tx/notfound settling an owed txid): reset its
    /// PLAN §5.3 stall clock.
    fn note_advance(&mut self, i: usize) {
        self.last_advance[i] = (self.clock)();
        self.silent_since[i] = None;
    }

    /// P6-X107: which live peers hold the main pass up, one sample per clock
    /// second. [`Self::retire_lagging`] needs [`policy::MIN_SCAN_PEERS`]
    /// peers that are ahead, so it cannot help a scan with ONE good peer:
    /// the slow ones hide each other, or the floor keeps them. Here a peer
    /// is measured against the fastest one alone: while that one owes
    /// nothing (its whole window is confirmed) and this one still owes, it
    /// waits for this one. A peer it waits for three seconds out of four,
    /// adding up to [`policy::LAG_SECS`] more than the rest, is several times
    /// slower than the fastest — a RELATIVE rule, with no block rate in it:
    /// peers that are all slow (a slow line, Tor) do not wait for each
    /// other. Nothing is retired here; [`Self::held_peers`] reports it.
    fn note_held(&mut self, live: &[usize], now: u32) {
        let waiting = live.iter().any(|&q| self.owed[q] == 0);
        for &p in live {
            if waiting && self.owed[p] > 0 {
                self.waited_for[p] = (self.waited_for[p] + 1).min(policy::LAG_SECS);
                if self.waited_for[p] == policy::LAG_SECS {
                    self.held_since[p].get_or_insert(now);
                }
            } else {
                self.waited_for[p] = self.waited_for[p].saturating_sub(3);
                if self.waited_for[p] == 0 {
                    self.held_since[p] = None;
                }
            }
        }
    }

    /// P6-X107: the heights (`from + 1 ..= to`) that all of `live` served
    /// under the current load. Peers are only compared over the same heights:
    /// some stretches of the chain take several times as long as others, and
    /// a fast peer is up to a window ahead.
    fn same_heights(&self, live: &[usize]) -> Option<(u64, u64)> {
        let (mut from, mut to) = (0, u64::MAX);
        for &q in live {
            let ends = &self.pace[q].ends;
            from = from.max(ends.front()?.0);
            to = to.min(ends.back()?.0);
        }
        (from < to).then_some((from, to))
    }

    /// P6-X107: whether peer `p` serves `heights` less than half as fast as
    /// the second-fastest of `live`.
    fn trails(&self, p: usize, live: &[usize], heights: (u64, u64)) -> bool {
        let needed = |q: usize| self.pace[q].needed(heights);
        let mut ms: Vec<u64> = live.iter().filter_map(|&q| needed(q)).collect();
        ms.sort_unstable();
        match (ms.get(1), needed(p)) {
            (Some(second), Some(mine)) => mine > 2 * second,
            _ => false,
        }
    }

    /// P6-X107: the live peers that serve less than half as fast as the
    /// second-fastest one, the slowest first, and what they serve (blocks in
    /// 1,000 s). Judged over the last heights they owed for
    /// [`policy::LAG_SECS`], three batches or more. Empty outside the main
    /// pass.
    #[must_use]
    pub fn trailing_peers(&self) -> Vec<(usize, u64)> {
        let live = self.live_peers();
        let Some((first, to)) = self.same_heights(&live).filter(|_| self.in_main_pass()) else {
            return Vec::new();
        };
        let judge = |p: usize| {
            let mut ends = self.pace[p].ends.iter().rev();
            let (_, end) = ends.find(|(h, _)| *h == to)?;
            let enough = |(h, ms): &&(u64, u64)| {
                h + 3 * BATCH_SIZE <= to && ms + u64::from(policy::LAG_SECS) * 1000 <= *end
            };
            let (from, ms) = ends.find(enough).filter(|(h, _)| *h >= first)?;
            let heights = (*from, to);
            let trails = self.trails(p, &live, heights);
            trails.then(|| (p, pace_rate(heights, end - ms)))
        };
        let mut trailing: Vec<(usize, u64)> = live.iter().filter_map(|&p| judge(p)).collect();
        trailing.sort_by_key(|(_, rate)| *rate);
        trailing
    }

    /// P6-X107: whether peer `p` serves less than a fifth of the median of
    /// the live peers. One without a pace yet (since the last re-partition)
    /// says nothing, about itself or the others.
    #[must_use]
    pub fn far_slower(&self, p: usize) -> bool {
        let mut live = self.live_peers();
        live.retain(|&q| self.pace[q].ends.len() > 1);
        let heights = self.same_heights(&live);
        let Some(heights) = heights.filter(|_| live.contains(&p)) else {
            return false;
        };
        let rate = |q: usize| Some(pace_rate(heights, self.pace[q].needed(heights)?));
        let mut rates: Vec<u64> = live.iter().filter_map(|&q| rate(q)).collect();
        let median = super::speed::median(&mut rates);
        rate(p).is_none_or(|mine| mine * 5 < median)
    }

    /// P6-X107: what the fastest peer that the caller has in reserve serves
    /// (blocks in 1,000 s); 0: there is none.
    pub(crate) fn set_reserve(&mut self, rate: u64) {
        self.reserve = rate;
    }

    /// P6-X107: whether the caller is likely to replace peer `p` (see
    /// [`Self::trailing_peers`]), so its lag may stand longer, until enough
    /// is known and a batch boundary comes. Not near the end, where the
    /// caller keeps its peers.
    fn replaceable(&self, p: usize) -> bool {
        let near_end = || {
            let next = self.open.iter().min();
            next.is_none_or(|h| h + DEFENSE_WINDOW > self.tip)
        };
        if self.phase != 0 || self.reserve == 0 || near_end() {
            return false;
        }
        let live = self.live_peers();
        let Some(heights) = self.same_heights(&live) else {
            return false;
        };
        let ms = self.pace[p].needed(heights);
        self.trails(p, &live, heights)
            && ms.is_some_and(|ms| outdone(pace_rate(heights, ms), self.reserve))
    }

    /// P6-X107: the live peers that hold the main pass up but stay (see
    /// `note_held` and `retire_stalled`): the caller, which
    /// knows other peers, may replace them. Empty outside the main pass.
    #[must_use]
    pub fn held_peers(&self) -> Vec<HeldPeer> {
        if !self.in_main_pass() {
            return Vec::new();
        }
        self.live_peers()
            .into_iter()
            .filter_map(|peer| {
                let silent = self.silent_since[peer];
                let since = [silent, self.held_since[peer]]
                    .into_iter()
                    .flatten()
                    .min()?;
                Some(HeldPeer {
                    peer,
                    since,
                    silent: silent.is_some(),
                })
            })
            .collect()
    }

    /// P6-X107: the peers retired in the main pass for a stall or a lag, and
    /// whether they were far slower than the rest (a stalled one is).
    #[must_use]
    pub fn slow_retired(&self) -> Vec<(usize, bool)> {
        (0..self.peers.len())
            .filter_map(|i| Some((i, self.slow_retired[i]?)))
            .collect()
    }

    /// P6-X167: how many seconds a peer may go without advancing before it
    /// is retired outside the defence and audit passes (see
    /// [`Self::retire_stalled`]).
    pub(crate) fn stall_secs(&self) -> u32 {
        self.stall_secs
    }

    /// P6-X167: the caller raises (or lowers back) the stall limit of
    /// [`Self::retire_stalled`] outside the defence and audit passes;
    /// [`policy::STALL_SECS`] until it does.
    pub(crate) fn set_stall_secs(&mut self, secs: u32) {
        self.stall_secs = secs;
    }

    /// P6-X167: the height of each round of stall retirements since the last
    /// call (the height the `retire_stalled` line names), oldest first.
    pub(crate) fn take_stalls(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.stalls)
    }

    /// P6-X107: whether a silent peer holds the main pass up (cheap: the
    /// live layer asks at every step).
    pub(crate) fn has_silent(&self) -> bool {
        self.in_main_pass() && self.silent_since.iter().any(Option::is_some)
    }

    /// P6-X107-f1: the caller was busy for `secs` seconds and read nothing
    /// from the peers: no stall clock counts them.
    pub(crate) fn not_polled(&mut self, secs: u32) {
        for t in &mut self.last_advance {
            *t = t.saturating_add(secs);
        }
    }

    /// P6-X107: whether the main pass (pass 1) is in flight.
    #[must_use]
    pub fn in_main_pass(&self) -> bool {
        self.phase == 0 && !self.done
    }

    /// P6-X107: the scan's upper bound.
    pub(crate) fn tip(&self) -> u64 {
        self.tip
    }

    /// P6-X157-f1: the highest height any pass has requested so far (0
    /// before the first request). A block above it was never asked for.
    pub(crate) fn reach(&self) -> u64 {
        self.reach
    }

    /// P6-X107: the scan's clock.
    pub(crate) fn now(&self) -> u32 {
        (self.clock)()
    }

    /// P6-X107: the scan's stop/pause control (shared tokens).
    pub(crate) fn control(&self) -> ScanControl {
        self.control.clone()
    }

    /// Record that peer `i`, which owed nothing until now, begins to owe
    /// confirmations (P6-X107): its PLAN §5.3 stall clock starts here. A
    /// peer that owes all the time never passes here, so a silent one is
    /// still retired [`policy::STALL_SECS`] seconds after it stopped.
    fn note_owing(&mut self, i: usize) {
        self.last_advance[i] = (self.clock)();
        let now = self.now_ms();
        self.pace[i].owes(true, now);
    }

    /// Record that peer `i` confirmed `height` (P6-X107, see [`Pace`]).
    fn note_served(&mut self, i: usize, height: u64) {
        let owes = self.owed[i] > 0;
        let step = height.is_multiple_of(PACE_STEP);
        if owes && !step {
            return;
        }
        let now = self.now_ms();
        let pace = &mut self.pace[i];
        pace.owes(owes, now);
        if step && pace.ends.back().is_none_or(|(last, _)| *last < height) {
            pace.ends.push_back((height, pace.owed_ms));
            if pace.ends.len() > PACE_STEPS {
                pace.ends.pop_front();
            }
        }
    }

    /// Whether peer `i` still owes a confirmation: some not-yet-scanned
    /// height carries its mask bit without its confirmation bit.
    /// P4F-15 (finding 032): the per-peer `owed` counter answers in
    /// O(1); debug builds re-derive the answer from the maps and assert
    /// the counters agree (the transition safety net).
    fn owes_confirmation(&self, i: usize) -> bool {
        let owed = self.owed.get(i).is_some_and(|&c| c > 0);
        #[cfg(debug_assertions)]
        {
            let bit = 1u8 << i;
            let map = self.mask.iter().any(|(h, mask)| {
                !self.pass_done.contains(h)
                    && (mask & bit) != 0
                    && self.confirmed.get(h).is_none_or(|c| (c & bit) == 0)
            });
            debug_assert_eq!(owed, map, "owed counter diverged for peer {i}");
        }
        owed
    }

    /// Process one `merkleblock` from peer `p`: verify header + PMT,
    /// record the confirmation, register matched txids.
    fn handle_merkle_block(
        &mut self,
        p: usize,
        mb: rl_p2p::MerkleBlock,
        sink: &mut impl ScanSink,
    ) -> Result<(), ScanError> {
        // 1. The payload header must decode.
        let mut d = Decoder::new(&mb.header);
        let Ok(hdr) = BlockHeader::decode(&mut d) else {
            return self.ban(p, BadData::MalformedMessage);
        };
        // 2. It must be one of the heights we asked this peer for (its
        //    hash equals our stored header at that height).
        let Some(height) = self.inflight_height(p, &hdr.hash()) else {
            return self.ban(p, BadData::MalformedMessage);
        };
        let Some(stored) = self.headers.header_at(height) else {
            return self.ban(p, BadData::MalformedMessage);
        };
        // 3. The PMT must extract cleanly and reproduce the stored
        //    merkle root (the proof the txids ride on).
        let Ok(prim) = decode_pmt(&mb.mtree) else {
            return self.ban(p, BadData::InvalidPmt);
        };
        let Ok(matches) = prim.extract_matches() else {
            return self.ban(p, BadData::InvalidPmt);
        };
        if matches.root != stored.merkle_root {
            return self.ban(p, BadData::InvalidPmt);
        }

        // 4. Record the confirmation under the current load — and mark
        //    the advance (PLAN §5.3): this peer just confirmed a height
        //    it owes, so its stall clock resets. An answer asked for before
        //    a re-partition is an advance too, but no confirmation: its
        //    filter did not hold the share that moved (P6-X107).
        let bit = 1u8 << p;
        let mut served = true;
        if !self.take_stale_answer(p, height) {
            let old_conf = *self.confirmed.entry(height).or_insert(0);
            served = old_conf & bit == 0;
            if served {
                // P4F-15 (finding 032): the counters move with the bit.
                let m = self.mask.get(&height).copied().unwrap_or(0);
                if m & bit != 0 && !self.pass_done.contains(&height) {
                    self.owed[p] = self.owed[p].saturating_sub(1);
                    if let Some(b) = self.batch_index(height)
                        && (old_conf & m) != m
                        && ((old_conf | bit) & m) == m
                    {
                        self.batch_done[b] += 1;
                    }
                }
            }
            *self.confirmed.entry(height).or_insert(0) |= bit;
        }
        self.note_advance(p);
        if served {
            self.note_served(p, height);
        }

        // 5. Register the matched txids we are owed.
        tlog!(
            "TRACE pmt peer={p} height={height} phase={} n={}",
            self.phase,
            matches.txids.len()
        );
        for txid in &matches.txids {
            match self.expected.get(txid) {
                Some(e) if e.height == height && !e.delivered => {
                    tlog!("TRACE pmt-relist peer={p} height={height} txid={txid}");
                    // Already owed (a decoy false positive in a second
                    // peer's share): this peer owes a copy too.
                    if !self.owes_tx(p, txid) {
                        self.pending_from
                            .entry(p)
                            .or_default()
                            .push((*txid, self.polled_ms));
                    }
                }
                Some(e) => {
                    tlog!(
                        "TRACE pmt-already peer={p} height={height} txid={txid} exp_h={} delivered={} req={:?}",
                        e.height,
                        e.delivered,
                        e.requeued
                    );
                    // already delivered, or listed at another height — ignore
                }
                None => {
                    tlog!("TRACE pmt-new peer={p} height={height} txid={txid}");
                    // New to THIS pass: in the audit pass the first
                    // answer's PMTs never listed it — a stripped-proof
                    // candidate, adjudicated when the full tx arrives.
                    if self.phase == 4 {
                        self.audit_new.insert(*txid);
                    }
                    self.expected.insert(
                        *txid,
                        Expectation {
                            height,
                            block_hash: stored.hash(),
                            delivered: false,
                            requeued: None,
                            withheld: false,
                        },
                    );
                    *self.remaining.entry(height).or_insert(0) += 1;
                    self.pending_from
                        .entry(p)
                        .or_default()
                        .push((*txid, self.polled_ms));
                }
            }
        }

        // Missing-tx defence (PLAN §5.8, P3-A4-10, P3-A4-12): a peer
        // holding the defence load matched a txid the main scan never
        // delivered. Whether that is a real disagreement is decided
        // when the full tx arrives — a bloom false positive is
        // harmless and, because false positives differ per filter,
        // would warn on every ordinary scan if judged here. Record the
        // debt; `handle_tx` warns (and queues the extra pass) only if
        // the tx touches watched material. Only `defence_peers` count:
        // a peer that connected mid-pass holds no defence filter, so
        // its stale PMT can carry nothing new (every one of its txids
        // is already delivered) — the gate makes that explicit.
        if self.phase == 3 && self.defence_peers.contains(&p) {
            for txid in &matches.txids {
                if !self.delivered.contains(txid) {
                    self.defence_owed.insert(*txid);
                }
            }
        }

        self.complete_if_done(height, sink);
        self.maybe_release()
    }

    /// The height peer `p` was asked for whose block has `hash`.
    fn inflight_height(&self, p: usize, hash: &Hash256) -> Option<u64> {
        self.inflight[p]
            .iter()
            .find_map(|b| b.by_hash.get(hash).copied())
    }

    /// Is peer `p`'s answer for `height` one it was asked for before the
    /// last re-partition ([`Self::reassign`])? Counts it off.
    fn take_stale_answer(&mut self, p: usize, height: u64) -> bool {
        let stale = &mut self.stale_answers[p];
        let Some(n) = stale.get_mut(&height) else {
            return false;
        };
        *n -= 1;
        if *n == 0 {
            stale.remove(&height);
        }
        true
    }

    /// Process one full `tx` from peer `p`.
    fn handle_tx(
        &mut self,
        p: usize,
        tx: RawTx,
        sink: &mut impl ScanSink,
    ) -> Result<(), ScanError> {
        // P6-X162: the id is computed here only for callers that carried
        // no id (test peers, cold paths); the wire path uses
        // [`Self::handle_tx_id`] with the id hashed once on arrival.
        let txid = tx.txid();
        self.handle_tx_id(p, tx, txid, sink)
    }

    /// A delivered full tx whose id was computed once on its wire bytes
    /// ([`ScanMessage::TxWithId`] — P6-X162).
    fn handle_tx_id(
        &mut self,
        p: usize,
        tx: RawTx,
        txid: Txid,
        sink: &mut impl ScanSink,
    ) -> Result<(), ScanError> {
        // The id travels BESIDE the tx, never cached inside it: in debug
        // builds prove it still belongs to this body (an id can never be
        // stale for a different body).
        debug_assert_eq!(txid, tx.txid(), "carried txid must match the body");
        let (height, block_hash, delivered, withheld) = match self.expected.get(&txid) {
            Some(e) => (e.height, e.block_hash, e.delivered, e.withheld),
            // An unsolicited tx (no verified PMT match) is relay noise,
            // not bad data: a fresh peer gets an initial broadcast burst.
            // Drop it — it is never delivered, so it cannot hurt the
            // wallet, and it proves nothing we can verify. "Bad data →
            // ban" stays for what we can check (forged proofs, …).
            None => {
                tlog!("TRACE tx-unsolicited peer={p} txid={txid}");
                self.unsolicited_tx += 1;
                return Ok(());
            }
        };
        if delivered {
            tlog!("TRACE tx-dup peer={p} txid={txid}");
            return Ok(()); // duplicate from a second peer — first delivery wins
        }
        if let Some(e) = self.expected.get_mut(&txid) {
            e.delivered = true;
        }
        self.delivered.insert(txid);
        self.delivered_by.insert(txid, p);
        // A genuine delivery of an owed txid — advance (PLAN §5.3).
        // Duplicates and unsolicited relay noise returned above never
        // reach this point.
        self.note_advance(p);
        if withheld {
            // P6-X120: it came after all. `mark_withheld` has counted it off
            // at its height, and another tx there may still be owed. An entry
            // the caller took with a closed batch stays the caller's.
            self.withheld.retain(|(t, _)| *t != txid);
        } else if let Some(c) = self.remaining.get_mut(&height) {
            *c = c.saturating_sub(1);
        }
        if let Some(v) = self.pending_from.get_mut(&p) {
            v.retain(|(t, _)| *t != txid);
        }
        tlog!("TRACE tx-delivered peer={p} txid={txid} height={height}");
        // A delivered tx that pays a watched hash160 mints a new outpoint
        // (PLAN §5.8): `filteradd` its 36 wire bytes to the one peer whose
        // current-load share holds it (P4-A2-3) so later spends of it are
        // caught by its filter, and record the outpoint — if pass 1 minted
        // anything, pass 2 rescans from the lowest mint height with them
        // in the filter (P3-A4-4C).
        let mints = watched_outpoint_values(&tx, &self.watch);
        if !mints.is_empty() {
            // Record ALL of `mints` in the minted record, exactly as on
            // main: `begin_second_pass` replaces the watch's outpoints
            // with `minted`, so an already-watched outpoint a
            // re-delivered receive re-mints must stay in it — otherwise,
            // once any NEW outpoint mints in the session, pass 2 (and
            // the defence and audit loads after it) drop every
            // already-watched outpoint from `watch` and
            // `watch_outpoints_set`, and the missing-tx defence and the
            // audit stop seeing spends of the wallet's unspent coins
            // (X64a review F1).
            for m in &mints {
                if self.minted_set.insert(*m) {
                    self.minted.push(*m);
                }
            }
            // P6-X64a (4a): but only an outpoint that is NOT already in
            // the watch "mints": it alone arms the second pass and
            // `filteradd`s. An already-watched outpoint is in every
            // filter load since the session start (or, if it joined
            // through `extend_watch`, is covered by the growth rescan),
            // so its spends are matched by the running pass — and
            // re-minting it would arm a redundant whole-range second
            // pass (X64-DIAG 4a: rl-core's second pass re-delivers
            // every booked receive, and each re-delivery used to
            // "mint" again and rescan the chain).
            let new_mints: Vec<OutPoint> = mints
                .iter()
                .filter(|m| !self.watch_outpoints_set.contains(m))
                .copied()
                .collect();
            if !new_mints.is_empty() {
                tlog!(
                    "TRACE mint txid={txid} height={height} phase={} mints={}",
                    self.phase,
                    new_mints.len()
                );
                for m in &new_mints {
                    tlog!("TRACE mint-outpoint txid={txid} out={m:?}");
                }
                self.mint_height = Some(self.mint_height.map_or(height, |m| m.min(height)));
                // P4-A2-3 (Fable F25): the NEW minted outpoints go by
                // `filteradd` to the ONE peer whose current-load share
                // holds each one — never to every live peer (see
                // `send_to_share_peers`). The wire bytes are the same
                // layout `watched_outpoints` writes (`outpoint_bytes`).
                let adds: Vec<Vec<u8>> = new_mints
                    .iter()
                    .map(|m| outpoint_bytes(m).to_vec())
                    .collect();
                if !adds.is_empty() {
                    self.send_to_share_peers(&adds, false)?;
                }
            }
        }
        // Does this tx touch watched material? (P3-A4-10: the defence
        // adjudication below needs it before `tx` moves into the event.)
        // A re-delivered receive still TOUCHES the watch — it pays a
        // watched hash160 — even when its outpoint is already in it
        // (P6-X64a (4a) only stops the redundant MINT, not the touch).
        // P6-X157: and a spend whose scriptSig carries a watched pubkey (the
        // element it matched by when its coin's outpoint was not in the
        // filter yet).
        let spent_keys: Vec<&[u8]> = tx
            .inputs
            .iter()
            .flat_map(|i| script_pushes(&i.script_sig))
            .filter(|d| policy::is_pubkey_len(d.len()) && self.watch_pubkeys_set.contains(*d))
            .collect();
        let touches_watch = !mints.is_empty()
            || !spent_keys.is_empty()
            || tx.inputs.iter().any(|i| {
                self.watch_outpoints_set.contains(&i.prev_out)
                    || self.minted_set.contains(&i.prev_out)
            });
        // The watch elements this tx touches (wire bytes), computed
        // before `tx` moves: the audit adjudication below attributes a
        // withheld match to the MAIN pass's holder of each element
        // (P4F-14, finding 023).
        let audit_elems: Vec<Vec<u8>> = if touches_watch {
            let mut elems = Vec::new();
            for o in &tx.outputs {
                if let Some(h) = p2pkh_hash160(&o.script)
                    && self.watch_hash160s_set.contains(&h)
                {
                    elems.push(h.as_bytes().to_vec());
                }
            }
            for i in &tx.inputs {
                // P6-X168-R C3: a keyed outpoint sat in no main-pass
                // filter, so it has no holder to blame; the spend's pubkey
                // push (in `spent_keys`) names the peer that held it.
                if self.watch.keyed.contains(&i.prev_out) {
                    continue;
                }
                if self.watch_outpoints_set.contains(&i.prev_out)
                    || self.minted_set.contains(&i.prev_out)
                {
                    elems.push(outpoint_bytes(&i.prev_out).to_vec());
                }
            }
            elems.extend(spent_keys.iter().map(|d| d.to_vec()));
            elems
        } else {
            Vec::new()
        };
        sink.event(ScanEvent::Tx {
            tx,
            height,
            block_hash,
            txid,
        });
        // Defence adjudication (PLAN §5.8, P3-A4-10, P3-A4-12): peer
        // `p`'s fresh PMT matched this txid, but the main scan never
        // delivered it. Judge by the full tx — a disagreement only if it
        // touches watched material (pays a watched script, or spends a
        // watched or minted outpoint): then warn once per txid and queue
        // ONE more pass of the same kind (fresh partition, all live
        // peers) to run when this pass ends — no peer is left to be a
        // "third", and starting it here would clear the expectation and
        // confirmation state this call is still using (`begin_rescan`).
        // At most once per scan. Anything else is a bloom false
        // positive: count it and move on.
        if self.phase == 3 && self.defence_owed.remove(&txid) {
            if touches_watch {
                if self.warned.insert(txid) {
                    sink.event(ScanEvent::Warning {
                        message: format!(
                            "defence: peer {p} matched txid {txid} at height {height}, which touches watched material — the main scan never delivered it",
                        ),
                    });
                }
                if !self.third_pending && !self.third_used {
                    self.third_pending = true;
                    tlog!("TRACE defence-third-pending txid={txid}");
                }
            } else {
                self.defence_fp += 1;
            }
        }
        // Audit adjudication (P4F-14, finding 023, option 2): a tx
        // delivered in the audit pass that the first answer's PMTs never
        // listed is a stripped proof (`audit_new`) — judged by the full
        // tx exactly as the defence judges its disagreements: a real
        // catch only if it touches watched material (otherwise a bloom
        // false positive, counted). The catch is attributed to the MAIN
        // pass's holder of each touched element (the first answer's
        // load), and its batch joins `rescan_batches` for the post-ban
        // rescan. A txid the first answer LISTED but never delivered is
        // deliberately NOT judged here: a PMT lists every filter match,
        // including false positives the peer may honestly not serve (see
        // `apply_audit_verdicts`).
        if self.phase == 4 {
            let mut listed_later = false;
            self.audit_new.retain(|t| {
                if *t == txid {
                    listed_later = true;
                    false
                } else {
                    true
                }
            });
            if listed_later {
                if touches_watch {
                    let batch = self.main_batch_of(height);
                    for elem in &audit_elems {
                        if let Some(h) = self.main_holder(elem) {
                            self.note_audit_catch(h, txid, batch, sink);
                        }
                    }
                } else {
                    self.audit_fp += 1;
                }
            }
        }
        self.complete_if_done(height, sink);
        Ok(())
    }

    /// Resolve a matched txid peer `from` will not deliver: `notfound`
    /// (explicit) or the peer going dry (implicit), see [`Lost`]. One
    /// re-request from another peer; a second miss records the tx as
    /// withheld.
    fn resolve_lost(
        &mut self,
        from: usize,
        txid: Hash256,
        how: Lost,
        sink: &mut impl ScanSink,
    ) -> Result<bool, ScanError> {
        if !self.owes_tx(from, &txid) {
            tlog!("TRACE notfound-unsolicited peer={from} txid={txid}");
            return Ok(false); // unsolicited notfound — ignore
        }
        if let Some(v) = self.pending_from.get_mut(&from) {
            v.retain(|(t, _)| *t != txid);
        }
        let (height, delivered, withheld, requeued) = match self.expected.get(&txid) {
            Some(e) => (e.height, e.delivered, e.withheld, e.requeued),
            None => return Ok(false),
        };
        // The flag, not the list: the list is emptied when a batch closes,
        // and a second give-up would count the height down twice.
        if delivered || withheld {
            tlog!("TRACE notfound-already peer={from} txid={txid} height={height}");
            return Ok(false);
        }
        // A genuine settlement of an owed txid — advance (PLAN §5.3):
        // whatever happens next (re-request or withhold), this peer is
        // done with it. P6-X120: not when its time ran out, for it said
        // nothing.
        if how != Lost::Late {
            self.note_advance(from);
        }
        if let Some(to) = requeued {
            // P6-X120: two peers listed it, and the re-request has its own
            // time.
            if how != Lost::NotFound && to != from && self.in_time(to, &txid) {
                return Ok(false);
            }
            // Second peer also withheld it: record for the missing-tx
            // defence (re-scan with every live peer).
            self.mark_withheld(txid, height, sink);
        } else {
            // Re-request from another live peer. A candidate that turns
            // out dead on the send is skipped (it will be retired) and
            // the walk continues; only a successful hand-off moves the
            // obligation. No live peer left → withhold.
            let mut exclude = from;
            let mut asked = false;
            while let Some(to) = self.pick_peer(exclude) {
                match self.peers[to].request_txs(std::slice::from_ref(&txid)) {
                    Ok(()) => {
                        if let Some(e) = self.expected.get_mut(&txid) {
                            e.requeued = Some(to);
                        }
                        // P6-X120: its time starts now, also when it had
                        // listed the tx itself. Its stall clock does too, as
                        // when an empty inbox settled a re-request at once.
                        let owed = self.pending_from.entry(to).or_default();
                        owed.retain(|(t, _)| *t != txid);
                        owed.push((txid, self.polled_ms));
                        self.note_advance(to);
                        asked = true;
                        tlog!("TRACE requeue txid={txid} from={from} to={to}");
                        break;
                    }
                    Err(PeerError::Dead(_)) => {
                        exclude = to;
                    }
                    Err(e) => return Err(ScanError::from(e)),
                }
            }
            if !asked {
                self.mark_withheld(txid, height, sink);
            }
        }
        Ok(true)
    }

    /// Whether peer `p` still owes `txid`.
    fn owes_tx(&self, p: usize, txid: &Hash256) -> bool {
        self.pending_from
            .get(&p)
            .is_some_and(|v| v.iter().any(|(t, _)| t == txid))
    }

    /// P6-X120: whether peer `p` owes `txid` and still has time for it.
    fn in_time(&self, p: usize, txid: &Hash256) -> bool {
        let owed = self.pending_from.get(&p).into_iter().flatten();
        !self.gone(p)
            && owed
                .filter(|(t, _)| t == txid)
                .any(|(_, since)| self.polled_ms < since + TX_GRACE_MS)
    }

    /// Whether nothing more comes from peer `p`: its session is dead, or its
    /// script is at its end.
    fn gone(&self, p: usize) -> bool {
        self.peers[p].exhausted() || self.peers[p].dead()
    }

    /// Pick the first non-banned, non-DEAD peer other than `exclude`.
    /// A drained (but live) peer is fine to ask: the request is a
    /// no-op and its staying dry records the miss. A dead session must
    /// not be asked at all — the send would hard-fail and abort the
    /// scan. In the missing-tx defence (phase 3) the pool is restricted
    /// to the peers holding the defence load (`defence_peers`): a peer
    /// that connected mid-pass holds no element of the defence's fresh
    /// partition, so re-requesting it would stall the height forever
    /// (a filter peer never exhausts).
    fn pick_peer(&self, exclude: usize) -> Option<usize> {
        let in_defence = |j: usize| self.phase != 3 || self.defence_peers.contains(&j);
        (0..self.peers.len()).find(|&j| {
            j != exclude && in_defence(j) && self.banned[j].is_none() && !self.peers[j].dead()
        })
    }

    /// Peer `i` has no pending message: whatever it still owes is lost —
    /// re-request (or withhold) each of those txids. P6-X120: the next frame
    /// of a live session may come any moment, so only what it has owed for
    /// [`TX_GRACE_MS`] is lost. The rest stays pending and its heights open.
    fn flush_dry_peer(&mut self, i: usize, sink: &mut impl ScanSink) -> Result<bool, ScanError> {
        let Some(owed) = self.pending_from.get(&i).filter(|v| !v.is_empty()) else {
            return Ok(false);
        };
        let how = if self.gone(i) { Lost::Gone } else { Lost::Late };
        let lost: Vec<Hash256> = owed
            .iter()
            .filter(|(_, since)| how == Lost::Gone || self.polled_ms >= since + TX_GRACE_MS)
            .map(|(txid, _)| *txid)
            .collect();
        if !lost.is_empty() {
            tlog!("TRACE flush-dry peer={i} pending={}", lost.len());
            for txid in &lost {
                tlog!("TRACE flush-dry-txid peer={i} txid={txid}");
            }
        }
        let mut acted = false;
        for txid in lost {
            acted |= self.resolve_lost(i, txid, how, sink)?;
        }
        Ok(acted)
    }

    /// Record a tx no peer delivered; it may complete its height.
    fn mark_withheld(&mut self, txid: Hash256, height: u64, sink: &mut impl ScanSink) {
        tlog!(
            "TRACE WITHHELD txid={txid} height={height} phase={}",
            self.phase
        );
        if let Some(c) = self.remaining.get_mut(&height) {
            *c = c.saturating_sub(1);
        }
        self.withheld.push((txid, height));
        if let Some(e) = self.expected.get_mut(&txid) {
            e.withheld = true;
        }
        // The defence debt is settled (the tx is gone, not merely
        // undelivered) — no later copy can re-trigger the adjudication.
        self.defence_owed.remove(&txid);
        self.complete_if_done(height, sink);
    }

    /// Emit [`ScanEvent::Progress`] for `height` once every required peer
    /// has confirmed it and all its matched txs are delivered/withheld.
    fn complete_if_done(&mut self, height: u64, sink: &mut impl ScanSink) {
        if self.pass_done.contains(&height) {
            return;
        }
        // P6-X107: a height this pass has not asked for is not done (a tx
        // given up as withheld in an earlier pass came after all; marked
        // done here, its batch would never count as complete and the
        // window would stand still).
        let Some(mask) = self.mask.get(&height).copied() else {
            return;
        };
        let conf = self.confirmed.get(&height).copied().unwrap_or(0);
        if (conf & mask) != mask {
            return;
        }
        if self.remaining.get(&height).copied().unwrap_or(0) != 0 {
            return;
        }
        self.pass_done.insert(height);
        // P6-F013 (finding 013, item 1): the height leaves the open set —
        // it was counted when `request_batch` first put it in `mask`;
        // within a pass nothing removes a height from `mask` (a peer
        // death rewrites bits only) and `begin_rescan` clears `mask` and
        // `pass_done` together, so the counter can only drift in
        // `request_batch` or here.
        if self.mask.contains_key(&height) {
            self.open_heights -= 1;
            self.open.remove(&height);
        }
        // `progress` is global across passes: a height already reported by
        // pass 1 is re-confirmed silently in pass 2 — no repeat event, no
        // backwards motion.
        if !self.progress.contains(&height) {
            self.progress.insert(height);
            sink.event(ScanEvent::Progress { height });
        }
        self.blocks_since_load += 1;
        // All heights of the CURRENT pass's range are scanned. The audit
        // pass requests only its selected batches, so its target is their
        // total height count, not the full range.
        let target = if self.phase == 4 {
            self.audit_total_heights
        } else {
            (self.pass_end - self.start + 1) as usize
        };
        if self.pass_done.len() == target {
            self.done = true;
        }
    }

    /// Advance every active peer's sliding window: drop front batches
    /// that are globally complete, then top the window up to
    /// [`MAX_INFLIGHT_BATCHES`] by requesting only batches the peer does
    /// not already hold in flight. Reload the filters when due (every
    /// 500 scanned blocks — a batch boundary, since a batch is 500
    /// heights).
    fn maybe_release(&mut self) -> Result<(), ScanError> {
        // In the defence phase the peers holding the defence load
        // receive further requests — a peer that connected mid-pass
        // holds no defence filter and has no batches. The audit phase
        // does the same with its re-salted load.
        let active = if self.phase == 3 || self.phase == 4 {
            let pass_peers = if self.phase == 3 {
                &self.defence_peers
            } else {
                &self.audit_peers
            };
            pass_peers
                .iter()
                .copied()
                .filter(|&i| self.banned[i].is_none() && !self.peers[i].exhausted())
                .collect::<Vec<_>>()
        } else {
            self.live_peers()
        };
        for &p in &active {
            while let Some(front) = self.inflight[p].front() {
                if !self.batch_complete(front.idx) {
                    break;
                }
                // P5-A0-3 + P5-FX-004a + P6-F017b: batch boundary — batch
                // `front.idx` just became globally complete. A stop
                // request OR a scan pause on THIS scanner's control ends
                // the scan here (within one batch of the request):
                // finished batches keep their confirmations, so the mark
                // stays at a boundary and the caller resumes from there
                // (a pause resumes; a stop does not).
                if self.control.stopped() || self.control.paused() {
                    return Err(ScanError::Cancelled);
                }
                self.inflight[p].pop_front();
            }
            if self.phase == 4 {
                // The audit requests ONLY its selected batches: walk the
                // selection per peer instead of the sequential window
                // (a sequential walk would re-request the 90% the audit
                // deliberately skips).
                while self.inflight[p].len() < MAX_INFLIGHT_BATCHES
                    && self.audit_cursor[p] < self.audit_selected.len()
                {
                    let b = self.audit_selected[self.audit_cursor[p]];
                    self.request_batch(p, b)?;
                    self.audit_cursor[p] += 1;
                }
            } else {
                while self.inflight[p].len() < MAX_INFLIGHT_BATCHES
                    && self.next_batch[p] < self.nbatches
                {
                    let b = self.next_batch[p];
                    self.request_batch(p, b)?;
                    self.next_batch[p] = b + 1;
                }
            }
        }
        if policy::reload_due(self.blocks_since_load, false) {
            // The split needs at least MIN_SCAN_PEERS peers. In the
            // defence, `active` is the defence-load set — the reload
            // sizes against every live peer instead: a peer that
            // connected mid-pass takes the fresh partition too
            // (harmless — it requested nothing). With a single live
            // peer the defence is best-effort and the reload is
            // skipped rather than failing the scan.
            if self.phase == 3 {
                let all = self.live_peers();
                if all.len() >= policy::MIN_SCAN_PEERS {
                    self.reload(&all)?;
                }
            } else if self.phase == 4 {
                // The audit re-loads under its re-salt.
                if active.len() >= policy::MIN_SCAN_PEERS {
                    let key = self.audit_key; // Copy — bind before the call
                    self.reload_with_key(&active, &key)?;
                }
            } else {
                self.reload(&active)?;
            }
        }
        Ok(())
    }

    /// The batch index a height belongs to within the current pass
    /// (`None` outside the pass range).
    fn batch_index(&self, height: u64) -> Option<usize> {
        let d = height.checked_sub(self.start)?;
        let b = (d / BATCH_SIZE) as usize;
        (b < self.nbatches && height <= self.pass_end).then_some(b)
    }

    /// Rebuild the finding-032 counters from the maps (P4F-15). Called
    /// at pass boundaries and after a peer death rewrites the mask bits
    /// — rare events, so the O(heights) walk there is cheap.
    fn rebuild_counters(&mut self) {
        let owed_before = std::mem::replace(&mut self.owed, vec![0; self.peers.len()]);
        self.batch_done = vec![0; self.nbatches];
        // P6-F013 (finding 013, item 1): re-derive the open-height
        // counter in the same walk (a pass boundary or a peer-death
        // re-partition — the rare events where the O(heights) walk here
        // is already paid).
        self.open_heights = 0;
        self.open.clear();
        // The debt structure just changed (a re-partition or a new
        // pass): a lag mark earned under the old debt is meaningless —
        // the laggard's open heights are no longer the same set — so
        // every mark starts fresh (P6-A2o). Dribble confirmations do
        // not rebuild the counters, so a mark stands across them.
        for ts in self.lagging_since.iter_mut() {
            *ts = None;
        }
        // P6-X107: so do the marks of a peer that holds the scan up.
        self.waited_for.fill(0);
        self.held_since.fill(None);
        self.silent_since.fill(None);
        self.pace.fill(Pace::default());
        for (h, m) in &self.mask {
            // P6-F013 (finding 013, item 1): an open height — in `mask`,
            // not yet in `pass_done`.
            if !self.pass_done.contains(h) {
                self.open_heights += 1;
                self.open.insert(*h);
            }
            // `pass_done` heights are fully confirmed by definition
            // (entry requires every mask bit confirmed), so they add no
            // debt but DO count as complete for their batch — do not
            // skip them for the batch counter.
            let c = self.confirmed.get(h).copied().unwrap_or(0);
            for i in 0..self.peers.len() {
                if *m & (1 << i) != 0 && c & (1 << i) == 0 {
                    self.owed[i] += 1;
                }
            }
            if (c & m) == *m
                && let Some(b) = self.batch_index(*h)
            {
                self.batch_done[b] += 1;
            }
        }
        // P6-X107: a peer the rewrite gave its first debt (a retired
        // peer's heights moved to it) starts its stall clock now.
        let now = self.now_ms();
        for (i, before) in owed_before.into_iter().enumerate() {
            self.pace[i].owes(self.owed[i] > 0, now);
            if before == 0 && self.owed[i] > 0 {
                self.note_owing(i);
            }
        }
    }

    /// Whether every height of batch `b` is confirmed by all peers that
    /// must confirm it under the current load.
    /// P4F-15 (finding 032): the per-batch counter answers in O(1);
    /// debug builds re-walk the batch's heights and assert agreement.
    fn batch_complete(&self, b: usize) -> bool {
        let n = self.batch_range(b).end - self.batch_range(b).start;
        let done = *self.batch_done.get(b).unwrap_or(&0);
        #[cfg(debug_assertions)]
        {
            let map = (self.batch_range(b)).all(|h| {
                let mask = self.mask.get(&h).copied().unwrap_or(0);
                let conf = self.confirmed.get(&h).copied().unwrap_or(0);
                (conf & mask) == mask
            });
            debug_assert_eq!(done >= n, map, "batch_done diverged for batch {b}");
        }
        done >= n
    }
}

/// Re-encode the wire-level PMT (rl-p2p's bytes-only codec) and decode it
/// with the primitives-layer PMT, which carries the traversal/validation
/// (`extract_matches`). Both use Core's `CPartialMerkleTree` wire layout,
/// so the round trip is lossless.
pub(crate) fn decode_pmt(wire: &rl_p2p::pmt::PartialMerkleTree) -> Result<PrimPmt, DecodeError> {
    let mut e = Encoder::new();
    wire.encode(&mut e)
        .map_err(|e| DecodeError::Invalid(e.to_string()))?;
    let raw = e.finish();
    PrimPmt::decode(&mut Decoder::new(&raw))
}

/// The `scriptPubKey` bytes a P2PKH output carries before its 20-byte
/// hash160 (`OP_DUP OP_HASH160 0x14 …`), and the length of that hash160.
const P2PKH_PREFIX: [u8; 3] = [0x76, 0xa9, 0x14];
const HASH160_LEN: usize = 20;

/// The hash160 a `scriptPubKey` pays, if it is a bare P2PKH
/// (`OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG`, 25 bytes).
/// A script cut off inside the hash is `None`, never a panic: any
/// transaction in a block can carry one.
#[must_use]
pub fn p2pkh_hash160(script: &[u8]) -> Option<Hash160> {
    let rest = script.strip_prefix(&P2PKH_PREFIX)?;
    let (hash, trailer) = rest.split_first_chunk::<HASH160_LEN>()?;
    if trailer != [0x88, 0xac] {
        return None;
    }
    Some(Hash160::from_stored(*hash))
}

/// P6-X157: the non-empty data pushes of `script`, in order: the items
/// Core's bloom matcher tests in a scriptSig (`CBloomFilter::
/// IsRelevantAndUpdate`, src/bloom.cpp @458a069, through `GetOp`). A direct
/// push (0x01..=0x4b) or `OP_PUSHDATA1/2/4` (0x4c/0x4d/0x4e, 1/2/4-byte
/// little-endian length); other opcodes push nothing. A push cut off by the
/// script's end stops the walk, as `GetOp`'s failure does: any transaction
/// in a block can carry such a script, so it is never a panic.
pub fn script_pushes(script: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut i = 0usize;
    std::iter::from_fn(move || {
        while i < script.len() {
            let op = script[i];
            i += 1;
            let width = match op {
                0x01..=0x4b => 0,
                0x4c => 1,
                0x4d => 2,
                0x4e => 4,
                _ => continue,
            };
            let len = if width == 0 {
                Some(usize::from(op))
            } else {
                let bytes = script.get(i..i + width);
                i += width;
                bytes.map(|b| {
                    b.iter()
                        .rev()
                        .fold(0usize, |acc, x| (acc << 8) | usize::from(*x))
                })
            };
            let Some(data) = len
                .and_then(|n| i.checked_add(n))
                .and_then(|end| script.get(i..end))
            else {
                // Cut off: the walk ends here for good (fused).
                i = script.len();
                return None;
            };
            i += data.len();
            if !data.is_empty() {
                return Some(data);
            }
        }
        None
    })
}

/// The outpoints (txid, vout) `tx` mints for the wallet: every P2PKH
/// output whose hash160 is in `watch`'s set.
#[must_use]
pub fn watched_outpoint_values(tx: &RawTx, watch: &WatchSet) -> Vec<OutPoint> {
    let txid = tx.txid();
    let mut out = Vec::new();
    for (i, o) in tx.outputs.iter().enumerate() {
        let Some(h) = p2pkh_hash160(&o.script) else {
            continue;
        };
        if watch.hash160s.contains(&h) {
            out.push(OutPoint {
                txid,
                vout: i as u32,
            });
        }
    }
    out
}

/// The 36 wire-byte `filteradd` elements for every outpoint
/// [`watched_outpoint_values`] finds in `tx` (`txid ‖ vout`).
#[must_use]
pub fn watched_outpoints(tx: &RawTx, watch: &WatchSet) -> Vec<Vec<u8>> {
    watched_outpoint_values(tx, watch)
        .iter()
        .filter_map(|op| {
            let mut e = Encoder::new();
            op.encode(&mut e).ok().map(|_| e.finish())
        })
        .collect()
}
