//! Live network side (P3-B4-6, PLAN §5.2 steps 3–6): the production
//! `SpvSide` building blocks over real P2P peers — header sync, the
//! simplified MN list, sporks and the best ChainLock.
//!
//! Layering (PLAN §4.3): rl-core may depend on rl-spv but not on rl-p2p
//! (xtask deps-check), so the network code lives here and rl-core wraps it
//! behind its `SpvSide` trait (`rl_core::live::LiveSide`).
//!
//! [`LiveNet`] owns a private tokio runtime: the public methods are sync
//! and `block_on` on that runtime internally (PLAN §4.5) — callers never
//! see futures. All five methods read and write the same chain directory
//! (`chain.sqlite` + `headers.dat` in `chain_dir`; PLAN §4.3 makes the
//! whole directory a disposable cache). The call order is the wallet's
//! startup order: [`LiveNet::headers`] → [`LiveNet::sml`] →
//! [`LiveNet::sporks`] → [`LiveNet::chainlock`] → [`LiveNet::scan`].
//!
//! Each method mirrors one of the sync probes one-for-one
//! (`bin/sync_probe.rs`, `bin/sml_probe.rs`, `bin/cl_probe.rs`):
//! - [`LiveNet::headers`] — handshake every endpoint concurrently, seed
//!   the address book, then run the sync driver in passes. One call runs
//!   up to `MAX_PASSES` passes; the resume point comes from the store,
//!   so repeated calls converge (the second call on a caught-up store is
//!   a single no-op pass). Before syncing, the fork probe (P3-B4-10,
//!   PLAN §5.10) asks the connected peers where our stored tip went, so
//!   a restart follows a reorg its fresh `TipState` cannot see
//!   (`forked_at` on the returned tip).
//! - [`LiveNet::sml`] — the mnlistdiff state at `tip − 8`
//!   ([`crate::sml::FINALITY_DELAY`]), verified against the stored
//!   headers.
//! - [`LiveNet::sporks`] — the `getsporks` burst from the first peer that
//!   answers, each message verified against the network's spork key
//!   before insertion (Core `ProcessSpork`: an invalid message is
//!   skipped, not fatal).
//! - [`LiveNet::chainlock`] — the best `clsig` over the peers, verified
//!   against the §3.9 quorum pool at `h − 8` through the guard chain
//!   built from our stored headers. Finding no ChainLock is data, not an
//!   error (`{ None, false }`).
//! - [`LiveNet::scan`] — the BIP37 scan of `[start ..= tip]`
//!   (`bin/scan_probe.rs`): up to four NODE_BLOOM peers, merkleblocks
//!   validated against the stored headers (`StoreHeaders`).

#![forbid(unsafe_code)]

pub mod verifier;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::rngs::StdRng;
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use rl_p2p::Inv;
use rl_p2p::finality::Clsig;
use rl_p2p::peer::address::{AddressStore, endpoint_key};
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig, HandshakeError};
use rl_p2p::peer::manager::{BadData, CandidateSource, ManagerConfig, PeerManager, sixteen_key};
use rl_p2p::peer::transport::{Endpoint, Proxy, connect};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::network::{Chain, Params};

/// Owns the side's tokio [`Runtime`] with a non-blocking drop (P3-B4-9):
/// the CLI drops the core from *inside* its own runtime (`CoreGuard` runs
/// `block_on` for `Core::shutdown`), and dropping a `Runtime` from within
/// an asynchronous context panics ("Cannot drop a runtime in a context
/// where blocking is not allowed"). `Drop` therefore hands the runtime to
/// `shutdown_background` — which takes ownership and lets the workers
/// drain without blocking the dropping thread. `Deref` keeps the
/// `self.rt.block_on(…)` call sites unchanged; `take` only runs in
/// `Drop` (last use of the value), so `deref` never sees `None`.
#[derive(Debug)]
struct OwnRt(Option<tokio::runtime::Runtime>);

impl std::ops::Deref for OwnRt {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &Self::Target {
        match self.0.as_ref() {
            Some(rt) => rt,
            None => unreachable!("OwnRt dereferenced after its Drop took the runtime"),
        }
    }
}

impl Drop for OwnRt {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

use crate::bloom::BloomFilter;
use crate::bloom::policy::{
    self as policy, MIN_SCAN_PEERS, RandomSource, WatchSet, canonical_order, mempool_load,
};
use crate::chain::{HeaderChain, block_work};
use crate::chainlock::{ChainLockGuard, ClsigFetchError, fetch_best_clsig};
use crate::gen_checkpoints::{self, MainnetTable};
use crate::mempool::{MempoolEvent, MempoolWatcher};
use crate::params::{MAINNET, NetworkParams, REGTEST};
use crate::peers::{PeerSlot, PeerTier, SqliteAddressStore, pick_slots, smartnode_endpoint};
use crate::pow::HeaderMeta;
use crate::pow::pool::{AuditPool, pool_size};
use crate::pow::verify::{PeerBanHook, PolicyEngine, PowPolicy, SyncBatchItem, SyncContext};
use crate::scan::headers::HeaderProvider;
use crate::scan::peer::{MempoolPeer, PeerError, ScanMessage, ScanPeer};
use crate::scan::scanner::{
    MAX_SCAN_PEERS, ScanControl, ScanError, ScanEvent, ScanSink, Scanner, outdone, stop_requested,
};
use crate::scan::tcp::TcpScanPeer;
use crate::sml::{
    FINALITY_DELAY, LATEST_SNAPSHOT_HEIGHT, SliceHeaders, SmlStore, SmlSync, TcpMnListFetcher,
    latest_row_header,
};
use crate::sporks::fetch::fetch_sporks;
use crate::store::headers_dat;
use crate::store::{Checkpoint, CheckpointTable, Store, U256};
use crate::sync::{
    GhostRiderHasher, MIN_TIP_PEERS, PeerTip, RunRequest, SegmentFetcher, SyncDriver, SyncError,
    SyncMode, TcpSegmentFetcher, TipAgreement,
};

/// Core's `MAX_HEADERS_RESULTS` (spec 10) — the fork-probe walk bound:
/// a `getheaders` reply is at most 2000 headers long, so its first
/// header's parent sits within 2000 records of the walk start in every
/// case we must distinguish. (The constant lives in a private sync
/// submodule; mirroring it here keeps the live module self-contained.)
const FORK_WALK_MAX: u64 = 2000;

/// P6-X27 (a4F F5, a4G F2): the wallet-db settings key that notes "the
/// header store followed a fork at F" until the runtime has booked it
/// (`Reorg{F}`, scan marker rewound). Empty is "none pending".
pub const FORK_FOLLOWED_SETTING: &str = "fork_followed_at";

/// How long the followed-fork note waits for another writer of the wallet
/// db before it refuses (P6-X27's design: "locked for more than 5 s
/// refuses").
const FORK_NOTE_BUSY_WAIT: Duration = Duration::from_secs(5);

/// P4F-11: the most branch headers the fork probe will FETCH for the
/// work comparison (Core serves ≤ 2000 records per reply; the cap is the
/// probe phase's resource bound — a longer branch is refused, PLAN
/// §5.10 never reorgs past a ChainLock, so no compliant branch needs
/// more).
const FORK_BRANCH_MAX_HEADERS: usize = 50_000;

/// Per-call budget for the header pass loop (sync_probe default: 300 s).
const HEADERS_DEADLINE: Duration = Duration::from_secs(300);
/// Pass cap per `headers()` call (sync_probe: 32).
const MAX_PASSES: u32 = 32;
/// Segment fetcher read timeout (sync_probe: 60 s).
const SEGMENT_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-attempt connect/handshake budget (probes: 10 s).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// P6-A2r: how long an endpoint that FAILED in this process (its connect
/// was refused, timed out, or never completed a handshake) is skipped by
/// every dial round — 10 minutes. A successful handshake clears the mark
/// immediately; at the window's edge the endpoint is tried again, and
/// another failure restarts the window.
const DIAL_FAIL_SKIP_SECS: u64 = 600;
/// How long a steady-state tip probe's handshake results stay reusable
/// by a following `headers` pass's pass 1 (P4F-13, Fable F020): within
/// one pump round the gap is milliseconds; the window only guards a
/// stale probe from an older round leaking into a fresh call.
const PROBE_REUSE_SECS: u32 = 60;
/// P6-A2b item 2: the steady tip probe's quiet-round width — a cyclic
/// window of [`MIN_TIP_PEERS`] endpoints (tip agreement's floor: three
/// responders on distinct /16 groups). `pick_slots` caps any /16 at two
/// peers, so ANY three endpoints from its output span ≥ 2 distinct /16
/// groups — the window never probes fewer than agreement needs.
const PROBE_SUBSET: usize = MIN_TIP_PEERS;
/// P6-A2b item 2: the spread (in blocks) between the highest and lowest
/// announced tip that still counts as "the responders agree" — tip
/// agreement's eligibility band (`tip_agreement.rs`: eligible peers
/// spread by ≤ 2 blocks). A wider spread widens the next round to all
/// endpoints.
const PROBE_SPREAD: u64 = 2;

/// P6-X107: outbound peers a handshake round keeps (PLAN §5.3).
const OUTBOUND_PEERS: usize = 8;

/// P6-X107: candidates a handshake round dials per peer it still lacks (24
/// at once when none is wired). Many smartnodes on mainnet are dead; a round
/// that dialed exactly the eight it needed came back with three.
const DIALS_PER_MISSING_PEER: usize = 3;

/// P6-X107: the least time between two refill rounds of the tip probe.
const REFILL_GAP_SECS: u32 = 60;

/// P6-X107: a running scan session tries to change its peers at most this
/// often.
const SWITCH_GAP_SECS: u32 = 60;

/// P6-X107: how long a scan peer found slow is picked last by later scan
/// dials (seven days).
const SLOW_PEER_SECS: u64 = 7 * 24 * 3600;

/// P6-X107: the most endpoints remembered as slow (the oldest mark goes
/// first).
const MAX_SLOW_PEERS: usize = 500;

/// P6-X107: a scan of more blocks than this checks its candidates' speed
/// first ([`crate::scan::speed`]).
const SPEED_CHECK_OVER: u64 = 5000;

/// P6-X107: a running scan waits this long for its peers to be changed
/// (then it goes on with those that are up).
const RUNNING_DIAL_TIME: Duration = Duration::from_secs(10);

/// P6-X107: the most candidates one speed check asks at once.
const SPEED_CHECK_PEERS: usize = 12;
/// mnlistdiff read timeout per frame (sml_probe: 120 s — full diffs are
/// multi-megabyte on mainnet).
pub(crate) const SML_READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Total budget for the best-clsig exchange (cl_probe: 120 s).
const CLSIG_DEADLINE: Duration = Duration::from_secs(120);
/// Per-peer cap inside that total: the regtest controller runs a frozen
/// mocktime, so Core's trickle gate (`net_processing.cpp`:
/// `fSendTrickle` only re-opens when `nNextInvSend < now`) never re-fires
/// and it never queues the CLSIG inv. Without a per-peer cap it would
/// swallow the whole [`CLSIG_DEADLINE`] before a smartnode — the only
/// peer kind that sends CLSIGs — got its turn.
const CLSIG_PEER_BUDGET: Duration = Duration::from_secs(20);
/// Budget for one peer's spork burst (the fetch's own settle window is
/// 500 ms; a slow peer gets the rest up to this deadline).
const SPORK_DEADLINE: Duration = Duration::from_secs(30);
/// P6-A2e: the spork freshness TTL — a stored spork set refreshed less
/// than this long ago is still valid: a relaunched process skips the
/// `getsporks` burst (≈ 9 s per process on mainnet, finding 023) and the
/// next cycle past the TTL refreshes in the background.
pub const SPORK_FRESH_SECS: u64 = 3600;
/// The one-shot mempool call ends when nothing new has arrived for this
/// long (PLAN §5.9 one-shot: the current view plus its locks).
const MEMPOOL_QUIET_SECS: Duration = Duration::from_secs(3);
/// ...or when the whole call has run this long (the hard cap).
const MEMPOOL_TOTAL_SECS: Duration = Duration::from_secs(20);
/// Poll interval of the mempool `step` loop (the peers drain
/// non-blocking, so the gap only bounds event latency).
const MEMPOOL_POLL_SECS: Duration = Duration::from_millis(100);
/// Spork 2 (`SPORK_2_INSTANTSEND_ENABLE`) — A3's spork ids, spec 07.
/// Core spork.h:37 puts it in the 10000-range, not 1..N.
const SPORK_2_INSTANTSEND: i32 = 10001;
/// Mainnet P2P port (network rule: 10226 only).
const MAINNET_P2P_PORT: u16 = 10226;
/// `checkpoints_mainnet.json` (P2-A5-2's committed output): the mainnet
/// cold-start table with the §5.4 warm window embedded.
const TABLE_JSON: &str = include_str!("../../checkpoints_mainnet.json");
/// Embedded mainnet seeds (spec 01, 10226 only) — used when no endpoint
/// is supplied, as in `bin/scan_probe.rs`.
const EMBEDDED_SEEDS: &str = include_str!("../../../rl-p2p/seeds/mainnet.json");
/// P4-A6-2: a scan batch covers at most this many fully-scanned blocks.
/// The runtime persists `scanned_height` per batch, so an interrupted
/// restore resumes at the next batch, not the start of the range. Sized
/// to [`crate::scan::scanner::DEFENSE_WINDOW`] — the missing-tx defence's
/// trailing re-scan — so a batch boundary never outruns the defence's
/// coverage of the frontier it just persisted. Since P6-A2d the live
/// layer closes its reported batch every [`SCAN_PERSIST_BLOCKS`] blocks
/// instead: this stays the scanner's outer context (the defence window
/// it is sized to) and the upper bound a reported batch can span.
pub const SCAN_BATCH_BLOCKS: u64 = 2000;

/// P6-A2d (Fable 023 / P5 report open issue 6): the scan's persistence
/// unit — the contiguous fully-scanned frontier is reported at every
/// `SCAN_PERSIST_BLOCKS` fully-scanned blocks (and the runtime persists
/// it as `scanned_height`), not only at the old [`SCAN_BATCH_BLOCKS`]
/// size or at the tip. A one-shot `rl-cli sync` cut mid-batch by its
/// deadline or `--timeout` then keeps its last fully-scanned frontier
/// (within ~500 blocks of the cut) instead of losing all progress back
/// to the resume point — short polls can catch up a stale wallet (P5-G
/// had to work around this with a 600 s catch-up sync in mainnet-spend).
/// Only a height whose every block is fully scanned and booked may be
/// saved — unchanged: the scanner's `complete_if_done` requires each
/// height's matched txs delivered before it enters the frontier. Sized
/// well below [`crate::scan::scanner::DEFENSE_WINDOW`] (2,000), so a
/// completed scan's missing-tx defence re-covers the last four
/// persisted frontiers — the P4-A6-F1 coverage argument holds with room
/// to spare.
pub const SCAN_PERSIST_BLOCKS: u64 = 500;

/// P6-X64a (W1): the event cap of the open scan batch. Once the main
/// pass is done, the later scanner passes (the minted-outpoint rescan,
/// the growth rescans, the missing-tx defence, the audit) deliver
/// events WITHOUT advancing the contiguous frontier, so a batch that
/// closed only on the frontier or `done` accumulated every false
/// positive of every remaining pass into one open batch — several GB
/// on a long-history restore (X64-DIAG W1). The frontier close stays
/// the usual rule; this closes and hands over a batch by EVENT COUNT
/// as well: the close reports the unchanged frontier with `done` as
/// the scanner's (false when the cap fired), and every caller already
/// resumes at `scanned + 1` — what is scanned, and in what order, is
/// unchanged (a transport boundary, not a re-scan).
pub const SCAN_BATCH_MAX_EVENTS: usize = 5_000;

/// Errors of the live side. No variant carries key material (AGENTS.md
/// rule 8).
#[derive(Debug, Error)]
pub enum LiveError {
    /// The private runtime (or the audit pool) could not be built.
    #[error("runtime: {0}")]
    Runtime(String),
    /// Nothing to dial: no endpoints supplied and the chain has no
    /// embedded seeds (regtest without `--connect`).
    #[error("no usable endpoints: {0}")]
    NoEndpoints(String),
    /// A user-supplied endpoint violates the network rules (a mainnet
    /// peer off port 10226).
    #[error("bad endpoint {0}")]
    BadEndpoint(String),
    /// The chain directory or its store could not be opened/created.
    #[error("store: {0}")]
    Store(String),
    /// No endpoint completed a version handshake.
    #[error("no peer completed a handshake")]
    NoPeers,
    /// The header phase failed (sync driver error, or a pass made no
    /// progress at all).
    #[error("header sync: {0}")]
    Sync(String),
    /// The SML phase failed.
    #[error("sml: {0}")]
    Sml(String),
    /// The spork phase failed (no peer answered, or every message was
    /// invalid).
    #[error("sporks: {0}")]
    Sporks(String),
    /// The ChainLock phase failed (no bloom peer, store/headers missing).
    #[error("chainlock: {0}")]
    ChainLock(String),
    /// The scan phase failed (peer handshake, merkle validation, the
    /// scanner itself).
    #[error("scan: {0}")]
    Scan(String),
    /// The mempool phase failed (no headers stored, the watcher's peers,
    /// or an isdlock it could not verify).
    #[error("mempool: {0}")]
    Mempool(String),
    /// The stop flag was set: the phase ends cleanly — a cancel, not a
    /// failure (P5-A0-3). Header sync hits it between rounds; the scan
    /// at a batch boundary. Nothing is half-written: the scan mark
    /// advances only on finished batches, so the caller resumes from its
    /// last persisted boundary.
    #[error("cancelled by the stop flag")]
    Cancelled,
}

/// Header-phase result (PLAN §5.2 step 3).
#[derive(Clone, Copy, Debug)]
pub struct LiveTip {
    /// The local header-store tip after this call.
    pub height: u64,
    /// The tip's hash (internal byte order; display it via
    /// `to_display_hex`).
    pub hash: Hash256,
    /// The highest stored height whose whole prefix is PoW-verified
    /// (P3-H3): every record at or below it passed the synchronous
    /// tip-window PoW gate (diffbits + GhostRider check) or a completed
    /// background audit; records at or below the newest embedded
    /// checkpoint count as verified. Can sit below `height` when a run's
    /// audit drain left headers unfinished — the next run re-audits them
    /// and the mark advances (persisted in the header store's meta,
    /// `pow_audited_through`).
    pub pow_verified_through: u64,
    /// Set by the fork probe (P3-B4-10, PLAN §5.10) when this call
    /// followed a peer-agreed reorg across a restart: the height the
    /// stored chain was truncated to. `None` when no fork was found (the
    /// normal case).
    pub forked_at: Option<u64>,
    /// Peers that handshaked and announced a tip on the last pass
    /// (P3-H4) — the count behind [`Self::agreed`].
    pub peers: usize,
    /// Whether the returned tip is peer-agreed (P3-H4, Fable F16): true
    /// on the §5.13 synced verdict, and — regtest only — on the
    /// no-progress exit (a loopback cluster is one /16 and can never
    /// reach the synced verdict). False on mainnet's no-progress and
    /// pass-budget exits: a handful of peers' tips (possibly one) is not
    /// agreement, and a wallet must not advance Final by depth on such a
    /// tip (rl-core keeps the ledger's existing `pow_verified_through`).
    pub agreed: bool,
    /// P6-X52b (X34 review C4): the configured cover-from height still
    /// resolves below the store's base as this pass returns — a downward
    /// extension was owed and is not done (it failed, ran out of time, or
    /// did not run). `false` without a cover and once the store reaches
    /// down to it. A failed extension is only logged inside the pass (the
    /// pass itself returns `Ok`), so this is how the caller learns of it.
    pub extension_pending: bool,
    /// P6-X52b: this pass stored at least one more header batch of the
    /// downward extension in its temp file (the next pass resumes behind
    /// it). With [`Self::extension_pending`]: `true` is an extension that
    /// is under way and needs more passes; `false` is one that got
    /// nowhere, and the caller should wait longer before the next pass.
    pub extension_progressed: bool,
}

/// Which exit left the header pass loop (P3-H4, Fable F16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadersExit {
    /// The §5.13 synced verdict fired in a pass: ≥ 3 peers on ≥ 2
    /// distinct /16 networks agreed on the tip.
    Synced,
    /// No progress while sitting at the announced tip — the stop a
    /// one-/16 loopback cluster (regtest) always hits, and what a
    /// mainnet run reaches when a handful of peers is all that connect.
    NoProgress,
    /// The pass budget (32) or the 300 s deadline ran out without a
    /// synced verdict.
    Budget,
}

impl HeadersExit {
    /// The `agreed` flag this exit reports on the returned [`LiveTip`].
    ///
    /// The synced verdict is agreement by definition. The no-progress
    /// exit is agreement ONLY on regtest: a loopback cluster is one /16,
    /// so the §5.13 verdict is unreachable there and its caught-up stop
    /// keeps its pre-P3-H4 behaviour. On mainnet the same exit means the
    /// run saw a handful of peers (possibly ONE) and no consensus — the
    /// tip is not agreed, and Final by depth must not advance on it.
    /// The budget exit never saw a synced verdict, on any chain.
    fn agreed(self, chain: Chain) -> bool {
        match self {
            HeadersExit::Synced => true,
            HeadersExit::NoProgress => chain == Chain::Regtest,
            HeadersExit::Budget => false,
        }
    }
}

/// One connected peer's fork vote record (P4-A4-2, Fable F18): the
/// classified vote plus what the fold needs for the follow rule that the
/// bare vote cannot express — the peer's /16 subnet (the quorum is
/// DISTINCT /16s, so two peers in one /16 count as one) and its
/// announced tip height (the work proxy: equal per-block work ⇒ higher
/// tip = more work).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForkVote {
    /// The classified vote.
    pub vote: PeerForkVote,
    /// The /16 key of the peer's endpoint
    /// ([`rl_p2p::peer::manager::sixteen_key`]).
    pub subnet: u64,
    /// The peer's announced tip height (0 when unannounced — such a peer
    /// casts no vote).
    pub peer_height: u64,
}

/// One connected peer's fork vote (P3-B4-10, PLAN §5.10), cast by the
/// pre-sync `getheaders` probe with a locator built from the stored
/// chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerForkVote {
    /// The peer's active chain builds directly on our stored tip (or
    /// extends it): no fork as far as this peer can see.
    Extends,
    /// Our stored tip is gone: the (non-empty) reply names the fork
    /// point — the height at which the peer's active chain diverges from
    /// the stored chain. P4F-11 (Fable F016): only a reply that SHOWS
    /// the branch's headers can cast this vote — an empty reply casts no
    /// vote at all; the headerless `invalidateblock` shape (the whole
    /// mesh lost blocks, the regtest reorg test) is handled by
    /// `resolve_fork`'s quorum rollback instead. And a `Fork` vote never
    /// moves the store on its own: `resolve_fork` fetches the named
    /// branch from the voting peers, gate-verifies it, and follows it
    /// only when it carries more chainwork above the fork point than
    /// ours (PLAN §5.10).
    Fork(u64),
    /// The probe failed (handshake, read timeout, reply that could not
    /// be placed): this peer casts no vote.
    Unknown,
}

/// Outcome of folding every connected peer's fork vote
/// ([`fold_fork_votes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForkVerdict {
    /// No fork reported: keep our chain and sync straight on (the
    /// normal case).
    None,
    /// The most-work fork clears the quorum (Fable F18: ≥ 2 peers in
    /// different /16s serve it — regtest, one /16: ≥ 2 peers — and it
    /// sits above the stored ChainLock): truncate the header store
    /// below it, drop the SML state above it, and sync the peers' chain.
    /// One stale or hostile peer (an `Extends` vote or a less-work fork)
    /// no longer vetoes recovery.
    Follow(u64),
    /// A fork was reported but is NOT followed — the most-work fork
    /// fails the quorum, or it sits below the stored ChainLock height
    /// ("never past a ChainLock"): keep our chain and return the reason
    /// as a warning.
    Refused(String),
}

/// PLAN §5.10's fork rule, Fable F18 (P4-A4-2): follow the MOST-WORK
/// fork — highest announced tip among its serving peers, ties keeping
/// the higher fork point (it orphans less of our chain) — when it sits
/// above the last verified ChainLock and ≥ 2 peers in different /16s
/// serve it. One stale or hostile peer (an `Extends` vote, or a vote for
/// a less-work fork) no longer vetoes recovery: the quorum is the
/// serving set, not unanimity. Peers whose probe failed
/// ([`PeerForkVote::Unknown`]) serve nothing: they cast no vote and do
/// not count towards the quorum. On regtest the /16 distinction is off
/// (a local harness is ONE /16, as [`relay_networks`]) — two serving
/// peers suffice.
pub fn fold_fork_votes(
    votes: &[ForkVote],
    chainlock_height: Option<u64>,
    chain: Chain,
) -> ForkVerdict {
    // Group the fork votes by fork point: how many peers serve it, on
    // which distinct /16s, and the most work (highest announced tip)
    // among them — equal per-block work ⇒ higher tip = more work.
    let mut groups: BTreeMap<u64, (u32, BTreeSet<u64>, u64)> = BTreeMap::new();
    for v in votes {
        if let PeerForkVote::Fork(h) = v.vote {
            let g = groups.entry(h).or_insert((0, BTreeSet::new(), 0));
            g.0 += 1;
            g.1.insert(v.subnet);
            g.2 = g.2.max(v.peer_height);
        }
    }
    if groups.is_empty() {
        return ForkVerdict::None;
    }
    // The most-work fork wins; a tie on work keeps the HIGHER fork point
    // (it diverges from our chain later, so it orphans less of it). With
    // no fork votes at all there is nothing to follow.
    let (&fork, &(serving, ref subnets, _work)) = match groups
        .iter()
        .max_by(|a, b| a.1.2.cmp(&b.1.2).then_with(|| a.0.cmp(b.0)))
    {
        Some(winner) => winner,
        None => return ForkVerdict::None,
    };
    // The quorum is serving peers in distinct /16s, not unanimity: a
    // stale peer still on our chain (Extends) or a hostile peer voting a
    // less-work fork cannot veto recovery on its own.
    let quorum_ok = if chain == Chain::Regtest {
        serving >= 2
    } else {
        subnets.len() >= 2
    };
    if !quorum_ok {
        return ForkVerdict::Refused(format!(
            "the most-work fork {fork} is served by only {serving} peer(s) on {} distinct /16 — the 2-peer / 2-/16 quorum is unmet, keeping our chain",
            subnets.len()
        ));
    }
    if let Some(cl) = chainlock_height
        && fork < cl
    {
        return ForkVerdict::Refused(format!(
            "fork {fork} is below the stored ChainLock height {cl} — refusing (PLAN §5.10: never past a ChainLock)"
        ));
    }
    ForkVerdict::Follow(fork)
}

/// Locator heights for a stored tip: `tip, tip−1, tip−2, tip−4, …` down
/// to (and including) the base — Core's `CChain::GetLocator`
/// (chain.cpp:24).
fn locator_heights(tip: u64, base: u64) -> Vec<u64> {
    let mut out = vec![tip];
    let mut step: u64 = 1;
    while let Some(&last) = out.last() {
        if last <= base {
            break;
        }
        let h = last.saturating_sub(step).max(base);
        if h == last {
            break; // step underflow guard (cannot happen: last > base ≥ 0)
        }
        out.push(h);
        step = step.saturating_mul(2);
    }
    out
}

/// P3-B4-10: place one peer's fork-probe reply against the stored chain
/// (see [`LiveNet::resolve_fork`] for the semantics).
fn classify_peer_reply(
    reply: &[BlockHeader],
    peer_height: u64,
    tip: u64,
    base: u64,
    store: &mut Store,
) -> PeerForkVote {
    // P4F-11 (Fable F016): an empty reply is NEVER a vote. It used to
    // read `Fork(peer_height)` for a peer below our tip — a free fork
    // vote cast with no header, no PoW and no work: two peers in two /16s
    // could force a store truncation, ledger rollback and rescan on every
    // sync without showing a single header. The `invalidateblock` shape
    // (the whole mesh lost the tip blocks — the regtest reorg test) has
    // no branch headers to vote with anyway; `resolve_fork` handles it
    // from the handshake's announced heights (quorum rollback).
    let Some(first) = reply.first() else {
        return PeerForkVote::Unknown;
    };
    // A non-empty reply starts at the block AFTER the deepest locator
    // hash the peer's chain contains — so the parent of the first
    // header sits at or below min(tip, peer_height), and at or above
    // `base`. Walk the stored chain down from there, bounded by
    // Core's reply size (2000 records): a mismatch deeper than that
    // casts no vote rather than guessing.
    let mut h = tip.min(peer_height);
    let mut walked: u64 = 0;
    while h >= base && walked <= FORK_WALK_MAX {
        if let Some(stored) = store.read_header(h)
            && stored.hash() == first.prev_block
        {
            if h == tip {
                // The reply builds directly on our stored tip: the
                // peer extends us — no fork.
                return PeerForkVote::Extends;
            }
            // The reply builds on the stored `h`, so its first header
            // sits at h+1. The first header may itself still be shared
            // (the fork, if any, diverges HIGHER): walk the reply up
            // through the stored chain — shared headers mean no fork
            // yet, the first differing one names the fork point, and a
            // missing stored header means the peer is simply ahead of
            // us on our own chain.
            // P4F-11: the old code compared only the first header, so a
            // fork whose point sat between locator hashes (e.g. tip−3,
            // tip−5) read `Extends` — the branch was never followed, even
            // when it carried more work.
            for (i, hdr) in reply.iter().enumerate() {
                let height = h + 1 + i as u64;
                match store.read_header(height) {
                    Some(stored_next) if stored_next.hash() == hdr.hash() => {} // still shared
                    Some(_) => return PeerForkVote::Fork(height - 1),
                    None => return PeerForkVote::Extends, // we are behind; nothing to fork
                }
            }
            // The reply ran out while still shared: the peer is ahead of
            // us on our own chain (a divergence beyond the reply's 2000
            // records is not visible — and PLAN §5.10 never reorgs past
            // a ChainLock, so no compliant fork hides that deep).
            return PeerForkVote::Extends;
        }
        // P6-WALK0: a store that starts at height 0 (regtest: no
        // checkpoint, `base` 0) walked down to 0 and subtracted past it
        // when no stored header matched (a debug panic in the spv-pump
        // thread; release wrapped and read 2000 missing heights). No
        // match down to genesis casts no vote, as the branch walk in
        // `follow_fork` already does.
        if h == 0 {
            break;
        }
        h -= 1;
        walked += 1;
    }
    PeerForkVote::Unknown
}

/// P4F-11 (decision 2): the headerless `invalidateblock` shape — no peer
/// served a competing branch (no `Fork` vote), but a QUORUM of serving
/// peers sits below our stored tip and NO peer answers at or above it:
/// the mesh lost blocks below our tip (regtest: ≥ 2 peers; mainnet: ≥ 2
/// peers in ≥ 2 /16s — the same quorum as [`fold_fork_votes`]). Roll the
/// store back to the HIGHEST such quorum height — never below the stored
/// ChainLock floor (kept). A peer at or above our tip vetoes the
/// rollback (the stored tip still exists somewhere).
pub fn rollback_below_tip(
    results: &[(Endpoint, Option<u64>, u64)],
    tip: u64,
    chainlock_height: Option<u64>,
    chain: Chain,
) -> Option<u64> {
    let mut vetoed = false;
    let mut groups: BTreeMap<u64, (u32, BTreeSet<u64>)> = BTreeMap::new();
    for (ep, height, _ms) in results {
        let Some(h) = height else {
            continue; // unannounced: serves nothing
        };
        if *h >= tip {
            vetoed = true;
            continue;
        }
        let g = groups.entry(*h).or_insert((0, BTreeSet::new()));
        g.0 += 1;
        g.1.insert(sixteen_key(&ep.host));
    }
    if vetoed {
        return None;
    }
    let mut best: Option<u64> = None;
    for (h, &(serving, ref subnets)) in &groups {
        let quorum = if chain == Chain::Regtest {
            serving >= 2
        } else {
            subnets.len() >= 2
        };
        if !quorum {
            continue;
        }
        if let Some(cl) = chainlock_height
            && *h < cl
        {
            continue; // the ChainLock floor (kept)
        }
        if best.is_none_or(|b| *h > b) {
            best = Some(*h);
        }
    }
    best
}

/// P4F-11 (decision 2): "no follow to the same height twice without new
/// headers" — a fork at the height last followed is re-followed only
/// when the branch's first header (at `fork + 1`) is NEW: a branch
/// already in the store never truncates it again.
pub(crate) fn should_follow_again(last: Option<(u64, Hash256)>, fork: u64, first: Hash256) -> bool {
    !matches!(last, Some((lf, lh)) if lf == fork && lh == first)
}

/// P4F-11 (PLAN §5.10): "more work" for a fork follow — the branch's
/// per-block chainwork above the fork point must STRICTLY exceed our
/// stored chain's (equal or less work never reorgs).
pub fn branch_work_exceeds(branch: &[BlockHeader], stored: &[BlockHeader]) -> bool {
    let mut theirs = U256::ZERO;
    let mut ours = U256::ZERO;
    for h in branch {
        theirs += block_work(h.bits);
    }
    for h in stored {
        ours += block_work(h.bits);
    }
    theirs > ours
}

/// ChainLock-phase result (PLAN §5.2 step 6).
#[derive(Clone, Copy, Debug)]
pub struct LiveLock {
    /// The pinned ChainLock height — `Some` only when the best clsig was
    /// verified **and** is live at our tip (the lock we actually pin).
    /// `None` when no ChainLock was found (not an error — fresh regtest
    /// chains lock quickly), when the lock did not verify, or when it
    /// cannot be pinned at all because its guard window is not fully
    /// stored (a fresh wallet cold-opens at the newest checkpoint, far
    /// above mainnet's live lock → no-ChainLock mode). The ledger marks
    /// every mined tx at or below this height Final (`cl_ok`), so an
    /// unverified — possibly forged — clsig never carries a height.
    pub height: Option<u64>,
    /// Whether the chain is in live mode at our tip (an accepted lock
    /// inside the 48-block window, PLAN §5.7).
    pub live: bool,
}

/// Scan-phase result (PLAN §5.2 step 7, P3-B4-7).
#[derive(Clone, Debug)]
pub struct LiveScan {
    /// The last fully-scanned height — the store's tip when the range
    /// was non-empty (the whole `[start ..= tip]` was scanned); the
    /// unchanged tip when `start` was already above it.
    pub scanned: u64,
    /// The scan events in delivery order (`Tx`, `Warning`, `Done`, plus
    /// `Progress` from the scanner).
    pub events: Vec<ScanEvent>,
    /// Matched payments no peer delivered even after one re-request
    /// `(txid, height)` (P3-H7, F20) — the caller caps the persisted
    /// resume point below the lowest of them so the next sync
    /// re-asks the payment's range.
    pub withheld: Vec<(Hash256, u64)>,
    /// The peers banned for bad data this run, by endpoint (P3-H7,
    /// F22) — the caller persists each one in the address book so the
    /// offender does not serve the next run.
    pub banned: Vec<(Endpoint, BadData)>,
}

/// One batch of a streaming scan (P4-A6-2): at most
/// [`SCAN_BATCH_BLOCKS`] fully-scanned blocks of `[start ..= tip]`.
/// `scanned` is the batch's highest fully-scanned height — the value the
/// caller persists as `scanned_height` (capped below any withheld txid,
/// P3-H7). `done` marks the batch that finished the whole range; the
/// caller keeps asking while it is false.
#[derive(Clone, Debug)]
pub struct LiveScanBatch {
    /// The highest fully-scanned height (the contiguous frontier from
    /// the batch's start; the store's tip when `start` was above it).
    pub scanned: u64,
    /// The scan events produced since the previous batch, in delivery
    /// order (`Tx`, `Warning`, `Done`, plus `Progress`).
    pub events: Vec<ScanEvent>,
    /// Matched payments no peer delivered even after one re-request
    /// `(txid, height)` (P3-H7, F20) whose height this batch covers —
    /// the caller caps the persisted resume point below the lowest.
    pub withheld: Vec<(Hash256, u64)>,
    /// The peers banned for bad data in the final batch (P3-H7, F22) —
    /// the caller persists each one in the address book.
    pub banned: Vec<(Endpoint, BadData)>,
    /// The whole range (all scanner passes) is scanned.
    pub done: bool,
}

/// The live half of a multi-batch scan (P4-A6-2): the connected peers,
/// the streaming scanner and the open batch's progress, kept alive
/// between [`LiveNet::scan_batch`] calls behind a per-thread slot
/// (the scanner holds non-`Send` peer/clock closures, so it cannot sit
/// in a `Mutex` inside [`LiveNet`]; the startup drives every batch of
/// one scan from a single thread — a call from a different thread
/// simply starts a fresh session from the height it was given, a safe
/// rescan, never a skip). Torn down on a watch change, a new resume
/// point, an error or the final batch.
struct ScanSession {
    /// The `LiveNet` this session belongs to: a slot left over from
    /// another instance (or a stale one) is never continued.
    store_dir: PathBuf,
    endpoints: Vec<Endpoint>,
    /// The next batch the session will serve (the last batch's
    /// `scanned` + 1) — a different start rebuilds the session.
    next_start: u64,
    /// The watch set the session was built for — a grown watch (a growth
    /// rescan pass) rebuilds it with the wider window.
    watch: WatchSet,
    /// The height the open batch started from.
    batch_base: u64,
    /// The contiguous frontier from `batch_base`: the highest height
    /// whose whole range is fully confirmed. Progress heights complete
    /// out of order (per-peer partitions), so the resume point is this
    /// frontier, not the maximum Progress height.
    ///
    /// Base-0 start (regtest: checkpoint height 0, `from == 0`): the
    /// frontier opens at 0, so height 0 is pre-counted as done before
    /// it is scanned — each batch then closes one block early (boundary
    /// off by one). Nothing is lost: the scanner still covers height 0
    /// and the resume point stays contiguous (P4-A6-F1; an `Option`
    /// frontier would fix the off-by-one but is not worth the change).
    frontier: u64,
    /// Events accumulated for the open batch (bounded by the batch size
    /// — never the whole scan, P4-A6-1; and by [`SCAN_BATCH_MAX_EVENTS`]
    /// events — P6-X64a: once the main pass is done the later scanner
    /// passes deliver without advancing the frontier, so the event cap
    /// keeps the open batch bounded while they drain).
    events: Vec<ScanEvent>,
    /// Withheld entries already handed to a batch: the scanner's list is
    /// append-only but its entries arrive out of height order, so a
    /// plain prefix cursor would double-deliver.
    handed: HashSet<(Hash256, u64)>,
    /// The endpoints the session's peers came from (the ban persistence
    /// on the final batch needs the scanner's positional bans mapped back
    /// to real endpoints, P3-H7 F22).
    peer_eps: Vec<Endpoint>,
    /// The streaming scanner (it also owns the header store and the
    /// peer worker threads — dropping the session tears the scan down).
    scanner: Scanner<StoreHeaders, StdRng>,
    /// Endpoints whose bans this session already persisted (P4F-14,
    /// finding 024): the batch-boundary drains dedupe against it so a
    /// ban lands in the address book exactly once per session.
    bans_persisted: std::collections::BTreeSet<String>,
    /// P6-X107: how the session changes its peers.
    switch: SwitchState,
    /// P6-X157-f1: the session's cursor into [`FOLLOWED_FORKS`] and the
    /// lowest fork read from it that lies above the scanner's reach (the
    /// session's headers are a copy taken at its start, so it must not scan
    /// up to that fork; see [`LiveNet::forked_under`]). P6-X157-f2: the
    /// drive in which its reach passes that fork hands nothing and ends it.
    forks: ForkWatch,
}

/// P6-X157-f1: see [`ScanSession::forks`].
#[derive(Clone, Copy, Debug, Default)]
struct ForkWatch {
    /// How many entries of [`FOLLOWED_FORKS`] the session has read.
    seen: usize,
    /// The lowest fork read so far, still above the scanner's reach.
    ahead: Option<u64>,
}

impl ForkWatch {
    /// A watch that starts reading at the forks followed from now on.
    fn now() -> Self {
        Self {
            seen: followed_forks_len(),
            ahead: None,
        }
    }

    /// P6-X157-f2: the fork read so far that a scanner which has asked for
    /// blocks up to `reach` has reached, if any.
    fn reached(&self, reach: u64) -> Option<u64> {
        self.ahead.filter(|&fork| fork <= reach)
    }
}

/// P6-X107: how a running scan session changes its peers (see
/// [`LiveNet::switch_peers`]).
#[derive(Default)]
struct SwitchState {
    /// What a replacement scanner is built from; without it the session
    /// keeps its peers to the end.
    plan: Option<SwitchPlan>,
    /// The last attempt (the scanner's clock), successful or not.
    last_try: Option<u32>,
    /// A session with fewer live peers than this is refilled. Every attempt
    /// lowers it to what is live after it, so a session that stays short is
    /// refilled once, not in a loop.
    refill_below: Option<usize>,
    /// Withheld entries of a replaced scanner, at or below the frontier,
    /// that no batch has handed out yet.
    withheld: Vec<(Hash256, u64)>,
    /// The endpoints of this session already marked slow.
    marked: BTreeSet<String>,
    /// Measured peers the session has no place for, fastest first, with the
    /// blocks they served in 1,000 s. Each is tried once.
    bench: Vec<(Endpoint, u64)>,
    /// They served slowly in this scan, whatever they show in a speed check:
    /// the last ones to dial.
    back: BTreeSet<String>,
    /// P6-X167: the stall limit of the session's scanners (it outlives a
    /// change of peers; a new session starts at [`policy::STALL_SECS`]).
    stall: StallBackoff,
}

/// P6-X167: a scan session's stall limit. On a stretch of heavy blocks (the
/// rc3l restore: full ~2 MB blocks at mainnet ~921,550-922,000) a peer whose
/// filter matches many of their txs takes longer than [`policy::STALL_SECS`]
/// for one block and is retired; the scanner that replaces it starts at the
/// same blocks with the same limit, and loses its peers there again. So each
/// stall retirement near the one that raised the limit doubles it, up to
/// [`policy::STALL_MAX_SECS`]; one elsewhere starts over at twice
/// [`policy::STALL_SECS`] (the first stall at a place costs 10 s, as before,
/// and its replacement gets 20 s); and the limit drops back once the frontier
/// is [`policy::STALL_RESET`] blocks past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StallBackoff {
    /// The height of the stall retirement that raised the limit last from
    /// [`policy::STALL_SECS`].
    at: u64,
    /// The limit, in seconds.
    secs: u32,
}

impl Default for StallBackoff {
    fn default() -> Self {
        Self {
            at: 0,
            secs: policy::STALL_SECS,
        }
    }
}

impl StallBackoff {
    /// A round of stall retirements at `height`; `true` when the limit grew.
    /// Near `at` counts only while the limit is raised: otherwise this is
    /// the first stall of a stretch, wherever `at` was.
    fn stalled(&mut self, height: u64) -> bool {
        let before = self.secs;
        if self.secs > policy::STALL_SECS && height.abs_diff(self.at) <= policy::STALL_NEAR {
            self.secs = self.secs.saturating_mul(2).min(policy::STALL_MAX_SECS);
        } else {
            self.at = height;
            self.secs = policy::STALL_SECS * 2;
        }
        self.secs > before
    }

    /// The contiguous frontier is at `frontier`: past `at` +
    /// [`policy::STALL_RESET`] the limit drops back to
    /// [`policy::STALL_SECS`].
    fn passed(&mut self, frontier: u64) {
        if frontier > self.at.saturating_add(policy::STALL_RESET) {
            self.secs = policy::STALL_SECS;
        }
    }
}

/// P6-X107: the parts of a scan session that outlive a change of peers: the
/// same headers (so the same tip), height index and partition key.
#[derive(Clone)]
struct SwitchPlan {
    headers: StoreHeaders,
    index: crate::scan::tcp::HeightIndex,
    key: policy::PartitionKey,
    /// Unix milliseconds.
    clock: Rc<dyn Fn() -> u64>,
    /// When the session's first peers were dialed (the scanner's clock).
    started: u32,
}

impl SwitchPlan {
    /// A scanner over `dialed`'s peers for `[from ..= tip]`.
    fn scanner(
        &self,
        dialed: DialedPeers,
        watch: &WatchSet,
        from: u64,
        control: ScanControl,
    ) -> Result<Scanner<StoreHeaders, StdRng>, LiveError> {
        let (clock, ms_clock) = (Rc::clone(&self.clock), Rc::clone(&self.clock));
        let scanner = Scanner::new(
            self.headers.clone(),
            dialed.peers,
            watch.clone(),
            self.key,
            rand::make_rng(),
            Box::new(move || (clock() / 1000) as u32),
            from,
            control,
        )
        .map_err(|e| LiveError::Scan(e.to_string()))?
        .with_ms_clock(Box::new(move || ms_clock()));
        // P6-F013: the session's quiet rounds block on the shared inbox
        // (waking on a peer message) instead of sleep-polling.
        Ok(scanner.attach_inbound(dialed.inbound))
    }
}

/// P6-X107: the peers a scan dial connected, in slot order, and the inbox
/// they report into.
struct DialedPeers {
    peers: Vec<Box<dyn ScanPeer>>,
    eps: Vec<Endpoint>,
    inbound: Arc<crate::scan::tcp::BoundedInbox>,
    /// The measured ones that were not dialed (see [`SwitchState::bench`]).
    bench: Vec<(Endpoint, u64)>,
}

/// What the fastest of `bench` (fastest first) serves; 0: it is empty.
fn fastest(bench: &[(Endpoint, u64)]) -> u64 {
    bench.first().map_or(0, |(_, rate)| *rate)
}

impl DialedPeers {
    fn new(bench: Vec<(Endpoint, u64)>) -> Self {
        // P6-F013 (finding 013 items 2 and 4): ONE shared bounded inbox
        // for the session's peers — each worker reports its scan payloads
        // into it (a full channel blocks the send, so TCP pushes back
        // instead of a peer queueing without limit), the scanner drains
        // it every round, and the quiet branch BLOCKS on it for one beat
        // (waking on a peer message) instead of sleep-polling.
        Self {
            peers: Vec::new(),
            eps: Vec::new(),
            inbound: crate::scan::tcp::session_inbound(),
            bench,
        }
    }
}

/// P6-X107: the endpoints a scan may dial, each list in dial order.
struct ScanCandidates {
    /// They answered the most recent handshake round, fastest first.
    measured: Vec<Endpoint>,
    /// Not measured: canonical order.
    rest: Vec<Endpoint>,
    /// Found slow within [`SLOW_PEER_SECS`]: the oldest mark first.
    slow: Vec<Endpoint>,
    /// The ones a speed check found quick, fastest first.
    quick: Vec<(Endpoint, u64)>,
}

impl ScanCandidates {
    fn all(&self) -> impl Iterator<Item = &Endpoint> {
        self.measured.iter().chain(&self.rest).chain(&self.slow)
    }
}

/// P6-X107: the running session a scan dial is for.
struct Running<'a> {
    /// Its peers.
    eps: &'a [Endpoint],
    /// Those not worth dialing again.
    avoid: &'a BTreeSet<String>,
    /// See [`SwitchState::back`].
    back: &'a BTreeSet<String>,
    /// Nobody holds it up, it only has this few peers.
    refill: Option<usize>,
}

/// P6-X107: the endpoints found slow as scan peers. It is NOT a ban: only a
/// scan's dial reads it, and it only moves them to the end of the list. Kept
/// next to the address book, best effort.
#[derive(Default)]
struct SlowPeers {
    /// Endpoint string (the `host:port` display form) → the unix second the
    /// mark ends.
    until: BTreeMap<String, u64>,
}

impl SlowPeers {
    /// The marks saved in `dir`.
    fn load(dir: &Path) -> Self {
        let path = dir.join("chain.sqlite");
        let until = match path.exists().then(|| SqliteAddressStore::open(&path)) {
            Some(Ok(store)) => store.slow_marks(),
            _ => BTreeMap::new(),
        };
        Self { until }
    }

    fn save(&self, dir: &Path) {
        let saved = SqliteAddressStore::open(&dir.join("chain.sqlite"))
            .and_then(|store| store.save_slow_marks(&self.until));
        if let Err(e) = saved {
            eprintln!("live scan: the slow peers were not saved: {e}");
        }
    }

    /// Mark `ep` slow from unix second `now`.
    fn mark(&mut self, ep: &Endpoint, now: u64) {
        self.until.retain(|_, until| *until > now);
        self.until.insert(ep.to_string(), now + SLOW_PEER_SECS);
        while self.until.len() > MAX_SLOW_PEERS {
            let Some(oldest) = self.until.iter().min_by_key(|(_, t)| **t) else {
                break;
            };
            let oldest = oldest.0.clone();
            self.until.remove(&oldest);
        }
    }

    /// `ep` is not slow any more.
    fn clear(&mut self, ep: &Endpoint) {
        self.until.remove(&ep.to_string());
    }

    /// Until when `ep` is marked, if it is at unix second `now`.
    fn marked(&self, ep: &Endpoint, now: u64) -> Option<u64> {
        self.until
            .get(&ep.to_string())
            .copied()
            .filter(|until| *until > now)
    }

    /// Split `eps` into the unmarked ones (order kept) and the marked ones,
    /// the oldest mark first.
    fn split(&self, eps: Vec<Endpoint>, now: u64) -> (Vec<Endpoint>, Vec<Endpoint>) {
        let (slow, ok): (Vec<Endpoint>, Vec<Endpoint>) = eps
            .into_iter()
            .partition(|ep| self.marked(ep, now).is_some());
        let mut slow: Vec<(u64, Endpoint)> = slow
            .into_iter()
            .map(|ep| (self.marked(&ep, now).unwrap_or(0), ep))
            .collect();
        slow.sort_by_key(|(until, _)| *until);
        (ok, slow.into_iter().map(|(_, ep)| ep).collect())
    }
}

#[cfg(test)]
type ScriptedDial = Box<dyn FnMut(&Endpoint) -> Option<Box<dyn ScanPeer>>>;

#[cfg(test)]
type ScriptedSpeed = Box<dyn FnMut(&Endpoint) -> crate::scan::speed::Probe>;

#[cfg(test)]
type ScriptedHello = Box<dyn FnMut(&Endpoint) -> Option<Duration>>;

/// P6-X107: scripted scan dials for this module's tests.
#[cfg(test)]
struct ScriptedDials {
    /// The peer behind an endpoint; `None`: the connect fails.
    dial: ScriptedDial,
    /// The endpoints that answer a handshake pass.
    up: Vec<Endpoint>,
    /// What an endpoint shows in a speed check.
    speed: ScriptedSpeed,
    /// How long an endpoint takes to answer a handshake ("hello host").
    hello: ScriptedHello,
    /// This one is a real socket: it is greeted and connected for real.
    real: Option<Endpoint>,
    /// Every endpoint dialed, and every pass ("pass of N"), with the
    /// clock's second.
    log: Vec<(u32, String)>,
    /// The scan's clock, in milliseconds.
    clock_ms: Arc<AtomicU64>,
}

#[cfg(test)]
impl ScriptedDials {
    fn note(&mut self, what: String) {
        let now = (self.clock_ms.load(Ordering::Relaxed) / 1000) as u32;
        self.log.push((now, what));
    }
}

#[cfg(test)]
thread_local! {
    static SCRIPTED_DIALS: std::cell::RefCell<Option<ScriptedDials>> =
        const { std::cell::RefCell::new(None) };
}

/// P4F-14 (finding 024): the last line of defence for ban persistence —
/// every exit path that drops the session (a slot rebuild on a watch
/// change or new resume point, a process exit, a panic) persists its
/// not-yet-persisted bans here, so a session error keeps its bans.
impl Drop for ScanSession {
    fn drop(&mut self) {
        drain_session_bans(
            &self.store_dir,
            banned_endpoints(self.scanner.bans(), &self.peer_eps),
            &mut self.bans_persisted,
        );
    }
}

/// P6-A2r: the process's dial-failure memory, on the live side. An
/// endpoint whose connect is refused, times out, or never completes a
/// handshake is skipped by every later dial round for
/// [`DIAL_FAIL_SKIP_SECS`] (a successful handshake clears the mark).
///
/// It is NOT a ban: the mark is in-process only (never persisted,
/// `banned_until` untouched), the seed list stays as it is, and the
/// address book's scoring (`settle_handshaken` / `PeerManager`) is
/// unchanged — the dial rounds consult this memory only.
#[derive(Default)]
struct DialMemory {
    /// Endpoint string (the `host:port` display form) → unix seconds of
    /// its most recent dial failure.
    failed: BTreeMap<String, u64>,
}

impl DialMemory {
    /// Record that dialing `ep` at unix second `now` failed (refused,
    /// timed out, or the handshake never completed). A repeated failure
    /// refreshes the timestamp — the skip window restarts.
    fn mark_failed(&mut self, ep: &Endpoint, now: u64) {
        self.failed.insert(ep.to_string(), now);
    }

    /// Clear the mark after a successful handshake to `ep`.
    fn clear(&mut self, ep: &Endpoint) {
        self.failed.remove(&ep.to_string());
    }

    /// Whether `ep` is still inside its [`DIAL_FAIL_SKIP_SECS`] window at
    /// unix second `now`.
    fn still_failed(&self, ep: &Endpoint, now: u64) -> bool {
        self.failed
            .get(&ep.to_string())
            .is_some_and(|t| now.saturating_sub(*t) < DIAL_FAIL_SKIP_SECS)
    }

    /// P6-A2r item 2: the endpoints a dial round dials from `eps` at unix
    /// second `now`.
    ///
    /// The unmarked (or out-of-window) endpoints keep their input order.
    /// The memory never starves a round: if skipping would leave fewer
    /// candidates than the round needs (`need` — the round's outbound
    /// slots, [`MIN_TIP_PEERS`] across distinct /16s, or
    /// [`MIN_SCAN_PEERS`]), the LEAST RECENTLY FAILED marked endpoints are
    /// taken back until `need` is reached (or the pool is exhausted).
    /// Healthy peers always keep their positions ahead of a taken-back
    /// one; taken-back ties keep input order.
    #[must_use]
    fn keep(&self, eps: &[Endpoint], need: usize, now: u64) -> Vec<Endpoint> {
        let ok: Vec<Endpoint> = eps
            .iter()
            .filter(|ep| !self.still_failed(ep, now))
            .cloned()
            .collect();
        if ok.len() >= need {
            return ok;
        }
        let mut pulled: Vec<(u64, usize, &Endpoint)> = eps
            .iter()
            .enumerate()
            .filter(|(_, ep)| self.still_failed(ep, now))
            .map(|(i, ep)| (self.failed[&ep.to_string()], i, ep))
            .collect();
        // Least recently failed first; same-second ties by input order.
        pulled.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut out = ok;
        for (_, _, ep) in pulled {
            if out.len() >= need {
                break;
            }
            out.push(ep.clone());
        }
        out
    }
}

/// Audit-pool ban hook (P2-A4): the pool runs on its own threads, so bans
/// are recorded here and applied to the address book once the pass ends.
#[derive(Default)]
struct RecordedBans {
    recorded: Mutex<Vec<(String, u64)>>,
}

impl PeerBanHook for RecordedBans {
    fn ban(&self, peer: &str, height: u64) {
        let Ok(mut rec) = self.recorded.lock() else {
            return;
        };
        rec.push((peer.to_string(), height));
    }
}

/// P3-H7 (F22): map the scanner's positional bans (peer index → reason)
/// onto the endpoints that actually connected, for [`LiveScan::banned`].
/// A slot that never connected has no endpoint and is dropped.
fn banned_endpoints(
    bans: impl IntoIterator<Item = (usize, BadData)>,
    endpoints: &[Endpoint],
) -> Vec<(Endpoint, BadData)> {
    bans.into_iter()
        .filter_map(|(i, r)| endpoints.get(i).map(|e| (e.clone(), r)))
        .collect()
}

/// P4F-14 (finding 022): reorder endpoints by their canonical rank under
/// `key` (the HMAC of each endpoint's address string, spec 06's identity
/// ordering) so a peer's partition share is a function of its IDENTITY,
/// not its connection/slot position — the same peers in a different
/// connect order get the same shares.
fn canonical_peers(key: &policy::PartitionKey, eps: &[Endpoint]) -> Vec<Endpoint> {
    if eps.len() < 2 {
        return eps.to_vec();
    }
    let names: Vec<String> = eps.iter().map(ToString::to_string).collect();
    let order = canonical_order(key, &names);
    order.iter().map(|&i| eps[i].clone()).collect()
}

/// P5-FX-016g (P4-G-F4 parity with the probe): the scan phase's dial
/// list. Peers that answered the most recent handshake round come first,
/// fastest-handshake-first — the probe's "fastest peers scan" rule (the
/// P4-G-F4 speed-up landed in `bin/scan_probe.rs` only; a birthday scan
/// dialing the fully shuffled pool measured ~6× slower than the release
/// probe that dials its four fastest seeds). Ties break by canonical
/// rank for determinism. Peers without a latency sample keep the P4F-14
/// (finding 022) canonical order as the dial loop's fallback tier — a
/// fast peer down falls through to the next-fastest. An empty measured
/// table keeps the plain P4F-14 list (a scan with no handshake round yet
/// runs exactly as before).
fn scan_dial_list(
    key: &policy::PartitionKey,
    all: &[Endpoint],
    measured: &[(Endpoint, u64)],
) -> Vec<Endpoint> {
    let in_pool: Vec<(u64, Endpoint)> = measured
        .iter()
        .filter(|(ep, _)| all.iter().any(|e| e == ep))
        .map(|(ep, ms)| (*ms, ep.clone()))
        .collect();
    if in_pool.is_empty() {
        return canonical_peers(key, all);
    }
    let mut ranked: Vec<(u64, [u8; 32], Endpoint)> = in_pool
        .into_iter()
        .map(|(ms, ep)| (ms, policy::endpoint_rank(key, &ep.to_string()), ep))
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<Endpoint> = ranked.into_iter().map(|(_, _, ep)| ep).collect();
    for ep in canonical_peers(key, all) {
        if !out.iter().any(|e| e == &ep) {
            out.push(ep);
        }
    }
    out
}

/// P4F-14 (finding 024): persist a session's not-yet-persisted scan bans
/// to the address book. Called at every batch boundary and on every
/// session exit path (`ScanSession::drop` covers the rest, including a
/// process exit or panic) — a session error must not lose its bans.
/// `already` dedupes across calls within one session's life; an open
/// failure loses the ban, not the scan (best-effort, as before).
fn drain_session_bans(
    store_dir: &Path,
    banned: Vec<(Endpoint, BadData)>,
    already: &mut std::collections::BTreeSet<String>,
) {
    let fresh: Vec<(Endpoint, BadData)> = banned
        .into_iter()
        .filter(|(ep, _)| already.insert(ep.to_string()))
        .collect();
    if fresh.is_empty() {
        return;
    }
    let now = now_unix();
    match SqliteAddressStore::open(&store_dir.join("chain.sqlite")) {
        Ok(addr) => {
            let mut mgr = PeerManager::new(addr);
            for (ep, reason) in &fresh {
                if let Err(e) = mgr.ban(ep, *reason, now) {
                    eprintln!("live scan: persisting ban for {ep} failed: {e}");
                }
            }
            eprintln!(
                "live scan: persisted {} ban(s) to the address book",
                fresh.len()
            );
        }
        Err(e) => eprintln!("live scan: opening the address book failed: {e}"),
    }
}

/// A [`ScanSink`] that appends the open batch's events (P4-A6-2) — the
/// events stay bounded by the batch size, never the whole scan
/// (P4-A6-1).
struct BatchSink<'a> {
    events: &'a mut Vec<ScanEvent>,
}

impl ScanSink for BatchSink<'_> {
    fn event(&mut self, ev: ScanEvent) {
        self.events.push(ev);
    }
}

/// P6-X157: the events a batch hands over, in an order the wallet can book.
///
/// The peers serve their shares at their own pace, so the scanner's
/// delivery order is not the chain's: a key's spend, matched by its pubkey
/// on one peer, can arrive before the coin it spends, matched by the key's
/// hash160 on another. The ledger books a spend only of a coin it holds,
/// so a spend booked first was dropped and the balance ran high until the
/// re-check found it.
///
/// - Unless `all` (the last batch, or one whose held-back txs alone reach
///   [`SCAN_BATCH_MAX_EVENTS`], see [`HeldCount`]), a `Tx` above
///   `frontier` stays in `events` for the next batch: every height up to the
///   frontier has all its matched txs delivered, a higher one may still owe
///   the coin a spend in it needs. Nothing is lost: the resume point is the
///   frontier, so a session torn down re-scans those heights.
/// - The `Tx` events handed over are sorted by height (stable); within a
///   height a tx that spends another's output comes after it (a block lists
///   its txs in that order). The other events keep their places.
fn delivery_order(events: &mut Vec<ScanEvent>, frontier: u64, all: bool) -> Vec<ScanEvent> {
    let mut out = std::mem::take(events);
    if !all {
        let (keep, go): (Vec<ScanEvent>, Vec<ScanEvent>) = out
            .into_iter()
            .partition(|ev| matches!(ev, ScanEvent::Tx { height, .. } if *height > frontier));
        *events = keep;
        out = go;
    }
    if out
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Tx { .. }))
        .nth(1)
        .is_none()
    {
        return out;
    }
    // The txs leave their cells (height, depth, event); the others stay.
    let mut cells: Vec<Option<ScanEvent>> = out.into_iter().map(Some).collect();
    let mut slots: Vec<usize> = Vec::new();
    let mut txs: Vec<(u64, u32, ScanEvent)> = Vec::new();
    for (i, cell) in cells.iter_mut().enumerate() {
        if let Some(ScanEvent::Tx { height, .. }) = cell {
            let height = *height;
            if let Some(ev) = cell.take() {
                slots.push(i);
                txs.push((height, 0, ev));
            }
        }
    }
    txs.sort_by_key(|(h, _, _)| *h);
    // Within one height: a tx's depth is one more than the deepest tx of the
    // same height whose output it spends. Relaxed until nothing moves (one
    // round per link of the longest chain; a block's chains are short).
    let mut start = 0;
    while start < txs.len() {
        let end = start
            + txs[start..]
                .iter()
                .take_while(|t| t.0 == txs[start].0)
                .count();
        if end - start > 1 {
            let ids: HashMap<Hash256, usize> = txs[start..end]
                .iter()
                .enumerate()
                .filter_map(|(k, t)| match &t.2 {
                    // P6-X162: the id arrived with the event — no re-hash.
                    ScanEvent::Tx { txid, .. } => Some((*txid, k)),
                    _ => None,
                })
                .collect();
            for _ in 0..(end - start) {
                let mut moved = false;
                for k in 0..(end - start) {
                    let deepest = match &txs[start + k].2 {
                        ScanEvent::Tx { tx, .. } => tx
                            .inputs
                            .iter()
                            .filter_map(|i| ids.get(&i.prev_out.txid))
                            .filter(|&&j| j != k)
                            .map(|&j| txs[start + j].1 + 1)
                            .max(),
                        _ => None,
                    };
                    if let Some(d) = deepest
                        && d > txs[start + k].1
                    {
                        txs[start + k].1 = d;
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            txs[start..end].sort_by_key(|t| t.1);
        }
        start = end;
    }
    for (&i, (_, _, ev)) in slots.iter().zip(txs) {
        cells[i] = Some(ev);
    }
    cells.into_iter().flatten().collect()
}

/// P6-X157-f1: how many of the open batch's events a close holds back (the
/// `Tx` events above `frontier`, see [`delivery_order`]).
fn held_back(events: &[ScanEvent], frontier: u64) -> usize {
    events
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Tx { height, .. } if *height > frontier))
        .count()
}

/// P6-X157-f1: whether the open batch is full ([`SCAN_BATCH_MAX_EVENTS`],
/// P6-X64a), counted per drive (see [`HeldCount::capped`]).
///
/// The cap counts what a close can hand over: the events at or below the
/// frontier. The txs held back above it count apart, so the ones a capped
/// close left behind never close the next batch at once with nothing new.
/// When the held-back txs alone reach the cap, the batch is full too, and
/// then its close hands everything (the bound on the open batch wins over
/// the order there).
#[derive(Default)]
struct HeldCount {
    /// The events counted so far, and the frontier they were counted at.
    counted: Option<(usize, u64)>,
    /// How many of them are held back.
    held: usize,
}

impl HeldCount {
    /// Whether `events` fill the batch at `frontier`. Below the cap nothing
    /// is counted; above it only the new events are, until the frontier
    /// moves (at most once per block).
    fn capped(&mut self, events: &[ScanEvent], frontier: u64) -> bool {
        if events.len() < SCAN_BATCH_MAX_EVENTS {
            return false;
        }
        self.held = match self.counted {
            Some((len, f)) if f == frontier && len <= events.len() => {
                self.held + held_back(&events[len..], frontier)
            }
            _ => held_back(events, frontier),
        };
        self.counted = Some((events.len(), frontier));
        self.held >= SCAN_BATCH_MAX_EVENTS || events.len() - self.held >= SCAN_BATCH_MAX_EVENTS
    }
}

/// P6-X157-f1: the forks the header store followed in this process, by store
/// directory, in order (appended by [`LiveNet::truncate_follow`]; a fork is
/// rare, so the list stays short). A scan session reads the ones after its
/// own cursor at each batch boundary (see [`LiveNet::forked_under`]).
static FOLLOWED_FORKS: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

/// P6-X157-f1: the length of [`FOLLOWED_FORKS`] (a new session's cursor).
fn followed_forks_len() -> usize {
    FOLLOWED_FORKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len()
}

/// P6-X157-f1: note a fork the header store at `dir` followed.
fn note_followed_fork(dir: &Path, fork: u64) {
    FOLLOWED_FORKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((dir.to_path_buf(), fork));
}

#[cfg(test)]
mod x157_order_tests {
    //! P6-X157: a batch hands its txs over in block order.

    use super::*;
    use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};

    /// A tx spending `prev:0`, paying `tag` to a dummy script.
    fn tx(prev: Hash256, tag: u8) -> RawTx {
        RawTx {
            version: 2,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: prev,
                    vout: 0,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_ffff,
            }],
            outputs: vec![TxOut {
                script: vec![0x51, tag],
                value: 1_000,
            }],
            nlocktime: 0,
            extra_payload: Vec::new(),
        }
    }

    fn at(tx: &RawTx, height: u64) -> ScanEvent {
        ScanEvent::Tx {
            tx: tx.clone(),
            height,
            block_hash: Hash256::ZERO,
            txid: tx.txid(),
        }
    }

    /// What the events are, in order: a tx by (height, its tag), the rest
    /// by kind.
    fn shape(evs: &[ScanEvent]) -> Vec<String> {
        evs.iter()
            .map(|ev| match ev {
                ScanEvent::Tx { tx, height, .. } => format!("{height}:{}", tx.outputs[0].script[1]),
                ScanEvent::Progress { height } => format!("p{height}"),
                ScanEvent::Warning { .. } => "w".to_owned(),
                ScanEvent::Done => "done".to_owned(),
            })
            .collect()
    }

    /// The spend at 13 (one peer) arrives before its coin at 10 (another
    /// peer): handed over coin first. A tx above the frontier waits for the
    /// next batch; the other events keep their places. Within one height a
    /// tx that spends another's output comes after it.
    #[test]
    fn x157_a_spend_delivered_before_its_coin_is_handed_after_it() {
        let coin = tx(Hash256::from_stored([1; 32]), 1);
        let spend = tx(coin.txid(), 2);
        let later = tx(Hash256::from_stored([3; 32]), 3);
        let parent = tx(Hash256::from_stored([4; 32]), 4);
        let child = tx(parent.txid(), 5);
        let grandchild = tx(child.txid(), 6);
        let mut events = vec![
            at(&spend, 13),
            ScanEvent::Progress { height: 9 },
            at(&later, 20),
            ScanEvent::Warning {
                message: "x".to_owned(),
            },
            at(&coin, 10),
        ];
        let out = delivery_order(&mut events, 15, false);
        assert_eq!(shape(&out), ["10:1", "p9", "w", "13:2"]);
        assert_eq!(
            shape(&events),
            ["20:3"],
            "above the frontier: the next batch's"
        );

        events.extend([at(&grandchild, 22), at(&child, 22), at(&parent, 22)]);
        let out = delivery_order(&mut events, 30, false);
        assert_eq!(shape(&out), ["20:3", "22:4", "22:5", "22:6"]);
        assert!(events.is_empty());

        let mut events = vec![
            at(&spend, 13),
            at(&later, 40),
            at(&coin, 10),
            ScanEvent::Done,
        ];
        let out = delivery_order(&mut events, 15, true);
        assert_eq!(
            shape(&out),
            ["10:1", "13:2", "40:3", "done"],
            "the last batch hands all"
        );
        assert!(events.is_empty());
    }
}

// ---------------------------------------------------------------------------
// P6-A2e: per-phase freshness (finding 023) — a relaunched process skips
// work that is still valid. Two phases carry state that outlives the
// process: the stored spork set (a refresh younger than the TTL is good
// enough) and the "ChainLocks not live" report (kept when the last
// ACCEPTED ChainLock is more than `cl_live_window` behind the tip and the
// peers announce the SAME best clsig the last process saw — instead of
// paying the guard's quorum-history verification every round). SML stays
// incremental as it already is.

/// `meta` key: unix seconds of the last fully-verified spork refresh.
const META_SPORKS_REFRESHED_AT: &str = "sporks_refreshed_at";
/// `meta` key: the best clsig announcement the last process saw, as
/// `<height>:<block hash, display hex>` (the announcement identity —
/// height + block hash; the signature is not part of it).
const META_CL_BEST_CLSIG: &str = "cl_best_clsig";

/// The persisted best clsig announcement: `(height, block_hash)`.
type ClsigAnnouncement = (u32, Hash256);

/// Read one `meta` row (`None` on absent key; other errors log and
/// degrade to `None` — freshness is an optimisation, never a blocker).
fn meta_get(db: &Connection, key: &str) -> Option<String> {
    match db.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    }) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => {
            eprintln!("live: phase-freshness: reading {key} failed: {e}");
            None
        }
    }
}

/// Write one `meta` row (upsert; a failure logs — the next process
/// simply re-runs the full phase).
fn meta_set(db: &Connection, key: &str, value: &str) {
    if let Err(e) = db.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    ) {
        eprintln!("live: phase-freshness: writing {key} failed: {e}");
    }
}

/// Read one `meta` row as unix seconds (`None` on absent key; other
/// errors log and degrade to `None` — freshness is an optimisation,
/// never a blocker).
fn meta_get_u64(db: &Connection, key: &str) -> Option<u64> {
    meta_get(db, key)?.parse::<u64>().ok()
}

/// Record one unix-seconds `meta` row (upsert; a failure logs — the next
/// process simply re-runs the full phase).
fn meta_set_u64(db: &Connection, key: &str, value: u64) {
    meta_set(db, key, &value.to_string());
}

/// The spork phase's freshness decision: `true` when the stored set
/// should be refreshed (last refresh unknown or at least
/// [`SPORK_FRESH_SECS`] old — the burst runs); `false` skips it.
pub(crate) fn spork_refresh_due(last_refreshed_at: Option<u64>, now: u64) -> bool {
    last_refreshed_at.is_none_or(|t| now.saturating_sub(t) >= SPORK_FRESH_SECS)
}

/// The ChainLock phase's freshness decision: `true` when this process
/// keeps the "not live" report instead of running the guard's
/// verification — the last ACCEPTED ChainLock (`last_accepted`, from the
/// `chainlocks` table) is more than `live_window` behind `tip`, AND the
/// probed best clsig is the same announcement the last process saw
/// (`last_best`, height + block hash). A first process (no `last_best`)
/// or one without an accepted CL yet (`last_accepted == 0`) always
/// verifies — and so does any gap within the window (`is_live` would
/// report Live anyway).
pub(crate) fn cl_keep_not_live(
    tip: u64,
    live_window: u32,
    last_accepted: u32,
    last_best: Option<&ClsigAnnouncement>,
    probed: &Clsig,
) -> bool {
    if last_accepted == 0 {
        return false;
    }
    if tip.saturating_sub(u64::from(last_accepted)) <= u64::from(live_window) {
        return false;
    }
    last_best.is_some_and(|(h, x)| *h == probed.height.max(0) as u32 && *x == probed.block_hash)
}

/// Read the persisted best clsig announcement (see [`META_CL_BEST_CLSIG`]).
fn read_clsig_announcement(db: &Connection) -> Option<ClsigAnnouncement> {
    let s = meta_get(db, META_CL_BEST_CLSIG)?;
    let (h, hex) = s.split_once(':')?;
    let h = h.parse::<u32>().ok()?;
    let x = Hash256::from_display_hex(hex).ok()?;
    Some((h, x))
}

/// Persist the best clsig announcement this process saw (the next
/// process's short-circuit compares against it).
fn write_clsig_announcement(db: &Connection, c: &Clsig) {
    let h = c.height.max(0) as u32;
    meta_set(
        db,
        META_CL_BEST_CLSIG,
        &format!("{h}:{}", c.block_hash.to_display_hex()),
    );
}

/// The live network side (PLAN §5.2). One instance per wallet; the
/// runtime is built in [`LiveNet::new`] and the phase methods below are
/// the whole surface. The PoW policy (and its background audit pool) is
/// built on first use and **outlives each `headers()` call** (P4-G-F2):
/// a startup pass enqueues the post-checkpoint audits and returns as soon
/// as the tip window is verified; the pool keeps hashing while the wallet
/// is in steady state, and every steady round — the pump's header resync
/// (`LiveSide::pump` every 30 s / new tip, via [`LiveNet::headers`]) —
/// collects what settled, advances the persisted `pow_audited_through`
/// mark and rolls back + bans on a failure. A new process starts with an
/// empty pool: its first pass requeues the stored headers above the
/// persisted mark (driver step 3b) and resumes the audit (P3-H3 decision 4).
pub struct LiveNet {
    rt: OwnRt,
    chain: Chain,
    params: Params,
    net: &'static NetworkParams,
    /// The chain directory (`<data_dir>/<chain>`); holds `chain.sqlite` +
    /// `headers.dat` directly (the probes' `--dir` convention).
    store_dir: PathBuf,
    endpoints: Vec<Endpoint>,
    ban_hook: Arc<RecordedBans>,
    /// Peers that answered header-pass handshakes — `(endpoint, score)` —
    /// cumulative across passes (P4-A2-F1): filled by `headers_async` via
    /// `settle_handshaken`, carrying earlier entries over and dropping a
    /// peer that fails a pass's handshake; the later phases (`sporks`,
    /// `fetch_clsigs`, …) try them first, not the raw endpoint list
    /// (P4-A2-1 decisions 1+3).
    handshaken: Mutex<Vec<(Endpoint, f64)>>,
    /// P5-FX-016g (P4-G-F4 parity): the raw handshake latencies (ms) of
    /// the peers that answered the last header-pass round — set by
    /// `headers_async` from the round's results (the same table the
    /// header batcher sorts by, P4-G-F3 decision 1). The scan phase dials
    /// them fastest-first (`scan_dial_list`) — the probe's "fastest peers
    /// scan" rule.
    last_handshake_ms: Mutex<Vec<(Endpoint, u64)>>,
    /// P6-X107: the peers wired after a refill round, for
    /// [`Self::take_refilled`].
    refilled: Mutex<Option<Vec<Endpoint>>>,
    /// P6-X107: the endpoints found slow as scan peers — picked last by a
    /// scan's dial, nothing else.
    slow_peers: OnceLock<Mutex<SlowPeers>>,
    /// P6-X107: when the tip probe last ran a refill round (unix seconds).
    last_refill: AtomicU32,
    /// The persistent PoW policy (owns the background audit pool), built
    /// on first use (P4-G-F2 decision 2). `None` until the first
    /// `headers()` call; a build failure (thread-spawn error) leaves it
    /// `None` so the next call retries. Cloned per call — the clone shares
    /// the pool, so audits outlive each pass.
    policy: Mutex<Option<PowPolicy>>,
    /// Per-call budget for the header pass loop (P4F-10, Fable F019):
    /// [`HEADERS_DEADLINE`] by default; tests shorten it with
    /// [`with_headers_deadline`](Self::with_headers_deadline).
    headers_deadline: Duration,
    /// P4F-11 (decision 2): the last fork this LiveNet actually followed
    /// — `(fork point, the branch's first header at fork+1)`. A verdict
    /// for the same height with the same first header is a re-follow of
    /// a branch already in the store: it never truncates the store again
    /// ("no follow to the same height twice without new headers").
    last_follow: Mutex<Option<(u64, Hash256)>>,
    /// The last steady-state tip probe's handshake results (P4F-13,
    /// Fable F020): `(unix secs, results)` from [`peer_tips`](Self::peer_tips).
    /// A `headers` pass that follows the probe in the same pump round
    /// reuses them on pass 1 instead of dialing every peer a second
    /// time — a quiet round opens at most one connection per peer.
    last_probe: Mutex<Option<TipProbe>>,
    /// Routing for every P2P connection this side opens (PLAN §5.3,
    /// P4F-12): `Proxy::None` is direct; a `Proxy::Socks5` address means
    /// every connect — handshakes, header/segment fetches, SML, sporks,
    /// ChainLock, scan peers — goes through the proxy, and a proxy failure
    /// is a connection error, never a silent direct fallback
    /// (decision 2, fail closed).
    proxy: Proxy,
    /// Fable 016 (D3): the lowest block height the open wallets need
    /// covered ("cover from"). `None` keeps the legacy base rule (a cold
    /// store starts at the newest checkpoint older than a day, regtest
    /// at genesis); `Some(h)` starts a cold store at the newest
    /// checkpoint at or below `h`, and extends an existing store DOWN
    /// to that checkpoint when its base sits above it (PLAN §5.4 — the
    /// restore case is `Some(0)`, full history). Atomic: the runtime
    /// (P5-FX-016b) tells the side its cover height at each header pass
    /// — the wallet's birthday is unknown until the restore runs — so
    /// the value is set after construction, not only via
    /// [`LiveNet::with_cover_from`] (`u64::MAX` = unset).
    cover_from: AtomicU64,
    /// P6-X52b (X34 review C4): the current header pass stored at least
    /// one batch of a downward extension ([`LiveTip::extension_progressed`]).
    /// Cleared when a pass starts; set by `extend_down`'s persist step.
    extension_progressed: AtomicBool,
    /// P4F-15 (finding 031): the cached smartnode endpoints —
    /// `(SML snapshot height, row merkle root, list)`. The list is
    /// rebuilt only when the stored SML snapshot changes (a cheap row
    /// read, not the whole-snapshot deserialisation, decides that),
    /// not on every `ordered_endpoints` call (once per phase, per round).
    smartnodes: Mutex<Option<SmartnodeCache>>,
    /// P4F-15 (finding 031): the mempool phase's stored-header index —
    /// built once per tip, extended (new headers only) when the tip
    /// grows, rebuilt when the base or tip hash moves (a fork follow).
    /// Quiet rounds reuse it without decoding a single header.
    mempool_index: Mutex<Option<Arc<MempoolCache>>>,
    /// P6-A2b2 (finding 023): the mempool phase's bloom sessions, held
    /// across pump rounds — a quiet round reuses them (no reconnect, no
    /// fresh `mempool` dump: the installed filters keep relaying
    /// matching txs as trickle `inv`s between rounds) and a dropped
    /// session reconnects on the next round exactly as a fresh call did
    /// before.
    mempool_sessions: Mutex<Option<MempoolSessions>>,
    /// P6-A2b item 2: the tip probe's widening flag — a round whose
    /// responders disagreed (spread > [`PROBE_SPREAD`]), or that saw a
    /// new tip above the stored one, widens the NEXT round to all
    /// endpoints (and only that round: a quiet wide round narrows again).
    probe_wide: AtomicBool,
    /// P6-A2b item 2: the tip probe's rotation counter — each quiet
    /// round probes a cyclic window of [`PROBE_SUBSET`] endpoints
    /// starting here, so with `N` endpoints every endpoint is probed
    /// within `N / PROBE_SUBSET` quiet rounds without one round
    /// re-handshaking the whole list.
    probe_round: AtomicU64,
    /// P6-A2r: the process's dial-failure memory — an endpoint whose
    /// dial failed in this process is skipped by every later dial round
    /// for [`DIAL_FAIL_SKIP_SECS`] (a successful handshake clears the
    /// mark; the floor logic in [`DialMemory::keep`] never starves a
    /// round, see there).
    dial_memory: Mutex<DialMemory>,
}

/// A cached tip probe (P4F-13, Fable F020): unix-seconds timestamp plus
/// the per-peer handshake results of one [`LiveNet::peer_tips`] call.
type TipProbe = (u32, Vec<(Endpoint, Option<u64>, u64)>);

/// P4F-15 (finding 031): the cached smartnode endpoints —
/// `(SML snapshot height, row merkle root, list)`.
type SmartnodeCache = (i64, [u8; 32], Vec<Endpoint>);

/// P4F-15 (finding 031): the mempool phase's shared header index. The
/// `pairs` vec covers `base..=tip` (the verifier's SML header source);
/// `by_hash` answers the cycle-hash and merkleblock lookups in O(1)
/// instead of a linear `find` over the vecs (one build per tip change,
/// never per round). Both sit behind `Arc`s: the lookup closures and
/// the round's verifier clone the refs, the next round re-keying only
/// when the tip (height AND hash — a fork follow at equal height must
/// invalidate) or the base moved.
struct MempoolCache {
    tip: u64,
    base: u64,
    /// The stored tip's hash (the fork-follow guard for the key).
    tip_hash: Hash256,
    pairs: Arc<RwLock<Vec<(u64, BlockHeader)>>>,
    by_hash: Arc<HashMap<Hash256, (u64, Hash256)>>,
}

/// P6-A2b2 (finding 023): the held mempool bloom sessions (one entry per
/// session; `peers`/`endpoints`/`mempool_requested` in lockstep). A
/// round that reuses them sends nothing but drains the relays — the
/// installed filters already cover [`MempoolSessions::watch`] and the
/// peers' Core-side filters keep queueing matching txs as trickle
/// `inv`s; a round whose watch set, peer set or peer count changed
/// reloads the filters (and only then) and asks for the `mempool` dump
/// once per still-unserved session.
struct MempoolSessions {
    peers: Vec<TcpScanPeer>,
    endpoints: Vec<Endpoint>,
    mempool_requested: Vec<bool>,
    /// The watch set the installed filters cover — a change reloads.
    watch: WatchSet,
    /// The endpoint list (canonical order) the filters were last loaded
    /// for: equal to `endpoints` means the peer set is unchanged since
    /// the last `filterload`, so a matching `watch` needs no reload.
    /// Its length is also the peer count the split was computed for —
    /// a change reloads too (the shares move with `n`).
    loaded_endpoints: Vec<Endpoint>,
    /// The height index the held sessions share (the peers' clones
    /// share its arc — a rebuild replaces it; survivors keep theirs,
    /// which only feeds the mempool phase's connect checks).
    index: Option<crate::scan::tcp::HeightIndex>,
}

/// P6-A2b2 (finding 023): a lease over a held [`TcpScanPeer`] — the
/// round's [`MempoolWatcher`] drives the session without moving it, so
/// the session survives the `mempool()` call and the next round reuses
/// it while it stays up.
struct PeerLease<'a> {
    inner: &'a mut TcpScanPeer,
}

impl ScanPeer for PeerLease<'_> {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
        self.inner.load_filter(filter)
    }
    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
        self.inner.request_filtered_blocks(heights)
    }
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        self.inner.request_txs(txids)
    }
    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
        self.inner.add_elements(items)
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        self.inner.next_message()
    }
    fn failure_reason(&self) -> Option<String> {
        self.inner.failure_reason()
    }
    fn dead(&self) -> bool {
        self.inner.dead()
    }
    fn exhausted(&self) -> bool {
        self.inner.exhausted()
    }
    fn disconnect(&mut self) {
        self.inner.disconnect()
    }
}

impl MempoolPeer for PeerLease<'_> {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        self.inner.request_mempool()
    }
    fn request_invs(&mut self, invs: &[Inv]) -> Result<(), PeerError> {
        self.inner.request_invs(invs)
    }
    fn extend_heights(&mut self, headers: &dyn HeaderProvider) -> Result<(), PeerError> {
        self.inner.extend_heights(headers)
    }
}

// P4-A6-2: the open scan session of the current thread (see
// [`ScanSession`]). `Cell` because the session is not `Send`; the
// startup runs synchronously, so one thread owns a session start to
// finish.
thread_local! {
    static SCAN_SESSION: std::cell::Cell<Option<ScanSession>> =
        const { std::cell::Cell::new(None) };
}

/// Unix seconds (the probes' local helper; `u32` keeps checkpoint-`time`
/// comparisons cast-free).
fn now_unix() -> u32 {
    (now_unix_ms() / 1000) as u32
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Append a candidate to the slot list, deduping by endpoint key — the
/// first (best-tier) occurrence wins (P4-A2-1).
fn push_slot(
    slots: &mut Vec<PeerSlot>,
    seen: &mut BTreeSet<String>,
    endpoint: Endpoint,
    tier: PeerTier,
    score: f64,
) {
    let key = endpoint_key(&endpoint);
    if seen.insert(key) {
        slots.push(PeerSlot {
            endpoint,
            tier,
            score,
        });
    }
}

/// Decode a 160-hex-char header stream (the checkpoint table's embedded
/// warm-window encoding; `sync_probe` keeps its own copy of this).
fn decode_hex160(s: &str) -> Result<Vec<u8>, LiveError> {
    let b = s.as_bytes();
    if b.len() != 160 {
        return Err(LiveError::Sync(format!(
            "header hex is {} chars, expected 160",
            b.len()
        )));
    }
    let nib = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(80);
    for pair in b.chunks(2) {
        let hi = nib(pair[0]);
        let lo = pair.get(1).and_then(|c| nib(*c));
        let (Some(hi), Some(lo)) = (hi, lo) else {
            return Err(LiveError::Sync("header hex is not valid hex".to_string()));
        };
        out.push(hi * 16 + lo);
    }
    Ok(out)
}

/// The chain directory's stored headers as a [`HeaderProvider`] for the
/// BIP37 scanner (P3-B4-7): on-demand reads over the mmap'd `headers.dat`
/// instead of loading the whole range into a `MemoryHeaders`. The dat is
/// offset (`base ..= tip`), so an in-memory provider would need ~1.35M
/// dummy records on mainnet; the store already holds every header the
/// sync driver fetched and verified, so the scanner validates against
/// those directly (no re-fetch).
#[derive(Clone)]
struct StoreHeaders {
    /// Shared: a scan session that changes its peers (P6-X107) hands the
    /// same store to the new scanner, so the chain view and the tip stay.
    store: Rc<Store>,
}

impl HeaderProvider for StoreHeaders {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        let raw = self.store.dat.raw_at(height)?;
        BlockHeader::decode(&mut Decoder::new(&raw)).ok()
    }

    fn tip(&self) -> Option<u64> {
        self.store.dat.tip_height()
    }
}

/// PLAN §5.2 step 6: whether the clsig at `h` can be pinned — its guard
/// window `h − offset..=h` sits fully inside the stored header range
/// `[base, tip]`. A lock we cannot pin (fresh wallet: the store starts at
/// the newest checkpoint, far above mainnet's live lock) means
/// no-ChainLock mode, not an error. Pure: no I/O, no network, no store.
fn guard_chain_stored(h: u64, offset: u64, base: u64, tip: u64) -> bool {
    h >= offset && h.saturating_sub(offset) >= base && h <= tip
}

/// The height a clsig reports as the pinned ChainLock: `Some(h)` only
/// when the lock is live at our tip — verified and inside the live
/// window. The ledger marks every mined tx at or below the reported
/// height Final (`cl_ok`), so an unverified (possibly forged) clsig must
/// never carry a height. Pure: no I/O, no network, no store.
fn pinned_height(height: u64, live: bool) -> Option<u64> {
    live.then_some(height)
}

/// P4F-15 (finding 031): ONE open chain store per chain directory per
/// process, shared by every `LiveNet` phase AND the rl-core
/// `SpvRuntime` (both run in the same process over the same directory).
///
/// Before, each steady-state call (`tip_height`, `ordered_endpoints`'s
/// SML read, `mempool`, the runtime's `rebuild_tip_window` and
/// `note_verified_header_time`, …) opened a fresh `Store` — a SQLite
/// connection plus the WHOLE `headers.dat` re-read into a buffer on
/// every round (≥ 8 opens per 5 s pump round, ~118 MB re-reads each on
/// a full-history mainnet store). Now the directory resolves to one
/// pool entry; a still-current slot is reused as-is.
///
/// Freshness: a slot remembers the on-disk `headers.dat` length it was
/// opened at. Any append/truncate by ANOTHER handle (the header-run
/// driver owns its own store so it can `open_cold` and append) changes
/// the length and forces one reopen — exactly what today's per-call
/// opens did, minus the re-reads on the unchanged-tip rounds.
pub mod shared_store {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

    use crate::store::{Store, StoreError};

    /// Why a shared store could not be produced for a directory.
    #[derive(Debug)]
    pub enum ShareError {
        /// The directory has no initialised store yet (`chain.sqlite`
        /// missing) — the cold-open path belongs to the header run.
        MissingStore(PathBuf),
        /// P6-X82 (X45d review C2): `chain.sqlite` exists but holds no
        /// checkpoint rows — an uninitialised store whose cold start
        /// never seeded them (`Store::open` re-validates the table on
        /// every open, so this surfaces until
        /// [`crate::store::Store::open_cold`] seeds the rows). P6-X82b
        /// (X82 review F1): also a store whose cold open was killed
        /// between seeding the rows and writing `base_height` (rows
        /// present, no base) — while its dat is absent or empty; with
        /// records in the dat the error stays [`Self::Other`] (a cold
        /// open would stamp over a live store). Like
        /// [`Self::MissingStore`] it is one of the two UNINITIALISED
        /// shapes the header run may cold-open through — and no other
        /// `Store::open` failure may (a corrupt dat or a SQL error
        /// there would be papered over by a cold open).
        Uninitialised(PathBuf),
        /// Anything else the open failed with (io, sqlite, corruption).
        Other(String),
    }

    impl std::fmt::Display for ShareError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::MissingStore(dir) => write!(f, "no chain store in {}", dir.display()),
                Self::Uninitialised(dir) => {
                    write!(
                        f,
                        "no initialised store in {} (checkpoint rows missing)",
                        dir.display()
                    )
                }
                Self::Other(msg) => write!(f, "{msg}"),
            }
        }
    }

    struct Entry {
        dir: PathBuf,
        slot: Mutex<Option<Slot>>,
        /// Cumulative fresh `Store::open`s for this directory (tests /
        /// the card's open-count evidence).
        opens: AtomicU64,
    }

    struct Slot {
        /// On-disk `headers.dat` length at the open (see the module docs).
        file_len: u64,
        store: Store,
    }

    static POOL: LazyLock<Mutex<HashMap<PathBuf, Arc<Entry>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// A handle to one directory's pool entry (cheap: an `Arc` lookup).
    pub struct SharedStore(Arc<Entry>);

    /// A lease of the pool's open store: the same allocation the pool
    /// holds, returned automatically on every exit path (its `Drop`) so
    /// the next caller reuses it instead of re-reading the dat.
    #[must_use]
    pub struct StoreLease {
        entry: Arc<Entry>,
        /// `None` once consumed via `into_inner` (so `Drop` does not
        /// also return it to the pool).
        store: Option<Store>,
    }

    impl std::fmt::Debug for SharedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_tuple("SharedStore").field(&self.0.dir).finish()
        }
    }

    impl Drop for StoreLease {
        /// Return the store to the pool: the next steady-state call
        /// reuses this buffer (one open per directory, not per round).
        fn drop(&mut self) {
            let Some(store) = self.store.take() else {
                return;
            };
            let mut slot = self.entry.slot.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(Slot {
                file_len: SharedStore::dat_len(&self.entry),
                store,
            });
        }
    }

    impl StoreLease {
        /// The leased store (a mutable view, valid while the lease
        /// lives; `None` only if the pool produced none, which
        /// [`SharedStore::lease`] already reports as an error).
        pub fn store_mut(&mut self) -> Option<&mut Store> {
            self.store.as_mut()
        }
    }

    impl SharedStore {
        /// The pool entry for `dir` (created on first use).
        pub fn for_dir(dir: &Path) -> Arc<Self> {
            let mut pool = POOL.lock().unwrap_or_else(|p| p.into_inner());
            let entry = pool.entry(dir.to_path_buf()).or_insert_with(|| {
                Arc::new(Entry {
                    dir: dir.to_path_buf(),
                    slot: Mutex::new(None),
                    opens: AtomicU64::new(0),
                })
            });
            Arc::new(SharedStore(Arc::clone(entry)))
        }

        fn dat_len(entry: &Entry) -> u64 {
            std::fs::metadata(entry.dir.join("headers.dat"))
                .map(|m| m.len())
                .unwrap_or(0)
        }

        /// No dat, or one without a byte; a dat whose length can't be read is
        /// neither.
        fn dat_is_empty(entry: &Entry) -> bool {
            match std::fs::metadata(entry.dir.join("headers.dat")) {
                Ok(m) => m.len() == 0,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            }
        }

        /// A current slot: the warm one when the dat is unchanged on
        /// disk, otherwise a fresh open (slot replaced in place).
        fn ensure(entry: &Entry) -> Result<MutexGuard<'_, Option<Slot>>, ShareError> {
            let mut slot = entry.slot.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(s) = slot.as_ref() {
                if Self::dat_len(entry) == s.file_len {
                    return Ok(slot);
                }
                // Another handle grew or truncated the dat since we
                // opened: reopen once (today's per-call behaviour), the
                // unchanged rounds stay re-read-free.
                *slot = None;
            }
            let store = match Store::open(&entry.dir) {
                Ok(s) => s,
                // The two UNINITIALISED shapes (X45d review C2): no
                // `chain.sqlite`, or one whose checkpoint table the
                // cold start never seeded. Each keeps its own variant
                // so the header run can cold-open through exactly these
                // — every other open failure (a corrupt dat, a SQL
                // error) is not an uninitialised store, and a cold open
                // there would overwrite, not repair.
                Err(StoreError::MissingStore { .. }) => {
                    return Err(ShareError::MissingStore(entry.dir.clone()));
                }
                Err(StoreError::MissingCheckpoint { .. }) => {
                    return Err(ShareError::Uninitialised(entry.dir.clone()));
                }
                // P6-X82b (X82 review F1): a cold open killed between
                // seeding the checkpoint rows and writing
                // `base_height` leaves rows without a base — an
                // uninitialised store too, so the header run cold-opens
                // it (the old code surfaced it as a plain error and
                // nothing repaired it). Only while the dat is absent or
                // empty: records in the dat mean a live store lost its
                // base, and a cold open there would stamp over it —
                // that stays surfaced.
                Err(StoreError::MissingMeta { key: "base_height" })
                    if Self::dat_is_empty(entry) =>
                {
                    return Err(ShareError::Uninitialised(entry.dir.clone()));
                }
                Err(e) => return Err(ShareError::Other(e.to_string())),
            };
            entry.opens.fetch_add(1, Ordering::SeqCst);
            *slot = Some(Slot {
                file_len: Self::dat_len(entry),
                store,
            });
            Ok(slot)
        }

        /// Run `f` with the directory's open store (opened fresh when no
        /// current one exists). The slot stays warm for the next caller.
        pub fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> R) -> Result<R, ShareError> {
            let mut slot = Self::ensure(&self.0)?;
            let Some(s) = slot.as_mut() else {
                unreachable!("ensure left a slot");
            };
            Ok(f(&mut s.store))
        }

        /// Take the open store out for a LONG-LIVED owner (a scan
        /// session, a mempool round, an Electrum exchange): zero
        /// re-reads when the pool is warm; one fresh open when not.
        /// The owner's store dies with the owner — the next caller
        /// reopens (rare, bounded by session/round ends).
        pub fn take_store(&self) -> Result<Store, ShareError> {
            let mut slot = Self::ensure(&self.0)?;
            let Some(s) = slot.take() else {
                unreachable!("ensure left a slot");
            };
            Ok(s.store)
        }

        /// Lease the open store: same as [`Self::take_store`], but the
        /// store goes back to the pool on drop, so back-to-back calls
        /// (the runtime's per-Tip bookkeeping) share one buffer.
        pub fn lease(&self) -> Result<StoreLease, ShareError> {
            let store = self.take_store()?;
            Ok(StoreLease {
                entry: Arc::clone(&self.0),
                store: Some(store),
            })
        }

        /// Cumulative fresh opens for this directory (test hook + the
        /// card's per-round open-count evidence).
        #[must_use]
        pub fn opens(&self) -> u64 {
            self.0.opens.load(Ordering::SeqCst)
        }
    }
}

/// The embedded seeds for `chain` (mainnet: the committed
/// `seeds/mainnet.json`, 10226 entries only; other chains: none).
/// Re-exported through `rl-core` (`rl_core::embedded_seeds`) so the CLI
/// can wire a broadcaster on mainnet without `--connect` (P3-G-F2).
pub fn embedded_seeds(chain: Chain) -> Vec<Endpoint> {
    match chain {
        Chain::Mainnet => {
            let v: serde_json::Value = match serde_json::from_str(EMBEDDED_SEEDS) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("live: embedded seeds unreadable: {e}");
                    return Vec::new();
                }
            };
            v.get("seeds")
                .and_then(|s| s.as_array())
                .into_iter()
                .flatten()
                .filter_map(|s| {
                    let host = s.get("host")?.as_str()?.to_string();
                    let port = s.get("port")?.as_u64()? as u16;
                    (host.is_empty() || port != MAINNET_P2P_PORT)
                        .then(|| {
                            eprintln!("live: skipping embedded seed {host}:{port} (10226 only)")
                        })
                        .is_none()
                        .then(|| Endpoint::new(host, port))
                })
                .collect()
        }
        Chain::Regtest => Vec::new(),
    }
}

/// The /16 network keys the live mempool installs for the second-relay
/// gate ([`MempoolWatcher::with_peer_networks`]), derived from the dialed
/// endpoints (IPv4 first two octets; a hostname is its own network).
///
/// P4-A2-F3: whether they are installed at all is decided from the chain
/// params, never from the addresses — a local regtest harness is ONE /16
/// (every peer is `127.0.0.1`), so under the gate no relay could ever
/// leave a tx `Unverified`. Regtest runs the legacy two-distinct-peers
/// rule (`None`); mainnet keeps the gate (F17's rest, P4-A2-4).
pub fn relay_networks(chain: Chain, eps: &[Endpoint]) -> Option<Vec<u64>> {
    (chain != Chain::Regtest).then(|| eps.iter().map(|ep| sixteen_key(&ep.host)).collect())
}

/// The getheaders result cap for the extension's batch fetch — Core's
/// `MAX_HEADERS_RESULTS` (spec 10), the driver download loop's bound.
const EXT_MAX_HEADERS: usize = 2000;

/// Per-batch fetch timeout for the extension (the driver's
/// `BATCH_FETCH_TIMEOUT` value).
const EXT_BATCH_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// P5-FX-016f (PLAN §3.3): "The client starts sync `60` headers before a
/// checkpoint so DGW always has its window" — Core's `DGWBlocksAvg`
/// (mainnet 60, `PowParams::MAINNET`). A sync from any checkpoint base
/// without embedded pre-headers fetches this many headers below the base
/// before its first diffbits gate.
pub const DGW_WINDOW: u64 = crate::pow::PowParams::MAINNET.dgw_blocks_avg;

/// Fable 016 (D3) / PLAN §5.4: the downward extension's fetch core.
///
/// Fetches and gate-verifies the header range `[a..b)` — `a` an
/// embedded checkpoint row (0: genesis), `b` the store's current base
/// (also a row) — with the driver's checkpoint-anchored rules:
/// - at a fresh start (`start == a`) the anchor is fetched by hash
///   (the row's hash; genesis for `a == 0`) and verified against it —
///   a mismatch is a typed `FetchBlock` error before anything persists;
/// - batches of ≤ `EXT_MAX_HEADERS` ride `getheaders` from the
///   cursor, peer-by-peer with the driver's rotation/demotion and
///   stall-cap mechanics (a batch that fails its gate or its linkage
///   bans the serving peer and re-requests from the next one; P6-X45c
///   fix round, X45c review C7: for a gate failure that was not so
///   before, the error left this function at once, the peer was neither
///   banned nor rotated away and it was first again on the next pass);
/// - each batch passes the SAME synchronous gate the driver's download
///   loop uses ([`PowPolicy::verify_batch_sync`]: linkage to the
///   cursor, the bad-diffbits check with the running difficulty window
///   — incomplete windows fail closed to powLimit, the documented
///   cold-start contract — and the segment end-hash against the dense
///   checkpoint rows in between);
/// - only fully verified batches are handed to `on_batch` (the caller
///   persists them to the extension temp file, fsynced); a failed
///   batch touches nothing durable.
///
/// Resuming: when a previous attempt left a temp file, the caller
/// passes `start` past it, the last ≤ 61 persisted records as
/// `window` (oldest first, the direct parent of `start` last) and the
/// hash at `start − 1` as `cursor` — the fetch then continues where it
/// stopped. `ban` records a bad-data ban (never for gate failures in
/// the first 60 heights above `a`, where the difficulty window is
/// legitimately incomplete — that failure is the cold-start contract,
/// not a bad peer — and never for time-too-new gate failures, Core's
/// DoS-0 clock-mismatch refusal: the peer stays usable, P6-F010-F1).
/// Returns the furthest verified height (`b − 1` when
/// the range completed); `Deadline` leaves a partial temp file for the
/// next attempt.
///
/// P6-X45b (X52b review C3): a segment between two rows is up to 10,000
/// headers, five batches. The first four are persisted on linkage and
/// the diffbits gate alone (nothing below the tip window is PoW-checked);
/// only the batch that reaches the row is held against the row's hash.
/// A peer can so leave forged, well-linked batches in the temp file, and
/// every honest peer then fails: it does not know the cursor, answers
/// from its own chain, and its first header does not link. That state
/// survived restarts (the temp file is resumed). Now the part of the
/// segment already persisted is taken back, to the last row at or below
/// the progress (`a` itself when there is none), when
/// - the batch that reaches the row ends on another hash, or
/// - a batch's first header does not link to the cursor (the cursor is
///   then the suspect, so that peer is not banned, and the first time
///   not rotated away either: it is asked again from the row's hash).
///   P6-X45c: a peer is asked again like this ONCE per call. On its
///   second unlinked first header the segment is taken back again and
///   the peer is rotated away, still without a ban (fix round, X45c
///   review C2: another peer can poison the cursor twice in one call,
///   and the honest peer that then fails to link twice did nothing
///   wrong; before, it was banned and nothing was taken back). A peer
///   whose first header does not link to a ROW's hash (nothing
///   persisted above the row) is banned as before; that, the stall
///   count and the deadline bound a peer that sends unlinked headers on
///   purpose.
///
/// `on_rewind(h)` cuts the caller's temp file back to the records
/// through height `h` and returns its last ≤ 61 records (oldest first,
/// the record at `h` last); the fetch goes on from there.
///
/// What bounds the loop (P6-X45c, X45b review C2; the X45b text here
/// claimed the stall count did, and it did not: every verified batch
/// reset it, so a peer that alternated one good batch and one unlinked
/// first header was asked for ever):
/// - the deadline is checked before every request, not only between
///   segments;
/// - a verified batch resets the stall count only when it takes the
///   fetch ABOVE the furthest height this call has reached. Headers
///   fetched again after a rewind earn nothing, so between two real
///   advances at most `2 × peers` requests can fail, and there are at
///   most `b − start` real advances.
///
/// The last stretch (P6-X45c, X45b review C3): above the last row below
/// `b` no row commits to the headers. The caller adds the hash that the
/// store's record `b` names as its parent as a row at `b − 1`
/// ([`rows_with_base_link`]), and that stretch is then held against it
/// like any other segment.
#[allow(clippy::too_many_arguments)] // 16 params — mirrors the driver's segment-loop context
pub async fn extend_headers<F: SegmentFetcher>(
    fetcher: &F,
    peers: &[Endpoint],
    rows: &[Checkpoint],
    a: u64,
    b: u64,
    start: u64,
    mut window: Vec<HeaderMeta>,
    mut cursor: BlockHash,
    tip_height: u64,
    params: &NetworkParams,
    policy: &PowPolicy,
    genesis: Hash256,
    deadline: Instant,
    ban: &dyn PeerBanHook,
    on_batch: &mut dyn FnMut(&[BlockHeader]) -> Result<(), String>,
    on_rewind: &mut dyn FnMut(u64) -> Result<Vec<BlockHeader>, String>,
) -> Result<u64, SyncError> {
    let mut order: Vec<Endpoint> = peers.to_vec();
    let mut head = 0usize;
    let mut stalls = 0u32;
    let stall_cap = (order.len().max(1) as u32) * 2;
    // Gate failures below this height are the incomplete-window
    // (fail-closed-to-powLimit) zone of the cold-start contract, not
    // bad peer data: no ban there.
    let ban_zone_top = a.saturating_add(61);

    let demote = |order: &mut Vec<Endpoint>, head: &mut usize| {
        if order.len() > 1 {
            if let Some(last) = order.pop() {
                order.insert(0, last);
            }
            if *head > 0 {
                *head -= 1;
            }
        }
    };
    let rotate = |head: &mut usize, len: usize| {
        *head = (*head + 1) % len.max(1);
    };

    let mut local = start.saturating_sub(1);
    // P6-X45c (X45b review C2), see the fn doc: the furthest height this
    // call has reached (only a batch that passes it resets the stall
    // count), and the peers already asked again once after a first
    // header that did not link.
    let mut best = local;
    let mut excused: HashSet<String> = HashSet::new();
    // P6-X82 (X45c-d1 review C1): the peer whose served headers the
    // current cursor stands on (`None`: the cursor is a checkpoint
    // record — the anchor or a rewind — no peer can be blamed for it).
    // A first header that does not link to a cursor the SAME peer
    // served contradicts a record it stood behind: that is bad data
    // (banned above the no-ban zone), unlike a cursor poisoned by a
    // foreign peer (which cannot know the cursor — never bannable).
    let mut cursor_peer: Option<String> = None;

    // Fresh start: fetch and verify the anchor (the checkpoint row at
    // `a`, or genesis) before any batch — the same check the driver's
    // cold start runs for its base header.
    if start == a {
        let anchor_hash = if a == 0 {
            genesis
        } else {
            rows.iter()
                .find(|c| c.height == a)
                .map(|c| c.hash)
                .ok_or_else(|| SyncError::Base(format!("no checkpoint row at {a}")))?
        };
        let mut attempts = 0u32;
        loop {
            if deadline < Instant::now() {
                return Err(SyncError::Deadline);
            }
            let ep = order[head].clone();
            let t0 = Instant::now();
            match tokio::time::timeout(
                EXT_BATCH_FETCH_TIMEOUT,
                fetcher.fetch_block_header(&ep, anchor_hash),
            )
            .await
            {
                Err(_) => {
                    eprintln!(
                        "extend: {ep}: anchor fetch timed out ({} ms) — next peer",
                        t0.elapsed().as_millis()
                    );
                    demote(&mut order, &mut head);
                    attempts += 1;
                    if attempts >= stall_cap {
                        return Err(SyncError::FetchBlock {
                            hash: format!("{anchor_hash}"),
                            reason: "every peer timed out".into(),
                        });
                    }
                }
                Ok(Ok(hdr)) => {
                    let h = hdr.hash();
                    if h != anchor_hash {
                        eprintln!(
                            "extend: {ep}: anchor hash {h} does not match the row hash {anchor_hash}"
                        );
                        return Err(SyncError::FetchBlock {
                            hash: format!("{anchor_hash}"),
                            reason: format!("peer served {h}"),
                        });
                    }
                    on_batch(std::slice::from_ref(&hdr)).map_err(SyncError::Store)?;
                    window.push(HeaderMeta {
                        height: a,
                        time: hdr.time,
                        bits: hdr.bits,
                    });
                    cursor = h;
                    local = a;
                    best = a;
                    break;
                }
                Ok(Err(e)) => {
                    eprintln!("extend: {ep}: anchor fetch failed ({e}) — next peer");
                    rotate(&mut head, order.len());
                    attempts += 1;
                    if attempts >= stall_cap {
                        return Err(SyncError::FetchBlock {
                            hash: format!("{anchor_hash}"),
                            reason: e.to_string(),
                        });
                    }
                }
            }
        }
    }

    // The range ends at the record BEFORE the store's base (record `b`
    // already exists in the live store — its link to the prefix is
    // checked by the caller at finalization).
    let end = b.saturating_sub(1);
    while local < end {
        if deadline < Instant::now() {
            return Err(SyncError::Deadline);
        }
        let boundary = rows.iter().find(|c| c.height > local && c.height <= end);
        let seg_end = boundary.map(|c| c.height).unwrap_or(end);
        let seg_end_hash = boundary.map(|c| c.hash).unwrap_or(BlockHash::ZERO);
        while local < seg_end {
            // P6-X45c (X45b review C2): also here. Rewinds keep this
            // loop inside one segment, where the outer check is not
            // reached.
            if deadline < Instant::now() {
                return Err(SyncError::Deadline);
            }
            let remaining = seg_end - local;
            let max = (remaining as usize).min(EXT_MAX_HEADERS);
            let ep = order[head].clone();
            let t0 = Instant::now();
            match tokio::time::timeout(
                EXT_BATCH_FETCH_TIMEOUT,
                fetcher.fetch_headers(&ep, cursor, local + 1, max, seg_end_hash),
            )
            .await
            {
                Err(_) => {
                    eprintln!(
                        "extend: {ep}: batch timed out ({} ms) — next peer",
                        t0.elapsed().as_millis()
                    );
                    demote(&mut order, &mut head);
                    stalls += 1;
                    if stalls >= stall_cap {
                        return Err(SyncError::NoSegment {
                            expected: b.to_string(),
                        });
                    }
                }
                Ok(Ok(batch)) if batch.is_empty() => {
                    eprintln!(
                        "extend: {ep}: empty batch at {local} ({} ms) — next peer",
                        t0.elapsed().as_millis()
                    );
                    rotate(&mut head, order.len());
                    stalls += 1;
                    if stalls >= stall_cap {
                        return Err(SyncError::NoSegment {
                            expected: b.to_string(),
                        });
                    }
                }
                Ok(Err(e)) => {
                    eprintln!(
                        "extend: {ep}: batch fetch failed ({e} — {} ms) — next peer",
                        t0.elapsed().as_millis()
                    );
                    rotate(&mut head, order.len());
                    stalls += 1;
                    if stalls >= stall_cap {
                        return Err(e);
                    }
                }
                Ok(Ok(mut batch)) => {
                    // A peer may overshoot the segment boundary (it
                    // stops at its own tip); truncate like the driver.
                    let take = batch.len().min(remaining as usize);
                    batch.truncate(take);
                    eprintln!(
                        "extend: {ep}: headers={} bytes={} ms={}",
                        batch.len(),
                        batch.len() * 80,
                        t0.elapsed().as_millis()
                    );

                    // Verify exactly as the driver's validate_batch does
                    // (linkage to the cursor, the running difficulty
                    // window, the synchronous gate, the segment
                    // end-hash) — minus the audit queue: every height
                    // here is below the newest checkpoint (PreCheckpoint
                    // class, no background audits in this engine).
                    let mut prefix: Vec<HeaderMeta> = Vec::with_capacity(batch.len());
                    let mut priors: Vec<Vec<HeaderMeta>> = Vec::with_capacity(batch.len());
                    let mut link_err = None;
                    for (i, hdr) in batch.iter().enumerate() {
                        let height = local + 1 + i as u64;
                        let expected_prev = if i == 0 { cursor } else { batch[i - 1].hash() };
                        if hdr.prev_block != expected_prev {
                            link_err = Some(SyncError::Linkage {
                                endpoint: ep.to_string(),
                                height,
                                expected: format!("{expected_prev}"),
                                actual: format!("{}", hdr.prev_block),
                            });
                            break;
                        }
                        let mut prior: Vec<HeaderMeta> =
                            Vec::with_capacity(window.len().min(61) + prefix.len());
                        let wstart = window.len().saturating_sub(61);
                        prior.extend_from_slice(&window[wstart..]);
                        prior.extend_from_slice(&prefix);
                        if prior.len() > 61 {
                            let off = prior.len() - 61;
                            prior.drain(0..off);
                        }
                        priors.push(prior);
                        prefix.push(HeaderMeta {
                            height,
                            time: hdr.time,
                            bits: hdr.bits,
                        });
                    }
                    let result = match link_err {
                        Some(e) => Err(e),
                        None => {
                            let items: Vec<SyncBatchItem> = batch
                                .iter()
                                .zip(priors.iter())
                                .map(|(hdr, prior)| SyncBatchItem {
                                    header: hdr,
                                    ctx: SyncContext {
                                        params,
                                        prior,
                                        tip_height,
                                    },
                                })
                                .collect();
                            // P6-X45c fix round (X45c review C7): bound,
                            // not `?`. A gate failure must reach the
                            // `Err` arm below (ban above the window zone,
                            // rotate, stall count) like a linkage failure.
                            let gate =
                                policy
                                    .verify_batch_sync(&items)
                                    .map_err(|e| SyncError::Gate {
                                        height: e.height().unwrap_or(local + 1),
                                        reason: format!("{e}"),
                                    });
                            let mismatch = if local + batch.len() as u64 == seg_end
                                && seg_end_hash != BlockHash::ZERO
                            {
                                match batch.last() {
                                    Some(h) => h.hash() != seg_end_hash,
                                    None => true,
                                }
                            } else {
                                false
                            };
                            match gate {
                                Err(e) => Err(e),
                                Ok(_) if mismatch => {
                                    let last_hash =
                                        batch.last().map_or(BlockHash::ZERO, |h| h.hash());
                                    Err(SyncError::SegmentMismatch {
                                        expected: format!("{seg_end_hash}"),
                                        actual: format!("{last_hash}"),
                                    })
                                }
                                Ok(_) => Ok(()),
                            }
                        }
                    };
                    match result {
                        Ok(()) => {
                            // Verified: persist (the caller's temp-file
                            // append, fsynced), then advance. A verified
                            // batch resets the stall count when it is real
                            // progress: above everything this call reached
                            // before (P6-X45c; not headers fetched again
                            // after a rewind).
                            on_batch(&batch).map_err(SyncError::Store)?;
                            window.extend_from_slice(&prefix);
                            local += batch.len() as u64;
                            cursor = batch.last().map_or(cursor, |h| h.hash());
                            // The cursor now stands on this peer's last
                            // header: it can be blamed for what does not
                            // link to it (P6-X82, X45c-d1 review C1).
                            cursor_peer = Some(ep.to_string());
                            if local > best {
                                best = local;
                                stalls = 0;
                            }
                            // P6-X82 (X45c-d1 review C5): a single-header
                            // reply that does not reach the segment's end
                            // yields the head to the next peer — a slow
                            // peer must not hold the head for the whole
                            // pass (a full or final batch keeps it: the
                            // peer is doing as well as any other).
                            if batch.len() == 1 && local < seg_end {
                                rotate(&mut head, order.len());
                            }
                        }
                        Err(e) => {
                            // Gate failures inside the incomplete-window
                            // zone are the cold-start contract, not bad
                            // data: no ban there. P6-F010-F1: time-too-new
                            // is Core's `state.Invalid(false)` (DoS 0) — a
                            // clock mismatch, not bad data: no ban either
                            // (the peer stays usable; the stall count
                            // still bounds the re-request loop).
                            let fail_height = match &e {
                                SyncError::Gate { height, .. }
                                | SyncError::Linkage { height, .. } => *height,
                                _ => local + 1,
                            };
                            let time_too_new = matches!(
                                &e,
                                SyncError::Gate { reason: r, .. }
                                    if r.contains("time-too-new")
                            );
                            // P6-X45b (X52b review C3): see the fn doc.
                            // The segment's start: the last row at or
                            // below the progress.
                            let seg_start = rows
                                .iter()
                                .map(|c| c.height)
                                .filter(|h| (a..=local).contains(h))
                                .max()
                                .unwrap_or(a);
                            // P6-X45c (X45b review C2; fix round, X45c
                            // review C2): a first header that does not
                            // link above the row makes the cursor the
                            // suspect, every time: no ban, the segment
                            // is taken back. The peer is asked again
                            // only the first time (`ask_again`); after
                            // that it is rotated away.
                            let cursor_suspect = local > seg_start
                                && matches!(
                                    &e,
                                    SyncError::Linkage { height, .. } if *height == local + 1
                                );
                            let ask_again = cursor_suspect && excused.insert(ep.to_string());
                            let rewind = local > seg_start
                                && (cursor_suspect
                                    || matches!(&e, SyncError::SegmentMismatch { .. }));
                            // P6-X82 (X45c-d1 review C1): a first header
                            // that does not link to the cursor is bad
                            // data when the cursor stands on THIS peer's
                            // own record — it contradicted a header it
                            // served. A cursor poisoned by a foreign
                            // peer stays unbannable (it cannot know a
                            // foreign cursor).
                            let self_link_fail =
                                cursor_suspect && cursor_peer.as_deref() == Some(&ep.to_string());
                            if fail_height >= ban_zone_top
                                && !time_too_new
                                && (!cursor_suspect || self_link_fail)
                            {
                                ban.ban(&ep.to_string(), fail_height);
                            }
                            if rewind {
                                eprintln!(
                                    "extend: bad batch from {ep}: {e} — the segment's persisted \
                                     part ({} headers above {seg_start}) is fetched again",
                                    local - seg_start
                                );
                                let kept = on_rewind(seg_start).map_err(SyncError::Store)?;
                                let Some(last) = kept.last() else {
                                    return Err(SyncError::Store(format!(
                                        "extension rewind to {seg_start} returned no records"
                                    )));
                                };
                                let row_hash = rows
                                    .iter()
                                    .find(|c| c.height == seg_start)
                                    .map(|c| c.hash)
                                    .or((seg_start == 0).then_some(genesis));
                                if row_hash.is_some_and(|h| h != last.hash()) {
                                    return Err(SyncError::Store(format!(
                                        "extension rewind to {seg_start}: the kept record is not \
                                         the checkpoint row"
                                    )));
                                }
                                // The window below `a` (fetched by the
                                // caller) stays; the rest comes from the
                                // kept records.
                                window.retain(|m| m.height < a);
                                let first = (seg_start + 1).saturating_sub(kept.len() as u64);
                                window.extend(kept.iter().enumerate().map(|(i, h)| HeaderMeta {
                                    height: first + i as u64,
                                    time: h.time,
                                    bits: h.bits,
                                }));
                                cursor = last.hash();
                                // The cursor is the checkpoint record
                                // again: no peer stands behind it.
                                cursor_peer = None;
                                local = seg_start;
                            } else {
                                eprintln!("extend: bad batch from {ep}: {e} — next peer");
                            }
                            if !ask_again {
                                rotate(&mut head, order.len());
                            }
                            stalls += 1;
                            if stalls >= stall_cap {
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(local)
}

/// The record count of one `extend_down` pass's temp file, and the
/// pass's [`LiveTip::extension_progressed`] flag (P6-X45c, X45b review
/// C2 side note; fix round, X45c review C3; P6-X82, X45c-d1 review C3).
///
/// A pass has progressed when its temp file holds more records than the
/// count it OPENED with. Records fetched again after a rewind earn
/// nothing until they pass that opening count. Holding the count
/// against the pass's peak (the fix round) still failed a pass whose
/// file a forged prefix had pushed past the honest total: taken back to
/// one record and refetched, the honest re-fetch ended below the forged
/// peak and reported no progress. The opening count is the honest
/// bar: the pass started there, and anywhere above it moved.
struct ExtensionCount<'a> {
    have: AtomicU64,
    opening: u64,
    progressed: &'a AtomicBool,
    /// P6-X60: the pass's header count (`b − a`) while the count is shown
    /// on the progress screens ([`header_extension_progress`]); `None`
    /// for a count nobody shows.
    shown_total: Option<u64>,
}

impl<'a> ExtensionCount<'a> {
    /// `opening`: the records the temp file holds when the pass starts.
    fn new(opening: u64, progressed: &'a AtomicBool) -> Self {
        Self {
            have: AtomicU64::new(opening),
            opening,
            progressed,
            shown_total: None,
        }
    }

    /// P6-X60: show this count as `(records, total)` through
    /// [`header_extension_progress`] until the count drops.
    fn shown(mut self, total: u64) -> Self {
        self.shown_total = Some(total);
        self.show();
        self
    }

    fn show(&self) {
        if let Some(total) = self.shown_total {
            let have = self.have.load(Ordering::Acquire).min(total);
            show_extension(Some((have, total)));
        }
    }

    /// `n` verified records were appended.
    fn appended(&self, n: u64) {
        let now = self.have.fetch_add(n, Ordering::AcqRel) + n;
        if now > self.opening {
            self.progressed.store(true, Ordering::Release);
        }
        self.show();
    }

    /// A rewind left `now` records (0: the temp file was deleted). The
    /// flag follows the opening count: a rewind that leaves the file
    /// above where the pass started keeps the progress it made.
    fn rewound(&self, now: u64) {
        self.have.store(now, Ordering::Release);
        self.progressed.store(now > self.opening, Ordering::Release);
        self.show();
    }
}

impl Drop for ExtensionCount<'_> {
    /// P6-X60: the pass is over (done, cut or failed): nothing is shown.
    fn drop(&mut self) {
        if self.shown_total.is_some() {
            show_extension(None);
        }
    }
}

/// P6-X60: what the progress screens read while a header pass extends
/// the store down to an older wallet's start (minutes on mainnet, with no
/// other progress moving): `(records fetched, records to fetch)`. A
/// process-global slot like the scanner's pause flag — one header pass
/// runs at a time.
static EXTENSION_SHOWN: Mutex<Option<(u64, u64)>> = Mutex::new(None);

/// P6-X60: told after every change of [`header_extension_progress`].
pub type ExtensionObserver = Arc<dyn Fn() + Send + Sync>;

static EXTENSION_OBSERVER: Mutex<Option<ExtensionObserver>> = Mutex::new(None);

/// P6-X107: told when a scan starts (`true`) and stops (`false`) looking for
/// its peers.
pub type PeerSearchObserver = Arc<dyn Fn(bool) + Send + Sync>;

static PEER_SEARCH_OBSERVER: Mutex<Option<PeerSearchObserver>> = Mutex::new(None);

/// P6-X107: register (or clear, with `None`) the callback for
/// [`PeerSearchObserver`]. It runs on the scan's thread with no lock of this
/// module held.
pub fn set_peer_search_observer(observer: Option<PeerSearchObserver>) {
    *PEER_SEARCH_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = observer;
}

/// P6-X107: a scan looks for its peers while this lives.
struct PeerSearch;

impl PeerSearch {
    fn start() -> Self {
        Self::tell(true);
        Self
    }

    fn tell(on: bool) {
        let observer = PEER_SEARCH_OBSERVER
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(f) = observer {
            f(on);
        }
    }
}

impl Drop for PeerSearch {
    fn drop(&mut self) {
        Self::tell(false);
    }
}

/// P6-X60: the running header extension's `(fetched, total)` headers, or
/// `None` while no extension runs.
pub fn header_extension_progress() -> Option<(u64, u64)> {
    *EXTENSION_SHOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// P6-X60: register (or clear, with `None`) the callback told after every
/// change of [`header_extension_progress`] — rl-core re-sends its sync
/// progress so the screens refresh mid-pass. It runs on the header pass's
/// thread with no lock of this module held.
pub fn set_extension_observer(observer: Option<ExtensionObserver>) {
    *EXTENSION_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = observer;
}

fn show_extension(progress: Option<(u64, u64)>) {
    *EXTENSION_SHOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = progress;
    let observer = EXTENSION_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(observer) = observer {
        observer();
    }
}

/// P6-X45c (X45b review C3): the rows [`extend_headers`] is given for
/// a store based at `b`, whose record `b` names `base_prev` as its
/// parent. From the last checkpoint row below `b` up to `b − 1` no row
/// commits to the fetched headers, so a peer could serve a forged,
/// well-linked stretch there. This adds the one hash that is known for
/// it, the header at `b − 1`, as a row; the fetch then holds the
/// stretch against it with the rules of every other segment (the batch
/// that reaches it must end on that hash, else the peer is banned and
/// rotated away and the stretch is taken back to the last real row).
/// Only `height` and `hash` of the added row mean anything. Nothing is
/// added when `b − 1` is not above `a` or the table has a row there.
#[must_use]
pub fn rows_with_base_link(
    rows: &[Checkpoint],
    a: u64,
    b: u64,
    base_prev: BlockHash,
) -> Vec<Checkpoint> {
    let mut out = rows.to_vec();
    let at = b.saturating_sub(1);
    if at > a && !out.iter().any(|c| c.height == at) {
        let pos = out.partition_point(|c| c.height < at);
        out.insert(
            pos,
            Checkpoint {
                height: at,
                hash: base_prev,
                nbits: 0,
                time: 0,
                chainwork: U256::from_limbs([0; 4]),
                merkle_root: base_prev,
            },
        );
    }
    out
}

/// P5-FX-016f (PLAN §3.3/§5.4): the 60-header DGW window below a
/// non-newest checkpoint base — fetched with the §5.4 segment rule:
/// `getheaders` from the PREVIOUS checkpoint row's hash (the segment
/// start; genesis when the table has no lower row) stopping exactly at
/// the checkpoint's own row hash, keeping the last [`DGW_WINDOW`] + 1
/// headers.
///
/// The window itself needs no DGW check: the trusted checkpoint row
/// commits to the whole segment (a batch whose linkage breaks, or whose
/// terminal hash is not the row's hash, is rejected — a bad batch rotates
/// to the next peer and stalls past the cap are a typed error). Returns
/// the [`DGW_WINDOW`] headers at heights `a − 60 .. a − 1`, oldest first;
/// the caller seeds them into the dat (fresh-store layout) or folds them
/// into a downward extension's finalization (both leave the dat opening
/// 60 records below the base, so the first diffbits gate above the base
/// has its full window).
#[allow(clippy::too_many_arguments)] // 6 params — mirrors the extension fetch's context
pub async fn fetch_checkpoint_window<F: SegmentFetcher>(
    fetcher: &F,
    peers: &[Endpoint],
    rows: &[Checkpoint],
    a: u64,
    genesis: Hash256,
    deadline: Instant,
) -> Result<Vec<BlockHeader>, SyncError> {
    let row_hash = rows
        .iter()
        .find(|c| c.height == a)
        .map(|c| c.hash)
        .ok_or_else(|| SyncError::Base(format!("no checkpoint row at {a}")))?;
    // The segment starts after the previous row (or at block 1 when the
    // table carries no lower row); it ends exactly at the row at `a`.
    let prev = rows
        .iter()
        .filter(|c| c.height < a)
        .max_by_key(|c| c.height);
    let (seg_start, mut cursor) = match prev {
        Some(p) => (p.height + 1, p.hash),
        None => (1, genesis),
    };
    let cap = (DGW_WINDOW + 1) as usize; // window + the terminal checkpoint header
    let mut order: Vec<Endpoint> = peers.to_vec();
    let mut head = 0usize;
    let mut stalls = 0u32;
    let stall_cap = (order.len().max(1) as u32) * 2;
    let demote = |order: &mut Vec<Endpoint>, head: &mut usize| {
        if order.len() > 1 {
            if let Some(last) = order.pop() {
                order.insert(0, last);
            }
            if *head > 0 {
                *head -= 1;
            }
        }
    };
    let rotate = |head: &mut usize, len: usize| {
        *head = (*head + 1) % len.max(1);
    };

    let mut local = seg_start.saturating_sub(1);
    let mut tail: std::collections::VecDeque<BlockHeader> =
        std::collections::VecDeque::with_capacity(cap);
    while local < a {
        if deadline < Instant::now() {
            return Err(SyncError::Deadline);
        }
        let remaining = a - local;
        let max = (remaining as usize).min(EXT_MAX_HEADERS);
        let ep = order[head].clone();
        let t0 = Instant::now();
        match tokio::time::timeout(
            EXT_BATCH_FETCH_TIMEOUT,
            fetcher.fetch_headers(&ep, cursor, local + 1, max, row_hash),
        )
        .await
        {
            Err(_) => {
                eprintln!(
                    "window: {ep}: batch timed out ({} ms) — next peer",
                    t0.elapsed().as_millis()
                );
                demote(&mut order, &mut head);
                stalls += 1;
                if stalls >= stall_cap {
                    return Err(SyncError::NoSegment {
                        expected: format!("{row_hash}"),
                    });
                }
            }
            Ok(Ok(batch)) if batch.is_empty() => {
                eprintln!(
                    "window: {ep}: empty batch at {local} ({} ms) — next peer",
                    t0.elapsed().as_millis()
                );
                rotate(&mut head, order.len());
                stalls += 1;
                if stalls >= stall_cap {
                    return Err(SyncError::NoSegment {
                        expected: format!("{row_hash}"),
                    });
                }
            }
            Ok(Err(e)) => {
                eprintln!(
                    "window: {ep}: batch fetch failed ({e} — {} ms) — next peer",
                    t0.elapsed().as_millis()
                );
                rotate(&mut head, order.len());
                stalls += 1;
                if stalls >= stall_cap {
                    return Err(e);
                }
            }
            Ok(Ok(mut batch)) => {
                // A peer may overshoot the segment end (it stops at its
                // own tip); truncate to the row's height.
                let take = batch.len().min(remaining as usize);
                batch.truncate(take);
                eprintln!(
                    "window: {ep}: headers={} bytes={} ms={}",
                    batch.len(),
                    batch.len() * 80,
                    t0.elapsed().as_millis()
                );
                // Linkage only (no DGW gate — the row commits to the
                // segment): every header links to the cursor (or its
                // predecessor in the batch).
                let mut link_err = None;
                for (i, hdr) in batch.iter().enumerate() {
                    let expected_prev = if i == 0 { cursor } else { batch[i - 1].hash() };
                    if hdr.prev_block != expected_prev {
                        link_err = Some(SyncError::Linkage {
                            endpoint: ep.to_string(),
                            height: local + 1 + i as u64,
                            expected: format!("{expected_prev}"),
                            actual: format!("{}", hdr.prev_block),
                        });
                        break;
                    }
                }
                if let Some(e) = link_err {
                    eprintln!("window: bad batch from {ep}: {e} — next peer");
                    rotate(&mut head, order.len());
                    stalls += 1;
                    if stalls >= stall_cap {
                        return Err(e);
                    }
                    continue;
                }
                for h in &batch {
                    tail.push_back(*h);
                    while tail.len() > cap {
                        tail.pop_front();
                    }
                }
                local += batch.len() as u64;
                cursor = batch.last().map_or(cursor, |h| h.hash());
                stalls = 0;
            }
        }
    }
    // The segment must end EXACTLY at the checkpoint's row hash — the
    // trusted row commits to the window.
    match tail.back() {
        Some(h) if h.hash() == row_hash => {}
        Some(h) => {
            return Err(SyncError::SegmentMismatch {
                expected: format!("{row_hash}"),
                actual: format!("{}", h.hash()),
            });
        }
        None => {
            return Err(SyncError::SegmentMismatch {
                expected: format!("{row_hash}"),
                actual: String::new(),
            });
        }
    }
    if (tail.len() as u64) < DGW_WINDOW + 1 {
        return Err(SyncError::Base(format!(
            "the segment ending at {a} is shorter than the {DGW_WINDOW}-header window"
        )));
    }
    let all: Vec<BlockHeader> = tail.into_iter().collect();
    Ok(all[..all.len() - 1].to_vec())
}

/// P5-FX-016f: the fresh-directory probe shape — the store does not
/// exist yet (`MissingStore`), or exists without checkpoint rows
/// (`Uninitialised`; the cold init has not seeded them, and
/// `Store::open` re-validates the table on every open, so the shape
/// surfaces until [`crate::store::Store::open_cold`] seeds the rows). A
/// probe that hits this shape skips silently — a fresh dir must not log
/// `missing Core checkpoint at height 5145` before its cold init. Every
/// other error still logs (a hash mismatch or real corruption is not an
/// uninitialised store).
///
/// P6-X82 (X45d review C2): the checkpoint-less shape is now its own
/// variant instead of an `Other` string match — the same distinction
/// the header run's cold-open decision uses.
fn smartnode_probe_skip(e: &shared_store::ShareError) -> bool {
    use shared_store::ShareError;
    matches!(e, ShareError::MissingStore(_)) || matches!(e, ShareError::Uninitialised(_))
}

/// P6-X82 (X45d review C2): the header run's store. The cold open is
/// the FIRST pass's path — it seeds the checkpoint rows and the base.
/// It belongs to the uninitialised shapes only (`MissingStore`: no
/// `chain.sqlite`; `Uninitialised`: one without checkpoint rows): every
/// other `Store::open` failure (a corrupt dat, a SQL error, ...) is
/// surfaced — a cold open there would overwrite a damaged store, not
/// repair it (before, every `Store::open` error fell back to
/// `open_cold`). With a non-empty warm window the dat opens 60 records
/// below the base so the pre-headers precede the base record.
///
/// P6-X82b (X82 review F5): the probe tools (`sml_probe`,
/// `sync_probe`) use it too — their former `Err(_) => open_cold`
/// fallback stamped a base over ANY failed open, the pattern the
/// header run's rule removed.
///
/// P6-X100 (G1, X82b review item 1): a pending base marker with a
/// missing or empty `headers.dat` keeps the OLD base on open — the dat
/// opens empty at that base. Handing such a store to the run would
/// append the cover checkpoint as record 0 (the warm-window depth too
/// low), then every later run would fail its prev-link check. So a
/// store that opened with an EMPTY dat and whose base is not this
/// run's base is cold-opened at the run's base instead — the same call
/// the no-store path uses. Never do this when the dat holds even one
/// record: a store with records resumes from wherever it stands, and
/// reseeding it would discard them (a corrupt record is the driver's
/// `SyncError::Store` to report, not a silent reseed).
pub fn header_run_store(dir: &Path, cold_base: u64) -> Result<Store, LiveError> {
    use shared_store::ShareError;
    match shared_store::SharedStore::for_dir(dir).take_store() {
        Ok(mut s) => {
            if s.dat.is_empty() && s.dat.base_height() != cold_base {
                eprintln!(
                    "live: header store opened empty at stale base {}, cold-opening at the run's base {cold_base}",
                    s.dat.base_height()
                );
                let _ = s.close();
                return Store::open_cold(dir, cold_base)
                    .map_err(|e| LiveError::Store(e.to_string()));
            }
            Ok(s)
        }
        Err(ShareError::MissingStore(_)) | Err(ShareError::Uninitialised(_)) => {
            Store::open_cold(dir, cold_base).map_err(|e| LiveError::Store(e.to_string()))
        }
        Err(e) => Err(LiveError::Store(e.to_string())),
    }
}

impl LiveNet {
    /// Build the side over `chain_dir` (the directory holding
    /// `chain.sqlite` + `headers.dat`, created if absent) and the given
    /// endpoints. An empty list means the embedded seeds — mainnet's
    /// `seeds/mainnet.json`, as in `bin/scan_probe.rs`; a chain without
    /// embedded seeds (regtest) errors instead. User-supplied mainnet
    /// endpoints must be on port 10226 (network rule).
    ///
    /// `socks5` routes every P2P connection this side opens through the
    /// SOCKS5 proxy at that address (PLAN §5.3, P4F-12): `None` connects
    /// direct; a set address sends every connect — handshakes,
    /// header/segment fetches, SML, sporks, ChainLock, scan peers —
    /// through the proxy, and a proxy failure is a connection error,
    /// never a silent fallback to direct (decision 2).
    pub fn new(
        chain: Chain,
        chain_dir: &Path,
        endpoints: Vec<(String, u16)>,
        socks5: Option<std::net::SocketAddr>,
    ) -> Result<Self, LiveError> {
        let rt = OwnRt(Some(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| LiveError::Runtime(e.to_string()))?,
        ));
        let params = Params::for_chain(chain);
        let eps = if endpoints.is_empty() {
            embedded_seeds(chain)
        } else {
            endpoints
                .into_iter()
                .map(|(host, port)| {
                    if chain == Chain::Mainnet && port != MAINNET_P2P_PORT {
                        Err(LiveError::BadEndpoint(format!("{host}:{port}")))
                    } else {
                        Ok(Endpoint::new(host, port))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        if eps.is_empty() {
            return Err(LiveError::NoEndpoints(format!(
                "no endpoints supplied and {} has no embedded seeds",
                chain.name()
            )));
        }
        std::fs::create_dir_all(chain_dir)
            .map_err(|e| LiveError::Store(format!("create {}: {e}", chain_dir.display())))?;
        let net: &'static NetworkParams = match chain {
            Chain::Mainnet => &MAINNET,
            Chain::Regtest => &REGTEST,
        };
        Ok(Self {
            rt,
            chain,
            params,
            net,
            store_dir: chain_dir.to_path_buf(),
            endpoints: eps,
            ban_hook: Arc::new(RecordedBans::default()),
            handshaken: Mutex::new(Vec::new()),
            last_handshake_ms: Mutex::new(Vec::new()),
            refilled: Mutex::new(None),
            slow_peers: OnceLock::new(),
            last_refill: AtomicU32::new(0),
            policy: Mutex::new(None),
            headers_deadline: HEADERS_DEADLINE,
            last_follow: Mutex::new(None),
            last_probe: Mutex::new(None),
            proxy: socks5.map(Proxy::Socks5).unwrap_or(Proxy::None),
            cover_from: AtomicU64::new(u64::MAX),
            extension_progressed: AtomicBool::new(false),
            smartnodes: Mutex::new(None),
            mempool_index: Mutex::new(None),
            mempool_sessions: Mutex::new(None),
            probe_wide: AtomicBool::new(false),
            probe_round: AtomicU64::new(0),
            dial_memory: Mutex::new(DialMemory::default()),
        })
    }

    /// Override the header pass loop's per-call deadline (P4F-10, Fable F019)
    /// for tests: production keeps the `HEADERS_DEADLINE` default. Additive —
    /// the default [`LiveNet::new`] behaviour is unchanged.
    pub fn with_headers_deadline(mut self, deadline: Duration) -> Self {
        self.headers_deadline = deadline;
        self
    }

    /// Fable 016 (D3): the lowest block height the open wallets need
    /// covered ("cover from"). A cold store starts at the newest
    /// checkpoint at or below it (regtest: genesis); an existing store
    /// whose base sits above it is extended DOWN to that checkpoint
    /// before each header pass (PLAN §5.4 — the P2P restore case is
    /// `with_cover_from(0)`, full history). Additive: `LiveNet::new`
    /// behaviour is unchanged until this is called.
    pub fn with_cover_from(self, height: u64) -> Self {
        self.cover_from.store(height, Ordering::Release);
        self
    }

    /// The configured cover-from height (`None` — the default — keeps
    /// the legacy base rule).
    #[must_use]
    pub fn cover_from(&self) -> Option<u64> {
        Self::read_cover(self.cover_from.load(Ordering::Acquire))
    }

    /// Fable 016 (D3): set the cover-from height after construction —
    /// the runtime (rl-core) learns the wallet's birthday only when the
    /// restore runs, long after the side was wired, and tells the side
    /// its floor before each header pass so the pass extends the store
    /// down to the newest checkpoint at or below it (P5-FX-016a).
    /// Replaces any earlier value.
    pub fn set_cover_from(&self, height: u64) {
        self.cover_from.store(height, Ordering::Release);
    }

    /// Decode the atomic cover floor (`u64::MAX` = unset).
    fn read_cover(v: u64) -> Option<u64> {
        (v != u64::MAX).then_some(v)
    }

    /// Whether the current header store covers `height` — the scan's
    /// refusal check (P5-FX-016b): a scan may not start below the
    /// store's base, so a height the store cannot serve must be
    /// surfaced instead of silently clamped.
    #[must_use]
    pub fn covers(&self, height: u64) -> bool {
        if !self.store_dir.join("headers.dat").exists() {
            return false;
        }
        crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .with_store(|s| {
                let base = s.dat.base_height();
                let count = s.dat.len();
                height >= base && height - base < count
            })
            .unwrap_or(false)
    }

    /// P6-X34 (review C3): whether `height` sits below the header
    /// store's base, the one start a scan refuses. `false` without a
    /// store and for any height at or above the base (also one past the
    /// tip, where a scan has nothing to do and is not refused).
    #[must_use]
    pub fn below_base(&self, height: u64) -> bool {
        if !self.store_dir.join("headers.dat").exists() {
            return false;
        }
        crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .with_store(|s| height < s.dat.base_height())
            .unwrap_or(false)
    }

    /// P6-X34: whether the configured cover-from height resolves below
    /// the header store's base — the next header pass has a downward
    /// extension to do (`extend_down`). The steady round asks
    /// before it decides to skip its header pass: a wallet restored or
    /// imported while the app runs must not wait for the next block
    /// announcement before its older headers are fetched. `false`
    /// without a cover, without a store, and on regtest (base 0).
    #[must_use]
    pub fn extension_pending(&self) -> bool {
        let Some(cover) = self.cover_from() else {
            return false;
        };
        let Some(cold_base) = self.cold_base_for(Some(cover)) else {
            return false;
        };
        if !self.store_dir.join("headers.dat").exists() {
            return false;
        }
        crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .with_store(|s| s.dat.base_height() > cold_base)
            .unwrap_or(false)
    }

    /// P6-A2k (PLAN §4.6): after a completed scan, give the header space
    /// back — keep everything verification needs (the 60-header DGW
    /// window below the newest checkpoint at or below the tip,
    /// ChainLock-pinned heights, and wallet-tx blocks through
    /// `min_wallet_tx`) and prune the rest. A later restore from an older
    /// birthday re-fetches what it needs through the downward-extension
    /// path (P5-FX-016a). Regtest never prunes: its relaunch anchor is
    /// genesis — raising its base would break the `Base(0)` guarantee.
    ///
    /// Returns the number of dropped records (`0` = nothing pruned). The
    /// caller re-takes the store afterwards: the on-disk layout changed.
    pub fn prune_headers(&self, min_wallet_tx: Option<u64>) -> Result<u64, LiveError> {
        if matches!(self.chain, Chain::Regtest) {
            return Ok(0);
        }
        let store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .take_store()
            .map_err(|e| LiveError::Store(e.to_string()))?;
        let base = store.dat.base_height();
        let Some(tip) = store.dat.tip_height() else {
            return Ok(0);
        };
        let latest_cp = store
            .checkpoint_table()
            .as_slice()
            .iter()
            .filter(|c| c.height <= tip)
            .map(|c| c.height)
            .max();
        let min_cl = store.min_chainlock_height();
        let Some(keep_from) =
            crate::store::prune::target(base, tip, latest_cp, min_wallet_tx, min_cl)
        else {
            return Ok(0);
        };
        let dropped = crate::store::prune::prune_headers(&store, keep_from)
            .map_err(|e| LiveError::Store(e.to_string()))?;
        drop(store); // the pool reopens at the new base on the next access
        if dropped > 0 {
            eprintln!("live: pruned {dropped} headers below {keep_from} (base is now {keep_from})");
        }
        Ok(dropped)
    }

    /// The base height a cold store would start at when `cover` must be
    /// covered (Fable 016, D3): on mainnet the newest table checkpoint
    /// at or below `cover`; `None` keeps the legacy birthday rule
    /// (newest checkpoint older than a day). Regtest always covers
    /// genesis. `None` result: the embedded table failed to load.
    #[must_use]
    pub fn cold_base_for(&self, cover: Option<u64>) -> Option<u64> {
        let rows = Self::mainnet_rows().ok()?;
        match self.chain {
            Chain::Regtest => Some(0),
            Chain::Mainnet => Some(Self::base_at(rows, cover)),
        }
    }

    /// The newest row of the embedded mainnet table (P6-X128): the anchor of
    /// the Electrum proofs for blocks below a header store's base. A mainnet
    /// store never starts above this row ([`Self::cold_base_for`] takes a
    /// table row and the warm window starts below it), so every block below
    /// any base has a proof to it. `None`: the embedded table failed to load.
    #[must_use]
    pub fn newest_mainnet_checkpoint() -> Option<Checkpoint> {
        Self::mainnet_rows().ok()?.last().copied()
    }

    /// Load, validate and convert the embedded mainnet table (the
    /// committed `checkpoints_mainnet.json` — provenance in
    /// [`gen_checkpoints`]). Shared by [`Self::resolve_base`] and
    /// [`Self::cold_base_for`].
    ///
    /// P6-X52b (X34 review C4): parsed and validated once per process.
    /// The table is a compile-time constant (56 KB of JSON), and
    /// [`Self::extension_pending`] asks on every quiet round, for every
    /// wallet; a table that fails to load fails the same way every time.
    fn mainnet_rows() -> Result<&'static [Checkpoint], LiveError> {
        static ROWS: OnceLock<Result<Vec<Checkpoint>, String>> = OnceLock::new();
        ROWS.get_or_init(|| {
            let table: MainnetTable =
                serde_json::from_str(TABLE_JSON).map_err(|e| e.to_string())?;
            table.validate().map_err(|e| e.to_string())?;
            table.to_checkpoints().map_err(|e| e.to_string())
        })
        .as_deref()
        .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))
    }

    /// The base height for `cover` over a validated checkpoint list
    /// (Fable 016): the newest checkpoint at or below `cover`; with
    /// `None` the legacy birthday rule — the newest checkpoint whose
    /// timestamp is ≤ now − 1 day.
    fn base_at(rows: &[Checkpoint], cover: Option<u64>) -> u64 {
        match cover {
            Some(h) => rows
                .iter()
                .filter(|c| c.height <= h)
                .map(|c| c.height)
                .max()
                .unwrap_or(0),
            None => {
                let cutoff = now_unix().saturating_sub(86_400);
                rows.iter()
                    .filter(|c| c.time <= cutoff)
                    .map(|c| c.height)
                    .max()
                    .unwrap_or(0)
            }
        }
    }

    /// The row a store is anchored at: the lowest one at or above the dat's
    /// base (the warm-window layout is based 60 records below it).
    fn store_anchor(rows: &[Checkpoint], store_base: u64) -> Option<u64> {
        rows.iter()
            .map(|c| c.height)
            .filter(|&h| h >= store_base)
            .min()
    }

    /// P5-FX-RESTORE-R (F1/F2): the pass's driver-mode choice. The driver
    /// must start where the store is anchored THIS pass, never at a
    /// birthday base the store may not hold:
    /// - no cover-from: the chain's own mode (`fallback` — regtest's
    ///   `Base(0)`; mainnet's birthday mode, so a new wallet starts at
    ///   the newest checkpoint with the warm window — unchanged), except
    ///   for a store that ends below that checkpoint (P7-S4: an app update
    ///   brought newer rows than the store's own anchor). A cold start
    ///   there would append the newer row's header right after the stored
    ///   tip, at the wrong height, so the store goes on from its own anchor;
    /// - a configured cover-from: the lowest checkpoint at or above the
    ///   dat's base — a fresh store is based at the cover-aware base
    ///   (0 = full history), a store just extended down at the new lower
    ///   base, a store whose extension failed or didn't run at its own
    ///   base (rl-core's coverage gate keeps the scan refused meanwhile —
    ///   never a BrokenLink). The warm-window layout (based 60 records
    ///   below the table's newest checkpoint) anchors at that newest
    ///   checkpoint; an empty table (regtest) keeps the store's base as
    ///   the explicit mode base.
    ///
    /// `resume_from` is the stored tip when it sits at or above the
    /// driver's base, else `None` (cold start at the base).
    /// `birthday_base` is [`Self::resolve_base`]'s cover-aware base — the
    /// numeric base the non-`Base` modes resolve to.
    fn pass_driver(
        rows: &[Checkpoint],
        cover: Option<u64>,
        store_base: u64,
        store_tip: Option<u64>,
        birthday_base: u64,
        fallback: SyncMode,
    ) -> Result<(SyncMode, Option<u64>), LiveError> {
        let anchor = Self::store_anchor(rows, store_base);
        let mode = match cover {
            None => match anchor {
                Some(a) if a < birthday_base && store_tip.is_some_and(|t| t < birthday_base) => {
                    SyncMode::Base(a)
                }
                _ => fallback,
            },
            Some(_) if rows.is_empty() => SyncMode::Base(store_base),
            Some(_) => {
                let anchor = anchor.ok_or_else(|| {
                    LiveError::Sync(format!(
                        "store base {store_base} sits above the newest embedded \
                         checkpoint — the store cannot be anchored"
                    ))
                })?;
                SyncMode::Base(anchor)
            }
        };
        let base = match mode {
            SyncMode::Base(h) => h,
            // Birthday/Newest resolve to `resolve_base`'s cover-aware base.
            _ => birthday_base,
        };
        Ok((mode, store_tip.filter(|&t| t >= base)))
    }

    /// P5-FX-016f (PLAN §3.3): a base WITHOUT embedded pre-headers — any
    /// cover-aware base except the newest checkpoint and genesis — seeds
    /// its 60-header DGW window the same way the newest checkpoint's
    /// window is seeded: the dat opens 60 records below the base
    /// (`pre_window_base`) and the window fills those records, so the
    /// first diffbits gate above the base has its full window (an
    /// incomplete window fails closed to powLimit, which a
    /// real-difficulty chain's bits never match — the F2 stall).
    ///
    /// The window is fetched with the segment rule ([`fetch_checkpoint_window`]:
    /// previous row's hash → this row's hash; the trusted row commits to
    /// it — no DGW check of its own). Store shapes handled:
    /// - base `a−60`, records a (partial) window prefix — the fresh and
    ///   crash-resumed case: append the rest (idempotent);
    /// - base `a−60` whose record 0 is the anchor (a crash between the
    ///   rebuild's meta commit and rename on a build before P6-X45d, which
    ///   commits after the rename), or base `a` with record 0 the
    ///   anchor / empty (the pre-016f layout): rebuild the dat as
    ///   `window ++ current` via [`headers_dat::finish_extension`]
    ///   (staging swap; the caller re-takes the store);
    /// - any other base — untouched (a pending extension folds its own
    ///   window in when it finalises; a foreign layout keeps the
    ///   driver's ResumeBelowBase guard).
    ///
    /// Returns `Some(new_base)` when the store changed (caller drops and
    /// re-takes it), `None` when nothing was done.
    #[allow(clippy::too_many_arguments)] // 6 params — mirrors extend_down's context
    async fn seed_warm_window(
        &self,
        store: &mut Store,
        cps: &[Checkpoint],
        peers: &[Endpoint],
        cold_base: u64,
        fetcher: &TcpSegmentFetcher,
        remaining: Duration,
    ) -> Result<Option<u64>, LiveError> {
        if cold_base == 0 {
            // Genesis: PLAN §3.3 rules 1–2 (min-difficulty prefix) — the
            // first blocks need no window below them.
            return Ok(None);
        }
        let target = cold_base.saturating_sub(DGW_WINDOW);
        let dbase = store.dat.base_height();
        if dbase != target && dbase != cold_base {
            return Ok(None); // foreign / pending-extension layout
        }
        let cp = cps
            .iter()
            .find(|c| c.height == cold_base)
            .ok_or_else(|| LiveError::Store(format!("no checkpoint row at {cold_base}")))?;
        let window = fetch_checkpoint_window(
            fetcher,
            peers,
            cps,
            cold_base,
            self.params.genesis_hash,
            Instant::now() + remaining,
        )
        .await
        .map_err(|e| LiveError::Sync(e.to_string()))?;
        let count = store.dat.len() as usize;
        let first = if count > 0 {
            store.read_header(dbase)
        } else {
            None
        };
        if dbase == target {
            // Fresh or crash-resumed shape: the records (when any) sit
            // at the window's heights.
            let window_prefix = count <= window.len()
                && (count == 0 || {
                    let mut ok = true;
                    for (i, w) in window.iter().take(count).enumerate() {
                        if store
                            .read_header(dbase + i as u64)
                            .is_none_or(|h| h.hash() != w.hash())
                        {
                            ok = false;
                            break;
                        }
                    }
                    ok
                });
            if window_prefix {
                // Append the not-yet-seeded records. The first record
                // links into the checkpoint row (verified at fetch time
                // — the trusted row commits to the window); the append's
                // own link check covers the rest.
                for (i, hdr) in window.iter().enumerate().skip(count) {
                    let h = store
                        .append(hdr)
                        .map_err(|e| LiveError::Store(format!("window seed: {e}")))?;
                    let expect = target + i as u64;
                    if h != expect {
                        return Err(LiveError::Store(format!(
                            "window seed wrote height {h}, expected {expect}"
                        )));
                    }
                }
                eprintln!(
                    "live: seeded {} window headers below base {cold_base} ({} already present)",
                    window.len(),
                    count
                );
                return Ok(None); // in-place change; no re-take needed
            }
            if first.is_some_and(|h| h.hash() == cp.hash) {
                // Record 0 is the ANCHOR (a crash between the rebuild's
                // meta commit and rename, on a build before P6-X45d, left
                // the old layout under the lower base): rebuild as
                // window ++ current.
                let current = store.dat.raw_records().to_vec();
                headers_dat::finish_extension(&store.dir, store.db(), &current, 0, target, &window)
                    .map_err(|e| LiveError::Store(e.to_string()))?;
                eprintln!(
                    "live: rebuilt the dat with {} window headers below base {cold_base}",
                    window.len()
                );
                return Ok(Some(target)); // caller drops + re-takes
            }
            return Ok(None); // foreign layout — leave it
        }
        // dbase == cold_base: the pre-016f layout (record 0 the anchor,
        // or the dat still empty) — rebuild it with the window below.
        if first.is_none_or(|h| h.hash() == cp.hash) {
            let current = store.dat.raw_records().to_vec();
            headers_dat::finish_extension(&store.dir, store.db(), &current, 0, target, &window)
                .map_err(|e| LiveError::Store(e.to_string()))?;
            eprintln!(
                "live: rebuilt the dat with {} window headers below base {cold_base}",
                window.len()
            );
            return Ok(Some(target)); // caller drops + re-takes
        }
        // A foreign layout we cannot interpret — leave it alone (the
        // driver's ResumeBelowBase guard applies).
        Ok(None)
    }

    /// Fable 016 (D3): when the configured cover-from height resolves
    /// below this store's base (`cold_base < b`), extend the store down —
    /// fetch `[a..b)` with the checkpoint-anchored rules
    /// ([`extend_headers`]) into a temp file, then atomically swap it over
    /// `headers.dat` (`headers_dat::finish_extension`). Returns `true` when
    /// the swap happened (the caller re-takes the store), `false` when
    /// nothing was needed. A partial attempt leaves its temp file; the
    /// next pass resumes from it without re-fetching.
    ///
    /// P6-X45c (X45b review C3): the fetched prefix must link to the
    /// store's record `b`. The fetch holds the last stretch against that
    /// record's parent hash ([`rows_with_base_link`]); a finished temp
    /// file that still does not link (one an older build completed) is
    /// cut back to the last checkpoint row below `b` instead of being
    /// swapped in, and the next pass fetches the stretch again.
    async fn extend_down(
        &self,
        store: &mut Store,
        cps: Option<&CheckpointTable>,
        peers: &[Endpoint],
        cold_base: u64,
        fetcher: &TcpSegmentFetcher,
        remaining: Duration,
    ) -> Result<bool, LiveError> {
        let Some(rows) = cps.map(CheckpointTable::as_slice) else {
            // Regtest: no checkpoints to extend down to.
            return Ok(false);
        };
        let a = cold_base;
        let b = store.dat.base_height();
        if a >= b || store.dat.is_empty() {
            return Ok(false);
        }
        let anchor_hash = if a == 0 {
            self.params.genesis_hash
        } else {
            rows.iter()
                .find(|c| c.height == a)
                .map(|c| c.hash)
                .ok_or_else(|| LiveError::Sync(format!("no checkpoint row at {a}")))?
        };
        // Resume from a temp file a previous attempt left (a crash or a
        // deadline): the reader truncates a partial record and re-verifies
        // record 0 against the row's hash. A temp file anchored on
        // another row (the cover moved while an extension was
        // unfinished) is deleted there and this pass starts fresh at `a`
        // (P6-X45c fix round, X45c review C9).
        let (start, window_hdrs, cursor) =
            match headers_dat::read_extension_progress(&store.dir, a, anchor_hash)
                .map_err(|e| LiveError::Store(e.to_string()))?
            {
                Some(p) => p,
                None => (a, Vec::new(), BlockHash::ZERO),
            };
        let base_h = start.saturating_sub(window_hdrs.len() as u64);
        let temp_window: Vec<HeaderMeta> = window_hdrs
            .iter()
            .enumerate()
            .map(|(i, h)| HeaderMeta {
                height: base_h + i as u64,
                time: h.time,
                bits: h.bits,
            })
            .collect();
        let deadline = Instant::now() + remaining;
        // P5-FX-016f (PLAN §3.3): seed A's 60-header window BEFORE the
        // `[a..b)` fetch — the diffbits gate for the first headers above
        // A needs the window below A (incomplete windows fail closed to
        // powLimit, which a real-difficulty chain's bits never match).
        // Fetched with the fresh-store window's segment rule (the row
        // commits to it: no DGW check of its own). The window lives in
        // memory — a crash loses only this pass's fetch (one ≤ 2000-
        // header batch); the temp file keeps its `[a..b)` layout so the
        // extension itself resumes as before. Genesis has nothing below
        // it (PLAN §3.3 rules 1–2).
        let fetched_window: Vec<BlockHeader> = if a == 0 {
            Vec::new()
        } else {
            fetch_checkpoint_window(fetcher, peers, rows, a, self.params.genesis_hash, deadline)
                .await
                .map_err(|e| LiveError::Sync(e.to_string()))?
        };
        // The gate's difficulty context: the fetched window's metas
        // prepended to the temp file's tail. `extend_headers` keeps the
        // trailing 61, so a resumed `start` ≤ a+60 still sees the full
        // window below A.
        let window: Vec<HeaderMeta> = fetched_window
            .iter()
            .enumerate()
            .map(|(i, h)| HeaderMeta {
                height: a.saturating_sub(DGW_WINDOW) + i as u64,
                time: h.time,
                bits: h.bits,
            })
            .chain(temp_window)
            .collect();
        let rec = Arc::clone(&self.ban_hook);
        let dir = store.dir.clone();
        let progressed = &self.extension_progressed;
        // P6-X52b: has the pass got somewhere
        // (`LiveTip::extension_progressed`)? See [`ExtensionCount`].
        // P6-X60: the progress screens show the pass's count meanwhile.
        let count = ExtensionCount::new(start.saturating_sub(a), progressed).shown(b - a);
        let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
            headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())?;
            count.appended(batch.len() as u64);
            Ok(())
        };
        // P6-X45b (X52b review C3): a segment whose persisted part proved
        // bad is cut back to its checkpoint row (see `extend_headers`).
        // P6-X45c (X45b review C8): the record kept last is checked
        // against the row BEFORE the cut; a temp file that does not hold
        // the row there is deleted (the next pass starts again at `a`)
        // instead of being left cut with a cursor no peer links to.
        let genesis = self.params.genesis_hash;
        let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
            let keep = through.saturating_sub(a) + 1;
            let row_hash = rows
                .iter()
                .find(|c| c.height == through)
                .map(|c| c.hash)
                .or((through == 0).then_some(genesis));
            let kept = match row_hash {
                Some(h) => headers_dat::rewind_extension_to_row(&dir, keep, h),
                None => headers_dat::rewind_extension_records(&dir, keep),
            };
            count.rewound(if kept.is_ok() { keep } else { 0 });
            kept.map_err(|e| e.to_string())
        };
        let policy = self.policy()?;
        // P6-X45c (X45b review C3): the last stretch is held against the
        // parent hash the store's own record `b` names.
        let base_prev = store
            .dat
            .read_at(b)
            .ok_or_else(|| LiveError::Store(format!("no base record at {b}")))?
            .prev_block;
        let linked_rows = rows_with_base_link(rows, a, b, base_prev);
        let local = extend_headers(
            fetcher,
            peers,
            &linked_rows,
            a,
            b,
            start,
            window,
            cursor,
            b,
            self.net,
            &policy,
            self.params.genesis_hash,
            deadline,
            &*rec,
            &mut persist,
            &mut rewind,
        )
        .await
        .map_err(|e| LiveError::Sync(e.to_string()))?;
        if local + 1 < b {
            return Err(LiveError::Sync(format!(
                "extension reached {local} of {b} (incomplete this pass)"
            )));
        }
        // The temp file holds [a..b): the finalized dat is the fetched
        // window (60 records below the new base, P5-FX-016f) + the prefix
        // + the store's current records (record 0 = the old base).
        // Commit the new base, swap the dat.
        let current = store.dat.raw_records().to_vec();
        // P6-X45c (X45b review C3): a complete temp file that does not
        // link to record `b` is not swapped in. This pass's own fetch
        // cannot end here (the row at `b − 1` above); a temp file
        // completed before that check existed can. Cut it back to the
        // last real row; the next pass fetches the stretch again.
        if !headers_dat::extension_prefix_links(&store.dir, &current, b - a)
            .map_err(|e| LiveError::Store(e.to_string()))?
        {
            let row = rows
                .iter()
                .map(|c| c.height)
                .filter(|h| (a..b).contains(h))
                .max()
                .unwrap_or(a);
            rewind(row).map_err(LiveError::Store)?;
            return Err(LiveError::Sync(format!(
                "the extension's headers above {row} do not link to the store's base {b}: taken back, fetched again next pass"
            )));
        }
        let new_base = a.saturating_sub(fetched_window.len() as u64);
        headers_dat::finish_extension(
            &store.dir,
            store.db(),
            &current,
            b - a,
            new_base,
            &fetched_window,
        )
        .map_err(|e| LiveError::Store(e.to_string()))?;
        Ok(true)
    }

    /// The persistent PoW policy, built on first use (P4-G-F2 decision 2):
    /// the audit pool outlives each `headers()` call, so background audits
    /// keep hashing through a wallet's steady state and the next run
    /// collects their settled outcomes (the driver's drain). Synchronous:
    /// no await inside the critical section.
    fn policy(&self) -> Result<PowPolicy, LiveError> {
        let mut slot = self.policy.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(p) = slot.as_ref() {
            return Ok(p.clone());
        }
        let pool = AuditPool::with_threads(
            pool_size(std::thread::available_parallelism().map_or(4, |p| p.get())),
            Arc::new(GhostRiderHasher),
        )
        .map_err(|e| LiveError::Runtime(format!("audit pool: {e}")))?;
        let rec = Arc::clone(&self.ban_hook);
        let ban: Arc<dyn PeerBanHook> = rec;
        let policy = PowPolicy::new(PolicyEngine::new(false), pool, ban)
            .map_err(|e| LiveError::Runtime(format!("tip-window gate pool: {e}")))?;
        *slot = Some(policy.clone());
        Ok(policy)
    }

    /// The ordered endpoint list for a live phase (P4-A2-1 decisions 1+2):
    /// [`Self::candidate_slots`] under the PLAN §5.3 caps enforced by
    /// [`pick_slots`] (8 slots, 2 per /16, ≥4 /16s when the pool allows).
    fn ordered_endpoints(&self) -> Vec<Endpoint> {
        let mut rng: StdRng = rand::make_rng();
        pick_slots(&self.candidate_slots(), &ManagerConfig::default(), &mut rng)
    }

    /// P6-X107: the endpoints a handshake round dials — the peers wired so
    /// far, then [`DIALS_PER_MISSING_PEER`] candidates per missing one, so
    /// dead candidates do not leave the round short. The same list as
    /// [`Self::ordered_endpoints`] when eight peers are wired, or when the
    /// pool has no more to give.
    fn round_endpoints(&self) -> Vec<Endpoint> {
        let slots = self.candidate_slots();
        let wired = slots
            .iter()
            .filter(|s| s.tier == PeerTier::Handshaken)
            .count()
            .min(OUTBOUND_PEERS);
        let cfg = ManagerConfig {
            outbound_slots: wired + (OUTBOUND_PEERS - wired) * DIALS_PER_MISSING_PEER,
            ..ManagerConfig::default()
        };
        let mut rng: StdRng = rand::make_rng();
        pick_slots(&slots, &cfg, &mut rng)
    }

    /// The candidates for an outbound slot, deduplicated: the peers that
    /// passed this run's handshake, the address book (banned peers
    /// skipped), smartnode addresses from the stored SML (mainnet: 10226
    /// only), the embedded seeds. [`pick_slots`] orders them (the book
    /// comes before the smartnodes here, so a book peer that is a smartnode
    /// keeps its score).
    fn candidate_slots(&self) -> Vec<PeerSlot> {
        let now = now_unix();
        let mut slots: Vec<PeerSlot> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let book = match SqliteAddressStore::open(&self.store_dir.join("chain.sqlite")) {
            Ok(addr) => addr.load(),
            Err(_) => Vec::new(),
        };
        let banned: BTreeSet<String> = book
            .iter()
            .filter(|r| r.banned_until.is_some_and(|u| u > now))
            .map(|r| endpoint_key(&r.endpoint))
            .collect();
        // Handshaken peers (cumulative across passes, P4-A2-F1).
        let handshaken = self.handshaken.lock().unwrap_or_else(|p| p.into_inner());
        for (ep, score) in handshaken.iter() {
            if !banned.contains(&endpoint_key(ep)) {
                push_slot(
                    &mut slots,
                    &mut seen,
                    ep.clone(),
                    PeerTier::Handshaken,
                    *score,
                );
            }
        }
        drop(handshaken);
        // The address book.
        for r in book {
            if !banned.contains(&endpoint_key(&r.endpoint)) {
                push_slot(&mut slots, &mut seen, r.endpoint, PeerTier::Book, r.score);
            }
        }
        // Smartnodes, once the SML is stored.
        for ep in self.smartnode_endpoints() {
            if !banned.contains(&endpoint_key(&ep)) {
                push_slot(&mut slots, &mut seen, ep, PeerTier::Smartnode, 0.0);
            }
        }
        // The embedded seeds (banned ones too: the last resort).
        for ep in &self.endpoints {
            push_slot(&mut slots, &mut seen, ep.clone(), PeerTier::Seed, 0.0);
        }
        let cfg = ManagerConfig::default();
        // P6-A2r: skip the endpoints that failed in this process (a dial
        // round marks them; a success clears them). The floor is this
        // round's OUTBOUND SLOTS: if skipping would leave fewer
        // candidates than the round needs, the least recently failed
        // ones are taken back — a small pool (e.g. the regtest
        // harness's one-/16 cluster) dials everything exactly as before.
        {
            let now = now_unix() as u64;
            let mem = self
                .dial_memory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let keep: BTreeSet<String> = mem
                .keep(
                    &slots.iter().map(|s| s.endpoint.clone()).collect::<Vec<_>>(),
                    cfg.outbound_slots,
                    now,
                )
                .iter()
                .map(ToString::to_string)
                .collect();
            drop(mem);
            slots.retain(|s| keep.contains(&s.endpoint.to_string()));
        }
        slots
    }

    /// P6-X107: fold a refill round (the tip probe's, or the scan's) into
    /// the same state a header pass leaves: the dial memory, the handshaken
    /// list and the measured handshakes, plus the fact for
    /// [`Self::take_refilled`].
    fn fold_refill(&self, results: &[(Endpoint, Option<u64>, u64)]) {
        self.settle_dials(results);
        let addr = match SqliteAddressStore::open(&self.store_dir.join("chain.sqlite")) {
            Ok(addr) => addr,
            Err(e) => {
                eprintln!("live: refill: opening the address book failed: {e}");
                return;
            }
        };
        let mut mgr = PeerManager::new(addr);
        {
            let mut handshaken = self.handshaken.lock().unwrap_or_else(|p| p.into_inner());
            let carried = std::mem::take(&mut *handshaken);
            *handshaken = crate::peers::settle_handshaken(&mut mgr, carried, results, now_unix());
        }
        let mut measured = self
            .last_handshake_ms
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        measured.retain(|(ep, _)| !results.iter().any(|(r, _, _)| r == ep));
        measured.extend(
            results
                .iter()
                .filter(|(_, h, _)| h.is_some())
                .map(|(ep, _, ms)| (ep.clone(), *ms)),
        );
        let wired: Vec<Endpoint> = measured
            .iter()
            .rev()
            .take(OUTBOUND_PEERS)
            .map(|(ep, _)| ep.clone())
            .collect();
        drop(measured);
        *self.refilled.lock().unwrap_or_else(|p| p.into_inner()) = Some(wired);
    }

    /// P6-X107: the peers wired after a refill round that ran since the last
    /// call (`None`: none ran) — the published peer count follows it, as it
    /// follows a header pass.
    pub fn take_refilled(&self) -> Option<Vec<Endpoint>> {
        self.refilled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// P6-A2r: the endpoints a dial round dials from `eps` right now —
    /// the dial-failure memory's [`DialMemory::keep`] with the round's
    /// own floor (`need`): outbound slots for the header-pass rounds,
    /// [`MIN_TIP_PEERS`] for the tip probe, [`MIN_SCAN_PEERS`] for the
    /// scan and mempool dials.
    fn dialable(&self, eps: &[Endpoint], need: usize) -> Vec<Endpoint> {
        let now = now_unix() as u64;
        let mem = self
            .dial_memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        mem.keep(eps, need, now)
    }

    /// P6-A2r: fold a dial round's handshake results into the
    /// failure memory — a successful handshake (`height` present) clears
    /// the endpoint's mark; a failure (refused, timed out, or the
    /// handshake never completed) marks it for [`DIAL_FAIL_SKIP_SECS`].
    fn settle_dials(&self, results: &[(Endpoint, Option<u64>, u64)]) {
        let now = now_unix() as u64;
        let mut mem = self
            .dial_memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (ep, height, _) in results {
            match height {
                Some(_) => mem.clear(ep),
                None => mem.mark_failed(ep, now),
            }
        }
    }

    /// P6-A2r: record ONE scan/mempool dial's outcome — those rounds
    /// dial peer by peer (not via `handshake_all`), so each connect's
    /// success or failure lands in the memory individually.
    fn record_dial(&self, ep: &Endpoint, succeeded: bool) {
        let now = now_unix() as u64;
        let mut mem = self
            .dial_memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if succeeded {
            mem.clear(ep);
        } else {
            mem.mark_failed(ep, now);
        }
    }

    /// Smartnode endpoints from the stored SML (P4-A2-1 decision 2): valid
    /// entries only, and on mainnet 10226-only (network rule). Empty until
    /// the SML phase has stored a snapshot.
    ///
    /// P4F-15 (finding 031): the list is CACHED against the stored SML
    /// snapshot's identity (`sml_snapshots` row height + merkle root —
    /// a one-row read, never the whole-snapshot deserialisation). The
    /// list is rebuilt only when that identity changes (an SML save),
    /// not on every call — `ordered_endpoints` calls this once per
    /// phase, per round.
    fn smartnode_endpoints(&self) -> Vec<Endpoint> {
        let pool = crate::live::shared_store::SharedStore::for_dir(&self.store_dir);
        // The snapshot identity: one row, no blob deserialisation.
        let identity: Option<(i64, [u8; 32])> =
            match pool.with_store(|s| -> Result<Option<(i64, [u8; 32])>, String> {
                use rusqlite::Error as SqlError;
                let res = s.db().query_row(
                    "SELECT height, merkle_root FROM sml_snapshots WHERE height = -1",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                );
                match res {
                    Ok((h, mr)) if mr.len() == 32 => {
                        let mut b = [0u8; 32];
                        b.copy_from_slice(&mr);
                        Ok(Some((h, b)))
                    }
                    Ok(_) => Ok(None), // a malformed row: rebuild (it will be empty)
                    Err(SqlError::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.to_string()),
                }
            }) {
                Err(e) if smartnode_probe_skip(&e) => {
                    // P5-FX-016f: fresh dir before cold init — the probe
                    // skips silently (no `missing Core checkpoint at
                    // height 5145` line; cold init seeds the rows and
                    // later probes read them normally).
                    return Vec::new();
                }
                Err(e) => {
                    eprintln!("live: smartnode snapshot read failed: {e}");
                    return Vec::new();
                }
                Ok(inner) => match inner {
                    Ok(id) => id,
                    Err(e) => {
                        eprintln!("live: smartnode snapshot read failed: {e}");
                        return Vec::new();
                    }
                },
            };
        if let Some((h, root, eps)) = self
            .smartnodes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            && Some((h, root)) == identity
        {
            return eps;
        }
        let eps: Vec<Endpoint> = match pool.with_store(|s| {
            let Ok(Some(state)) = crate::sml::SmlStore::load_latest(s.db()) else {
                return Vec::new();
            };
            state
                .entries()
                .values()
                .filter(|e| e.is_valid)
                .filter_map(smartnode_endpoint)
                .filter(|ep| self.chain != Chain::Mainnet || ep.port == MAINNET_P2P_PORT)
                .collect()
        }) {
            Ok(eps) => eps,
            Err(e) if smartnode_probe_skip(&e) => {
                return Vec::new(); // P5-FX-016f: fresh-dir probe — silent skip
            }
            Err(e) => {
                eprintln!("live: smartnode snapshot load failed: {e}");
                return Vec::new();
            }
        };
        if let Some(id) = identity {
            *self.smartnodes.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((id.0, id.1, eps.clone()));
        }
        eps
    }

    /// The chain directory (`<data_dir>/<chain>`): `chain.sqlite`,
    /// `headers.dat` and the `wallets/` directory live here (P4-A4-1:
    /// the pump reads its resume point and the wallet's partition key
    /// out of it).
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// The network parameters (P4-A4-1: the pump opens the wallet's
    /// ledger read-only from the same directory).
    pub fn params(&self) -> Params {
        self.params
    }

    /// The store's current header tip height, or 0 when no headers are
    /// stored yet (P4-A4-1: the pump's scan range top and the "a peer
    /// announced a new tip" comparison baseline).
    pub fn tip_height(&self) -> u64 {
        crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .with_store(|s| s.dat.tip_height().unwrap_or(0))
            .unwrap_or(0)
    }

    /// P6-G10 (finding 024 a): the peers that completed the handshake on
    /// the last header pass — the endpoints `headers_async` stored in
    /// `last_handshake_ms`, in stored order. Empty before the first pass.
    /// rl-core counts their /16 spread for the published peer facts.
    pub fn last_handshaken(&self) -> Vec<Endpoint> {
        self.last_handshake_ms
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(ep, _)| ep.clone())
            .collect()
    }

    /// A lightweight tip probe (P4-A4-1): handshake endpoints and return
    /// the highest tip any peer ANNOUNCED (the version message's starting
    /// height) — `None` when no peer answered. No header fetch: the
    /// caller compares the result against [`Self::tip_height`] and runs
    /// [`Self::headers`] only when a new tip was announced or its
    /// fallback timer fired.
    ///
    /// P6-A2b item 2: a quiet round probes a ROTATING subset
    /// (`probe_endpoints` — a cyclic window of `PROBE_SUBSET`, tip
    /// agreement's floor, so the probe never falls below what agreement
    /// needs) instead of every endpoint; a round whose responders
    /// disagree (spread > `PROBE_SPREAD`) or that saw a NEW tip widens
    /// the next round to all endpoints. Detection is unchanged: the pump
    /// still advances on any announced tip above the stored one, and the
    /// widened round restores the all-endpoint view.
    pub fn peer_tips(&self) -> Result<Option<u64>, LiveError> {
        // P6-A2r: the probe round's floor is tip agreement's —
        // [`MIN_TIP_PEERS`] responders; the dial-failure memory skips an
        // endpoint that failed in this process unless the round would be
        // left below that floor.
        // P6-X107: with fewer than eight peers wired the round fills up the
        // same way a header pass does, at most once per [`REFILL_GAP_SECS`].
        let refill = self.refill_endpoints();
        let results = match refill {
            Some(eps) => {
                let results = self.rt.block_on(handshake_fill(
                    &self.params,
                    &eps,
                    self.proxy,
                    OUTBOUND_PEERS,
                    OUTBOUND_PEERS,
                    0,
                ));
                self.fold_refill(&results);
                results
            }
            None => {
                let eps = self.dialable(&self.probe_endpoints(), MIN_TIP_PEERS);
                let results = self
                    .rt
                    .block_on(handshake_all(&self.params, &eps, self.proxy));
                // P6-A2r: fold this round's outcomes into the failure
                // memory — a dead probe endpoint costs at most one probe
                // round's timeout.
                self.settle_dials(&results);
                results
            }
        };
        // P4F-13 (Fable F020): keep this round's handshake results — a
        // `headers` pass that follows in the same pump round reuses them
        // on pass 1 instead of dialing every peer again.
        *self.last_probe.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((now_unix(), results.to_vec()));
        let announced: Vec<u64> = results.iter().filter_map(|(_, h, _)| *h).collect();
        // P6-A2b item 2: widen the NEXT round when this one was not
        // quiet — fewer than the agreement floor answered, the
        // responders DISAGREE (spread > [`PROBE_SPREAD`]: a tip the
        // subset caught out of step with the rest), or a NEW tip was
        // announced above the stored one.
        let quiet = match (announced.iter().max(), announced.iter().min()) {
            (Some(&hi), Some(&lo)) => {
                announced.len() >= MIN_TIP_PEERS
                    && hi <= self.tip_height()
                    && hi - lo <= PROBE_SPREAD
            }
            _ => false,
        };
        if !quiet {
            self.probe_wide.store(true, Ordering::SeqCst);
        }
        Ok(announced.into_iter().max())
    }

    /// P6-X107: the endpoints of a refill round — `None` with eight peers
    /// wired, with no more candidates than a round dials anyway (a small
    /// pool), or within [`REFILL_GAP_SECS`] of the last one.
    fn refill_endpoints(&self) -> Option<Vec<Endpoint>> {
        let now = now_unix();
        let last = self.last_refill.load(Ordering::SeqCst);
        if now.saturating_sub(last) < REFILL_GAP_SECS {
            return None;
        }
        let eps = self.round_endpoints();
        if eps.len() <= OUTBOUND_PEERS {
            return None;
        }
        self.last_refill.store(now, Ordering::SeqCst);
        Some(eps)
    }

    /// P6-A2b item 2: the endpoints this probe round handshakes. A
    /// widened round (the previous one disagreed or saw a new tip) — or
    /// a pool too small to rotate (≤ [`PROBE_SUBSET`], or fewer than two
    /// distinct /16 groups, e.g. a loopback harness cluster: no
    /// diversity to rotate across) — probes ALL endpoints, exactly as
    /// before. Otherwise a quiet round probes a cyclic window of
    /// [`PROBE_SUBSET`] starting at the rotation counter: with
    /// `pick_slots`' per-/16 cap (two peers) any three span ≥ 2 distinct
    /// groups, so the window never probes fewer than tip agreement
    /// needs, and every endpoint is probed within `len / PROBE_SUBSET`
    /// quiet rounds.
    fn probe_endpoints(&self) -> Vec<Endpoint> {
        let eps = self.ordered_endpoints();
        if eps.len() <= PROBE_SUBSET {
            return eps;
        }
        let groups: BTreeSet<u64> = eps.iter().map(|e| sixteen_key(&e.host)).collect();
        if groups.len() < 2 {
            return eps;
        }
        if self.probe_wide.swap(false, Ordering::SeqCst) {
            return eps;
        }
        let start = (self.probe_round.fetch_add(1, Ordering::SeqCst) % eps.len() as u64) as usize;
        (0..PROBE_SUBSET)
            .map(|k| eps[(start + k) % eps.len()].clone())
            .collect()
    }

    /// Phase 1 (PLAN §5.2 step 3): handshake all endpoints, run header
    /// sync in passes (resume-based), and report the store's tip. See
    /// `Self::headers_async`.
    pub fn headers(&self) -> Result<LiveTip, LiveError> {
        self.rt.block_on(self.headers_async())
    }

    /// Phase 2 (step 4): the SML state at `tip − [`FINALITY_DELAY`]`,
    /// verified against the stored headers. Returns the SML height the
    /// state covers.
    pub fn sml(&self, tip: u64) -> Result<u64, LiveError> {
        self.rt.block_on(async {
            // P4F-15 (finding 031): the round's shared store (a lease —
            // it goes back to the pool on every exit path, so the next
            // phase's open reuses this buffer instead of re-reading the
            // dat).
            let mut lease = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                .lease()
                .map_err(|e| LiveError::Store(e.to_string()))?;
            let store = lease
                .store_mut()
                .ok_or_else(|| LiveError::Store("pool produced no store".to_string()))?;
            let target = tip.saturating_sub(FINALITY_DELAY);
            // sml_probe's pattern: cross-check the diff against the one
            // stored header it lands on (a single-pair SliceHeaders), plus
            // the latest SML row's own header (P6-X25), so a row left on a
            // replaced block below the target is skipped instead of being
            // offered to peers as the diff base round after round.
            let header = store.read_header(target).ok_or_else(|| {
                LiveError::Sml(format!("header at {target} missing from the store"))
            })?;
            let mut pairs = vec![(target, header)];
            if let Some(base) = latest_row_header(store, target) {
                pairs.insert(0, base);
            }
            let headers = SliceHeaders::new(&pairs);
            let fetcher =
                TcpMnListFetcher::new(self.params.magic).with_read_timeout(SML_READ_TIMEOUT);
            let fetcher = match self.proxy {
                // P4F-12: the SML diff rides the same routing as every
                // other connection; `Proxy::None` keeps the direct default.
                Proxy::Socks5(addr) => fetcher.with_proxy(addr),
                Proxy::None => fetcher,
            };
            let sync = SmlSync::with_fetcher(fetcher);
            // P4-A2-1: the ordered list (handshaken first), not the raw
            // endpoint order.
            let eps = self.ordered_endpoints();
            let (state, fresh) = sync
                .state_at(store.db(), &headers, target, &eps)
                .await
                .map_err(|e| LiveError::Sml(e.to_string()))?;
            let height = state.height() as u64;
            eprintln!("live: sml at {height} (target {target}, freshly fetched: {fresh})");
            Ok(height)
        })
    }

    /// Phase 3 (step 5): the `getsporks` burst from the first peer that
    /// answers; every message is verified against the network's spork
    /// key before `sporks::insert` (an invalid message is skipped, as in
    /// Core `ProcessSpork`). Errors when no peer answers or nothing
    /// verifies.
    pub fn sporks(&self) -> Result<(), LiveError> {
        self.rt.block_on(async {
            // P4F-15 (finding 031): lease — the round's shared store
            // (returned to the pool on every exit path, closed-and-
            // flushed by the header run's own handle when needed).
            let mut lease = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                .lease()
                .map_err(|e| LiveError::Store(e.to_string()))?;
            let store = lease
                .store_mut()
                .ok_or_else(|| LiveError::Store("pool produced no store".to_string()))?;
            // P6-A2e: per-phase freshness — a stored set younger than the
            // TTL is still valid: skip the burst (≈ 9 s per process on
            // mainnet, finding 023); the next cycle past the TTL
            // refreshes in the background.
            let now = now_unix() as u64;
            let last = meta_get_u64(store.db(), META_SPORKS_REFRESHED_AT);
            if !spork_refresh_due(last, now) {
                eprintln!(
                    "live: sporks: {} s since the last refresh (< {SPORK_FRESH_SECS}) — skipping the burst",
                    now.saturating_sub(last.unwrap_or(now))
                );
                return Ok(());
            }
            let mut last_err = String::new();
            // P4-A2-1 decision 3: the handshaken list first, not the raw
            // endpoint order (dead seeds used to burn the connect budget
            // in order before the live peers).
            let eps = self.ordered_endpoints();
            for ep in &eps {
                match fetch_sporks(
                    &self.params,
                    ep,
                    self.proxy,
                    CONNECT_TIMEOUT,
                    SPORK_DEADLINE,
                )
                .await
                {
                    Ok(sporks) => {
                        let mut inserted = 0usize;
                        let mut verified_all = true;
                        for s in &sporks {
                            match crate::sporks::verify(s, &self.params) {
                                Ok(()) => {
                                    if crate::sporks::insert(store.db(), s).is_ok() {
                                        inserted += 1;
                                    } else {
                                        eprintln!(
                                            "live: spork {} from {ep} failed to insert",
                                            s.spork_id
                                        );
                                    }
                                }
                                Err(e) => {
                                    verified_all = false;
                                    eprintln!("live: skipping spork {} from {ep}: {e}", s.spork_id)
                                }
                            }
                        }
                        if sporks.is_empty() || verified_all {
                            // The responding peer's whole set verifies:
                            // the state is as fresh as the peer knows —
                            // a successful refresh (record it even when
                            // nothing newer was inserted).
                            meta_set_u64(store.db(), META_SPORKS_REFRESHED_AT, now);
                            if inserted > 0 {
                                eprintln!(
                                    "live: sporks: inserted {inserted} from {ep} (refresh recorded)"
                                );
                            } else {
                                eprintln!(
                                    "live: sporks: {} verified, nothing newer to insert (refresh recorded)",
                                    sporks.len()
                                );
                            }
                            return Ok(());
                        }
                        last_err = format!("{ep}: {inserted}/{len} inserted; some sporks failed verification", len = sporks.len());
                    }
                    Err(e) => {
                        last_err = e.to_string();
                    }
                }
            }
            Err(LiveError::Sporks(last_err))
        })
    }

    /// The best `clsig` with a per-peer budget: unlike
    /// [`fetch_best_clsig`] run over the whole list (where one peer may
    /// hold the entire [`CLSIG_DEADLINE`]), each endpoint gets at most
    /// [`CLSIG_PEER_BUDGET`] of what remains, so a silent bloom peer —
    /// the regtest controller, frozen-mocktime, never sends the CLSIG inv —
    /// cannot starve the smartnodes that do. Same error semantics as
    /// [`fetch_best_clsig`]: the first delivered `clsig` wins; `NoBloomPeer`
    /// counts an endpoint that never qualified, `DeadlineExceeded` one that
    /// was asked (bloom) but stayed silent.
    async fn fetch_clsigs(&self) -> Result<Clsig, ClsigFetchError> {
        let started = Instant::now();
        // P4-A2-1 decision 3: the handshaken list first, not the raw
        // endpoint order — a silent seed no longer holds the per-peer
        // budget ahead of live peers.
        let eps = self.ordered_endpoints();
        let mut bloom_peers = 0usize;
        for ep in &eps {
            let per = CLSIG_DEADLINE.saturating_sub(started.elapsed());
            if per.is_zero() {
                break;
            }
            let budget = per.min(CLSIG_PEER_BUDGET);
            match fetch_best_clsig(
                &self.params,
                std::slice::from_ref(ep),
                self.proxy,
                CONNECT_TIMEOUT,
                budget,
            )
            .await
            {
                Ok(c) => return Ok(c),
                Err(ClsigFetchError::NoBloomPeer(_)) => {}
                Err(ClsigFetchError::DeadlineExceeded) => bloom_peers += 1,
            }
        }
        if bloom_peers == 0 {
            Err(ClsigFetchError::NoBloomPeer(eps.len()))
        } else {
            Err(ClsigFetchError::DeadlineExceeded)
        }
    }

    /// Phase 4 (step 6): the best `clsig` over the peers, verified
    /// through the guard chain built from our stored headers
    /// (`h − 8..h`, `rl_bls::SIGN_HEIGHT_OFFSET`) against the §3.9
    /// quorum pool, then the live-mode arithmetic at `tip`. No ChainLock
    /// found is `{ None, false }`, not an error. A lock we cannot pin is
    /// the same — no-ChainLock mode, never an error: it did not verify,
    /// or its guard window is not fully stored (a fresh wallet cold-opens
    /// at the newest checkpoint, far above mainnet's live lock; a peer's
    /// bogus height stalls startup neither way). `height` is `Some` only
    /// for a verified, live lock (`pinned_height`), so a forged clsig
    /// can never carry the ledger's `cl_ok` pin.
    pub fn chainlock(&self, tip: u64) -> Result<LiveLock, LiveError> {
        self.rt.block_on(async {
            let clsig = match self.fetch_clsigs().await {
                Ok(c) => c,
                Err(ClsigFetchError::DeadlineExceeded) => {
                    return Ok(LiveLock {
                        height: None,
                        live: false,
                    });
                }
                Err(e) => return Err(LiveError::ChainLock(e.to_string())),
            };
            let h = clsig.height.max(0) as u64;
            eprintln!(
                "live: clsig height {h} hash {}",
                clsig.block_hash.to_display_hex()
            );
            // P6-A2e: per-phase freshness — keep the "not live" report
            // when the last accepted ChainLock is more than
            // `cl_live_window` behind the tip and the peers announce the
            // same best clsig the last process saw: the guard's
            // verification cannot change the outcome (`is_live` reports
            // NotLive on any gap over the window, whatever verifies), so
            // the relaunch skips it and the announcement is persisted
            // for the next process either way.
            {
                let mut lease = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                    .lease()
                    .map_err(|e| LiveError::Store(e.to_string()))?;
                let store = lease
                    .store_mut()
                    .ok_or_else(|| LiveError::Store("pool produced no store".to_string()))?;
                let last_accepted = crate::chainlock::last_accepted_height(store)
                    .map_err(|e| LiveError::ChainLock(e.to_string()))?;
                let last_best = read_clsig_announcement(store.db());
                if cl_keep_not_live(
                    tip,
                    self.net.cl_live_window,
                    last_accepted,
                    last_best.as_ref(),
                    &clsig,
                ) {
                    eprintln!(
                        "live: chainlock: keeping 'not live' (last accepted {last_accepted} is {} blocks behind tip {tip}, > {} window; clsig announcement unchanged at {h}) — skipping the guard verification",
                        tip.saturating_sub(u64::from(last_accepted)),
                        self.net.cl_live_window
                    );
                    return Ok(LiveLock {
                        height: None,
                        live: false,
                    });
                }
                write_clsig_announcement(store.db(), &clsig);
            }
            // P4-A2-1: ordered list (handshaken first) for the guard's
            // quorum-score fetches too.
            let eps = self.ordered_endpoints();
            // P4F-15 (finding 031): the guard owns its store across the
            // await — take it out of the round's shared pool (a taken
            // handle; the pool reopens after the lock check, when the
            // dat usually has grown anyway).
            let mut store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                .take_store()
                .map_err(|e| LiveError::Store(e.to_string()))?;
            let offset = rl_bls::SIGN_HEIGHT_OFFSET as u64;
            let store_base = store.dat.base_height();
            let store_tip = store.dat.tip_height().unwrap_or(0);
            if !guard_chain_stored(h, offset, store_base, store_tip) {
                // Not storable: no-ChainLock mode, not an error (PLAN
                // §5.2 step 6). The taken store is read-only here — a
                // plain drop releases it (no flush owed).
                drop(store);
                eprintln!(
                    "live: clsig height {h} cannot be pinned (base {store_base}, tip {store_tip}); no-ChainLock mode"
                );
                return Ok(LiveLock {
                    height: None,
                    live: false,
                });
            }
            // Guard chain: h−8..h contiguous from the store (cl_probe's
            // window; here sourced from our own synced headers).
            let mut pairs = Vec::with_capacity(offset as usize + 1);
            for hh in h - offset..=h {
                let hdr = store
                    .read_header(hh)
                    .ok_or_else(|| LiveError::ChainLock(format!("no stored header at {hh}")))?;
                pairs.push((hh, hdr));
            }
            let mut guard_chain = HeaderChain::new();
            for (_, hdr) in &pairs {
                guard_chain
                    .connect(hdr)
                    .map_err(|e| LiveError::ChainLock(e.to_string()))?;
            }
            // P6-X25: the latest SML row's own header for the guard's
            // `quorums_at(h − 8)` (as in `Self::sml`). Read before the guard
            // takes the store; added to the pairs after the guard chain,
            // which it does not link to.
            let base_row = latest_row_header(&mut store, h - offset);
            // P4F-12: the guard's quorum-score SML fetches ride the side's
            // routing too (the `TcpMnListFetcher` the guard opens per
            // peer): direct default, or through the SOCKS5 proxy with a
            // proxy failure as a fetch error — never a direct fallback.
            let fetcher = TcpMnListFetcher::new(self.params.magic);
            let fetcher = match self.proxy {
                Proxy::Socks5(addr) => fetcher.with_proxy(addr),
                Proxy::None => fetcher,
            };
            let mut guard = ChainLockGuard::with_sync(
                self.net,
                store,
                guard_chain,
                SmlSync::with_fetcher(fetcher),
            )
            .map_err(|e| LiveError::ChainLock(e.to_string()))?;
            if let Some(base) = base_row {
                pairs.insert(0, base);
            }
            let src = SliceHeaders::new(&pairs);
            let verified = match guard.check(&clsig, &src, &eps).await {
                Ok(a) => {
                    eprintln!(
                        "live: chainlock accepted at {} (event {:?})",
                        a.height, a.event
                    );
                    true
                }
                Err(e) => {
                    eprintln!("live: chainlock verification failed: {e}");
                    false
                }
            };
            let live = verified && guard.is_live(tip);
            Ok(LiveLock {
                height: pinned_height(h, live),
                live,
            })
        })
    }

    /// BIP37-scan `[start ..= tip]` against the scan peers (PLAN §5.2
    /// step 7, P3-B4-7) — the sync side of `bin/scan_probe.rs`.
    ///
    /// P4-A6-2: one-shot convenience over [`Self::scan_batch`] — drives
    /// the streaming scan to completion in a single call (identical
    /// result shape to the pre-batching one: the whole range scanned,
    /// every event, every withheld payment).
    pub fn scan(&self, watch: &WatchSet, start: u64) -> Result<LiveScan, LiveError> {
        let batch = self.scan_batch(watch, start)?;
        let mut events = batch.events;
        let mut withheld = batch.withheld;
        let mut banned = batch.banned;
        let mut scanned = batch.scanned;
        if batch.done {
            return Ok(LiveScan {
                scanned,
                events,
                withheld,
                banned,
            });
        }
        let mut cursor = batch.scanned + 1;
        loop {
            let batch = self.scan_batch(watch, cursor)?;
            scanned = batch.scanned;
            events.extend(batch.events);
            withheld.extend(batch.withheld);
            banned.extend(batch.banned);
            if batch.done {
                break;
            }
            cursor = batch.scanned + 1;
        }
        Ok(LiveScan {
            scanned,
            events,
            withheld,
            banned,
        })
    }

    /// Phase 5, batched (P4-A6-2): deliver the scan of `[start ..= tip]`
    /// in height batches of at most [`SCAN_BATCH_BLOCKS`] fully-scanned
    /// blocks, so the caller (the SPV runtime) persists `scanned_height`
    /// per batch — an interrupted restore resumes at the next batch,
    /// not the start of the range.
    ///
    /// The first call (and any later call with a different resume point
    /// or a grown watch set) connects up to [`MAX_SCAN_PEERS`]
    /// [`TcpScanPeer`]s (NODE_BLOOM only) and builds the streaming
    /// [`Scanner`]; calls with the session's next start continue it.
    /// Each batch reports its highest fully-scanned height — the
    /// contiguous frontier, since heights complete out of order across
    /// peer partitions — the events produced since the previous batch,
    /// and any withheld payments (P3-H7, F20) whose height it covers.
    /// `done` marks the batch that finished the whole range (every
    /// scanner pass). An error tears the session down — its peers are
    /// dead, banned or stalled — and the caller resumes from its last
    /// persisted batch boundary.
    ///
    /// A `start` below the store's base (a wallet older than this
    /// machine's header cache, PLAN §4.3) is refused with
    /// [`LiveError::Scan`] and nothing is scanned (P6-X34): the caller
    /// asks for the older headers first ([`Self::set_cover_from`], then a
    /// header pass) and scans once [`Self::covers`] says so.
    /// Returns at once (a `done` batch with no events) when `start` is
    /// above the tip (nothing to scan; `scanned` stays the tip).
    pub fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<LiveScanBatch, LiveError> {
        SCAN_SESSION.with(|slot| {
            // A continuing batch resumes the live scanner; anything else
            // (first call, a different wallet's set, a different resume
            // point, or leftovers from another instance) tears the
            // session down and rebuilds from `start` — fresh peers and
            // partition, exactly as a fresh run. The one exception
            // (P6-F011, fable 011, the owner, 11-18 — step 1): a WIDER watch
            // that covers the session's set (the wallet's gap window only
            // grows within a pass) continues the running session — the new
            // elements are handed to it, not torn down for a rebuild.
            // P6-X157-f1: a session the header store's fork reached is not
            // continued either (see `forked_under`): its held-back txs and
            // its headers belong to the replaced blocks. The new session
            // starts at the same point (`start`, the frontier + 1), so every
            // block it dropped is fetched again from the new chain.
            let kept = slot
                .take()
                .filter(|sess| {
                    sess.store_dir == self.store_dir
                        && sess.endpoints == self.endpoints
                        && sess.next_start == start
                        && (sess.watch == *watch || Self::watch_covers(&sess.watch, watch))
                })
                .and_then(|mut sess| match Self::forked_under(&mut sess) {
                    Some(fork) => {
                        eprintln!(
                            "live scan: the headers followed a fork at {fork}, inside the scan's reach {}: \
                             the scan starts again from {start}",
                            sess.scanner.reach()
                        );
                        None
                    }
                    None => Some(sess),
                });
            match kept {
                Some(mut sess) => {
                    // P6-F011 (fable 011 — step 1): a grown (superset)
                    // watch continues the session: the new elements go
                    // out by `filteradd` to their share peers, and the
                    // scanner's growth rescan re-covers the range the
                    // running pass already requested under the
                    // pre-growth filter (P3-A4-5, `grow_pending`).
                    if *watch != sess.watch {
                        sess.scanner.extend_watch(watch).map_err(|e| match e {
                            ScanError::Cancelled => LiveError::Cancelled,
                            e => LiveError::Scan(e.to_string()),
                        })?;
                        sess.watch = watch.clone();
                    }
                    // P6-X107: a batch boundary — replace a peer that
                    // holds the scan up, or refill a short session.
                    self.switch_peers(&mut sess, true);
                    // Drive the open batch on; keep the session unless
                    // this batch ends the scan (or fails — its peers
                    // are dead, banned or stalled either way).
                    let outcome = self.drive_batch(&mut sess);
                    self.mark_slow_peers(&mut sess);
                    // P4F-14 (finding 024): every batch boundary persists
                    // the session's bans — a batch that errors (and
                    // tears the session down) keeps them in the address
                    // book.
                    drain_session_bans(
                        &sess.store_dir,
                        banned_endpoints(sess.scanner.bans(), &sess.peer_eps),
                        &mut sess.bans_persisted,
                    );
                    // P6-X157-f2: nor a session whose drive a fork ended
                    // (see `drive_batch`): the next batch starts a new one.
                    if matches!(&outcome, Ok(b) if !b.done)
                        && sess.forks.reached(sess.scanner.reach()).is_none()
                    {
                        slot.set(Some(sess));
                    }
                    outcome
                }
                None => {
                    let (batch, sess) = self.start_session(watch, start)?;
                    slot.set(sess);
                    Ok(batch)
                }
            }
        })
    }

    /// P6-F011 (fable 011): `outer` covers everything `inner` watches —
    /// every hash160 and outpoint the running session loaded is in the
    /// newer set. A wallet's gap window only grows within a pass, so a
    /// covering watch keeps every element the session's filters already
    /// hold (the new elements are a strict superset).
    fn watch_covers(inner: &WatchSet, outer: &WatchSet) -> bool {
        // P6-X64a: this check runs on every growth hand-over (every
        // batch that books a receive grows the watch) and the sets can
        // be large — membership goes through set copies instead of a
        // per-element `Vec::contains` walk (O(n²) → O(n)).
        let outer_h: std::collections::HashSet<&rl_primitives::hash::Hash160> =
            outer.hash160s.iter().collect();
        let outer_o: std::collections::HashSet<&rl_primitives::tx::OutPoint> =
            outer.outpoints.iter().collect();
        let outer_p: HashSet<&[u8]> = outer.pubkeys.iter().map(Vec::as_slice).collect();
        let outer_k: std::collections::HashSet<&rl_primitives::tx::OutPoint> =
            outer.keyed.iter().collect();
        inner.hash160s.iter().all(|h| outer_h.contains(h))
            && inner.outpoints.iter().all(|o| outer_o.contains(o))
            && inner.pubkeys.iter().all(|p| outer_p.contains(p.as_slice()))
            // P6-X168: an outpoint inner left out of its filters must be
            // left out of outer's too — its spend is caught by a pubkey
            // only while outer still pushes that pubkey (the clause above
            // keeps it). A watch that drops the pubkey keeps the
            // outpoint in its filters instead, so it never leaves this
            // check unbalanced.
            && inner.keyed.iter().all(|o| outer_k.contains(o))
    }

    /// P6-X157-f1: a fork the header store followed since the session's last
    /// boundary, at or below what its scanner has asked for: `Some(fork)`,
    /// and the session must not go on.
    ///
    /// The session scans the headers it copied at its start, so after a fork
    /// its blocks from the fork up are the replaced ones: the txs it holds
    /// back from them, and what is still in flight, would be booked as mined
    /// on blocks that are gone. A fork below its frontier already moves the
    /// caller's resume point (the session is rebuilt anyway); one between the
    /// frontier and the scanner's reach is caught here. A fork above the
    /// reach (a tip reorg far ahead of a long scan) keeps the session: none
    /// of the replaced blocks was asked for. It is kept in mind, and the
    /// session ends at the first boundary where its reach has passed it.
    /// P6-X157-f2: the drive in which the reach passes it checks again
    /// before its close, and then hands nothing (see [`Self::drive_batch`]).
    fn forked_under(sess: &mut ScanSession) -> Option<u64> {
        {
            let forks = FOLLOWED_FORKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (dir, fork) in forks.iter().skip(sess.forks.seen) {
                if *dir == sess.store_dir {
                    sess.forks.ahead = Some(sess.forks.ahead.map_or(*fork, |a| a.min(*fork)));
                }
            }
            sess.forks.seen = forks.len();
        }
        sess.forks.reached(sess.scanner.reach())
    }

    /// Drive the open batch to its boundary: step the scanner until the
    /// contiguous frontier covers [`SCAN_PERSIST_BLOCKS`] fully-scanned
    /// blocks or every pass is done, then close the batch. (P6-A2d: the
    /// persistence unit is 500 blocks, not the scanner's 2,000-block
    /// context — `scanned_height` is saved at every close, so a sync
    /// cut mid-batch loses at most the last < 500 fully-scanned
    /// blocks.)
    fn drive_batch(&self, sess: &mut ScanSession) -> Result<LiveScanBatch, LiveError> {
        let mut count = HeldCount::default();
        // P6-X157-f2: the frontier the drive starts at (the last batch's
        // `scanned`, or the session's start - 1).
        let from = sess.frontier;
        loop {
            // The sink borrows `sess.events` mutably, so it is scoped to
            // the step — the borrow ends with the block, before the
            // event-count cap below reads the session (P6-X64a).
            let done = {
                let mut sink = BatchSink {
                    events: &mut sess.events,
                };
                sess.scanner.step(&mut sink).map_err(|e| match e {
                    // P5-A0-3: the scanner's batch-boundary cancel keeps
                    // its type through the live layer (the session tears
                    // down; the caller resumes from its last persisted
                    // boundary — nothing half-written).
                    ScanError::Cancelled => LiveError::Cancelled,
                    e => LiveError::Scan(e.to_string()),
                })
            }?;
            // The frontier only moves forward: advance it across every
            // height that is now fully confirmed (out-of-order progress
            // does not matter — a hole below the frontier keeps it put).
            let progress = sess.scanner.progress();
            while progress.contains(&(sess.frontier + 1)) {
                sess.frontier += 1;
            }
            Self::note_stalls(sess);
            let blocks_done = if sess.frontier >= sess.batch_base {
                sess.frontier - sess.batch_base + 1
            } else {
                0
            };
            // P6-X64a (W1): also closes the batch by EVENT count — once
            // the main pass is done, the later passes deliver without
            // advancing the frontier, and without the cap the terminal
            // batch would collect them all (see
            // [`SCAN_BATCH_MAX_EVENTS`]).
            //
            // P6-A2d: close every `SCAN_PERSIST_BLOCKS` fully-scanned
            // blocks (the `scanned_height` persistence unit) — not only
            // at the scanner's 2,000-block context boundary. The
            // frontier may overshoot the mark when a burst of
            // out-of-order progress crosses it; the close reports the
            // frontier as-is (a persistence ahead of the mark is safe —
            // every block below it is fully scanned and booked).
            //
            // P6-X157-f1: the cap counts what the close can hand over (see
            // `HeldCount`); the later passes deliver at or below the
            // frontier (it is at the tip once the main pass is done), so for
            // them that is every event, as before.
            if done
                || blocks_done >= SCAN_PERSIST_BLOCKS
                || count.capped(&sess.events, sess.frontier)
            {
                // P6-X157-f2: a fork kept "ahead" at the boundary that the
                // reach passed in this drive (or one followed meanwhile, at
                // or below the reach): the peers may have served the
                // replaced blocks, and the close would hand their txs (all
                // of them, when the held-back ones fill the batch) or report
                // a frontier above the fork (after a burst). The session
                // ends here and hands nothing from this drive: the next
                // batch starts a new session at `from + 1` over the new
                // chain, which delivers every height from there again (what
                // the session's later passes did below `from` is rl-core's
                // growth floor, as after a peer error).
                if let Some(fork) = Self::forked_under(sess) {
                    eprintln!(
                        "live scan: the headers followed a fork at {fork}, inside the scan's reach {}: \
                         this batch is dropped and the scan starts again from {}",
                        sess.scanner.reach(),
                        from + 1
                    );
                    return Ok(LiveScanBatch {
                        scanned: from,
                        events: Vec::new(),
                        withheld: Vec::new(),
                        banned: Vec::new(),
                        done: false,
                    });
                }
                return Ok(self.close_batch(sess, done));
            }
            // P6-X107: a peer that says nothing lets no batch complete, so
            // no boundary comes by.
            if sess.scanner.has_silent() {
                self.switch_peers(sess, false);
                // A switch drops events: count afresh.
                count = HeldCount::default();
            }
        }
    }

    /// P6-X167: after a scanner step, the session's stall limit (see
    /// [`StallBackoff`]) takes the step's stall retirements and the frontier,
    /// and the running scanner gets it. One line when it grows.
    fn note_stalls(sess: &mut ScanSession) {
        let stall = &mut sess.switch.stall;
        stall.passed(sess.frontier);
        for height in sess.scanner.take_stalls() {
            if stall.stalled(height) {
                eprintln!(
                    "live scan: heavy blocks near height {}: stall limit now {} s",
                    stall.at, stall.secs
                );
            }
        }
        if sess.scanner.stall_secs() != stall.secs {
            sess.scanner.set_stall_secs(stall.secs);
        }
    }

    /// P6-X107: replace the peers that hold a running scan up and that the
    /// scanner cannot retire ([`Scanner::held_peers`]: the floor of
    /// [`MIN_SCAN_PEERS`]), or refill a session with fewer than
    /// [`MAX_SCAN_PEERS`]. One that only serves slowly
    /// ([`Scanner::trailing_peers`]) makes place for a faster one from the
    /// bench, while there is one; after that the scanner's own rules hold.
    /// Dial first, switch after: the running session goes on untouched
    /// unless the dial found a full replacement. At most one attempt per
    /// [`SWITCH_GAP_SECS`].
    ///
    /// The new scanner starts behind the contiguous frontier, over the same
    /// headers and partition key, with the watch the session has. Nothing
    /// above the frontier is kept from the old one, so every height there is
    /// scanned again. What its later passes would still have done at or
    /// below the frontier (the minted-outpoint pass, a growth rescan) is
    /// rl-core's growth floor, exactly as after a pass cut by a peer error
    /// or a pause: the floor is on disk before a batch is booked, and the
    /// re-check runs from it. The defence pass is not cut: no switch runs
    /// with less than [`crate::scan::scanner::DEFENSE_WINDOW`] blocks to go.
    fn switch_peers(&self, sess: &mut ScanSession, boundary: bool) {
        let Some(plan) = sess.switch.plan.clone() else {
            return;
        };
        let now = sess.scanner.now();
        if sess
            .switch
            .last_try
            .is_some_and(|t| now.saturating_sub(t) < SWITCH_GAP_SECS)
            || !sess.scanner.in_main_pass()
            || sess.frontier + crate::scan::scanner::DEFENSE_WINDOW > sess.scanner.tip()
        {
            return;
        }
        let held = sess.scanner.held_peers();
        let live = sess.scanner.live_peers();
        let replace = held.iter().any(|h| boundary || h.silent);
        let silent = held.iter().any(|h| h.silent);
        let trailing = match boundary && !silent {
            true => Self::outdone_peers(sess),
            false => Vec::new(),
        };
        let refill = boundary
            && live.len() < sess.switch.refill_below.unwrap_or(MAX_SCAN_PEERS)
            && now.saturating_sub(plan.started) >= SWITCH_GAP_SECS;
        let control = sess.scanner.control();
        let any = replace || refill || !trailing.is_empty();
        if !any || control.stopped() || control.paused() {
            return;
        }
        sess.switch.last_try = Some(now);
        // The peers of this session that are not worth dialing again: held,
        // retired, banned or dead.
        let good: BTreeSet<usize> = live
            .iter()
            .copied()
            .filter(|i| !held.iter().any(|h| h.peer == *i))
            .collect();
        let avoid: BTreeSet<String> = sess
            .peer_eps
            .iter()
            .enumerate()
            .filter(|(i, _)| !good.contains(i))
            .map(|(_, ep)| ep.to_string())
            .collect();
        let next = sess.frontier + 1;
        let from_bench = !trailing.is_empty();
        let (dialed, out, least) = if from_bench {
            let dialed = self.dial_bench(sess, &plan, &trailing, &control);
            let (dialed, out) = dialed.unzip();
            (dialed, out.unwrap_or_default(), live.len())
        } else {
            let running = Running {
                eps: &sess.peer_eps,
                avoid: &avoid,
                back: &sess.switch.back,
                refill: (!replace).then_some(live.len()),
            };
            let dialed = self.dial_scan_peers(&plan, next, Some(&running), &control);
            let least = match replace {
                true => MIN_SCAN_PEERS,
                false => live.len() + 1,
            };
            (dialed, held.iter().map(|h| h.peer).collect(), least)
        };
        // What the peers sent meanwhile is still in the inbox.
        let took = sess.scanner.now().saturating_sub(now);
        sess.scanner.not_polled(took);
        let n = dialed.as_ref().map_or(0, |d| d.eps.len());
        let Some(mut dialed) = dialed.filter(|_| n >= least) else {
            eprintln!(
                "live scan: no better peers found ({n} up), {} stay",
                live.len()
            );
            if !(replace || from_bench) {
                sess.switch.refill_below = Some(live.len());
            }
            // Who was tried from the bench is not on it any more.
            let reserve = fastest(&sess.switch.bench);
            sess.scanner.set_reserve(reserve);
            return;
        };
        let eps = dialed.eps.clone();
        let mut bench = std::mem::take(&mut dialed.bench);
        let scanner = match plan.scanner(dialed, &sess.watch, next, control) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("live scan: changing peers: {e}; the old ones stay");
                return;
            }
        };
        eprintln!(
            "live scan: peers changed at height {} ({} held up the scan, {} were live, {n} are)",
            sess.frontier,
            out.len(),
            live.len()
        );
        // The old scanner's last word: its bans, its slow peers, and the
        // withheld entries of the open batch.
        drain_session_bans(
            &sess.store_dir,
            banned_endpoints(sess.scanner.bans(), &sess.peer_eps),
            &mut sess.bans_persisted,
        );
        self.mark_slow_peers(sess);
        for i in out {
            let far = !from_bench || sess.scanner.far_slower(i);
            self.put_back(sess, i, far);
        }
        let open: Vec<(Hash256, u64)> = sess
            .scanner
            .withheld()
            .iter()
            .filter(|w| !sess.handed.contains(w) && w.1 <= sess.frontier)
            .copied()
            .collect();
        sess.switch.withheld.extend(open);
        if !from_bench {
            sess.switch.refill_below = Some(n);
            bench.retain(|(ep, _)| !sess.switch.back.contains(&ep.to_string()));
            sess.switch.bench = bench;
        }
        sess.scanner = scanner;
        sess.scanner.set_reserve(fastest(&sess.switch.bench));
        // P6-X167: the new peers start at the same blocks: they get the limit
        // the old ones grew to.
        sess.scanner.set_stall_secs(sess.switch.stall.secs);
        sess.peer_eps = eps;
        // P6-X157-f1: the new scanner delivers every height above the
        // frontier again, so a tx the old one delivered there (held back by
        // the last close, or still in the open batch) would be handed twice.
        // Its own delivery replaces it, as after a session torn down there.
        let frontier = sess.frontier;
        sess.events
            .retain(|ev| !matches!(ev, ScanEvent::Tx { height, .. } if *height > frontier));
    }

    /// P6-X107 5b: the trailing peers of `sess` (the slowest first, with what
    /// they serve) that the fastest one on the bench outdoes.
    fn outdone_peers(sess: &ScanSession) -> Vec<(usize, u64)> {
        let reserve = fastest(&sess.switch.bench);
        let mut trailing = sess.scanner.trailing_peers();
        trailing.retain(|(_, rate)| outdone(*rate, reserve));
        trailing
    }

    /// P6-X107 5b: a session like this one, but with a peer from the bench
    /// in the place of each of `trailing` that it outdoes (in its slot: the
    /// others keep theirs, and so their shares). The bench goes first: nobody
    /// else is dialed when none of it answers. `None` then, or when somebody
    /// else of the session cannot be dialed again. Who was replaced comes
    /// with it.
    ///
    /// Nothing cuts a connect short, and it can wait for a minute. So nobody
    /// is connected who did not answer a handshake just before
    /// ([`Self::greet`]), as long as that took is left of
    /// [`RUNNING_DIAL_TIME`], and the scan is neither stopped nor paused.
    fn dial_bench(
        &self,
        sess: &mut ScanSession,
        plan: &SwitchPlan,
        trailing: &[(usize, u64)],
        control: &ScanControl,
    ) -> Option<(DialedPeers, Vec<usize>)> {
        use crate::scan::speed::LEAST_TIME;
        let until = Instant::now() + RUNNING_DIAL_TIME;
        let cut = || control.stopped() || control.paused();
        let fits = |took: Duration| Instant::now() + took < until && !cut();
        let bench = &mut sess.switch.bench;
        // Banned, or found dead, since it was measured.
        if let Ok(book) = SqliteAddressStore::open(&self.store_dir.join("chain.sqlite")) {
            let book = PeerManager::new(book);
            bench.retain(|(ep, _)| !book.is_banned(ep, now_unix()));
        }
        bench.retain(|(ep, _)| !self.dialable(std::slice::from_ref(ep), 0).is_empty());
        // Who is to have each slot, and how long its handshake took.
        let mut slots: BTreeMap<usize, (Endpoint, Duration)> = BTreeMap::new();
        for (i, rate) in trailing {
            while !slots.contains_key(i) && outdone(*rate, fastest(bench)) && fits(LEAST_TIME) {
                let (ep, _) = bench.remove(0);
                match self.greet(std::slice::from_ref(&ep), until, control)[..] {
                    [Some(took)] => {
                        slots.insert(*i, (ep, took));
                    }
                    _ if cut() => {}
                    _ => self.record_dial(&ep, false),
                }
            }
        }
        if slots.is_empty() {
            return None;
        }
        let out: Vec<usize> = slots.keys().copied().collect();
        let live = sess.scanner.live_peers();
        let stay: Vec<usize> = live.iter().copied().filter(|i| !out.contains(i)).collect();
        let eps = stay.iter().map(|i| sess.peer_eps.get(*i).cloned());
        let eps: Vec<Endpoint> = eps.collect::<Option<_>>()?;
        let answers = self.greet(&eps, until, control);
        for ((i, ep), took) in stay.into_iter().zip(eps).zip(answers) {
            slots.insert(i, (ep, took?));
        }
        let mut dialed = DialedPeers::new(Vec::new());
        for (n, (ep, took)) in slots.values().enumerate() {
            if dialed.eps.len() < n || !fits(*took) {
                return None;
            }
            self.connect_scan_peer(&mut dialed, ep, plan);
        }
        (dialed.eps.len() == live.len()).then_some((dialed, out))
    }

    /// P6-X107-f1: how long each of `eps` takes to answer a handshake (all
    /// are asked at once). `None`: it did not within the time of a running
    /// speed check, or before `until`, or a stop or a pause came first.
    fn greet(
        &self,
        eps: &[Endpoint],
        until: Instant,
        control: &ScanControl,
    ) -> Vec<Option<Duration>> {
        use crate::scan::speed;
        #[cfg(test)]
        if let Some(took) = SCRIPTED_DIALS.with_borrow_mut(|d| {
            let d = d.as_mut()?;
            for ep in eps {
                d.note(format!("hello {}", ep.host));
            }
            let real = eps.iter().any(|ep| d.real.as_ref() == Some(ep));
            (!real).then(|| eps.iter().map(|ep| (d.hello)(ep)).collect())
        }) {
            return took;
        }
        let left = until.saturating_duration_since(Instant::now());
        let told = self.rt.block_on(speed::greet(
            self.params.magic,
            self.proxy,
            eps,
            left.min(speed::RUNNING_TIME),
            || control.stopped() || control.paused(),
        ));
        eps.iter()
            .zip(told)
            .map(|(ep, told)| {
                told.inspect_err(|e| eprintln!("live scan: peer {ep}: {e}"))
                    .ok()
            })
            .collect()
    }

    /// P6-X107: the peers the session's scanner retired as slow.
    fn mark_slow_peers(&self, sess: &mut ScanSession) {
        for (i, far) in sess.scanner.slow_retired() {
            self.put_back(sess, i, far);
        }
    }

    /// P6-X107: the session's peer `i` serves slowly: the rest of the scan
    /// does without it if it can, and so do the next ones when it is far
    /// slower than the others.
    fn put_back(&self, sess: &mut ScanSession, i: usize, far: bool) {
        let Some(ep) = sess.peer_eps.get(i) else {
            return;
        };
        sess.switch.back.insert(ep.to_string());
        if far && sess.switch.marked.insert(ep.to_string()) {
            eprintln!("live scan: peer {ep} is slow");
            let mut slow = self.slow_peers();
            slow.mark(ep, now_unix() as u64);
            slow.save(&self.store_dir);
        }
    }

    /// P6-X107: the endpoints found slow (read from disk once).
    fn slow_peers(&self) -> std::sync::MutexGuard<'_, SlowPeers> {
        self.slow_peers
            .get_or_init(|| Mutex::new(SlowPeers::load(&self.store_dir)))
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// P6-X107: the endpoints a scan may dial now, without the ones in
    /// `avoid`. More of them than the session needs, so a dead one costs a
    /// place in the list, not a scan peer; the measured ones stay first
    /// ([`scan_dial_list`]).
    fn scan_candidates(
        &self,
        key: &policy::PartitionKey,
        avoid: &BTreeSet<String>,
    ) -> ScanCandidates {
        let cfg = ManagerConfig {
            outbound_slots: OUTBOUND_PEERS * DIALS_PER_MISSING_PEER,
            ..ManagerConfig::default()
        };
        let mut rng: StdRng = rand::make_rng();
        let pool = pick_slots(&self.candidate_slots(), &cfg, &mut rng);
        let measured = self
            .last_handshake_ms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // P6-A2r: the scan dial's floor is [`MIN_SCAN_PEERS`] — the
        // dial-failure memory skips an endpoint that failed in this
        // process (its 15 s `HANDSHAKE_WAIT` included) unless the round
        // would be left below that floor (counted without `avoid`).
        let mut list = scan_dial_list(key, &pool, &measured);
        list.retain(|ep| !avoid.contains(&ep.to_string()));
        let eps = self.dialable(&list, MIN_SCAN_PEERS);
        let (ok, slow) = self.slow_peers().split(eps, now_unix() as u64);
        let (measured, rest) = ok
            .into_iter()
            .partition(|ep| measured.iter().any(|(m, _)| m == ep));
        ScanCandidates {
            measured,
            rest,
            slow,
            quick: Vec::new(),
        }
    }

    /// P6-X107: dial the peers of a scan from height `from`, up to
    /// [`MAX_SCAN_PEERS`]. The measured ones first, one after the other; the
    /// missing ones from the rest — through a handshake pass over all of
    /// them at once when there are many, so dead ones are not dialed one by
    /// one. Every peer scans every height, so one found slow only fills up
    /// to [`MIN_SCAN_PEERS`].
    ///
    /// A long scan, and any running one (its measurements are old), checks
    /// first how fast the candidates serve ([`Self::check_speed`]). `None`
    /// for a running one: nobody else to dial, or nobody better.
    fn dial_scan_peers(
        &self,
        plan: &SwitchPlan,
        from: u64,
        running: Option<&Running<'_>>,
        control: &ScanControl,
    ) -> Option<DialedPeers> {
        let left = plan
            .headers
            .tip()
            .map_or(0, |tip| (tip + 1).saturating_sub(from));
        let none = BTreeSet::new();
        let mut c = self.scan_candidates(&plan.key, running.map_or(&none, |r| r.avoid));
        if let Some(r) = running
            && c.all().all(|ep| r.eps.contains(ep))
        {
            return None;
        }
        // A scan of one batch is over before anyone reads it.
        let _shown = (left > SCAN_PERSIST_BLOCKS).then(PeerSearch::start);
        let until = Instant::now() + RUNNING_DIAL_TIME;
        if running.is_some() || left > SPEED_CHECK_OVER {
            let told = self.check_speed(&mut c, plan, from, running, control);
            let found = c.measured.len() + c.slow.len();
            if running.is_some_and(|r| !told || found < r.refill.map_or(MIN_SCAN_PEERS, |n| n + 1))
            {
                return None;
            }
        }
        let mut dialed = DialedPeers::new(std::mem::take(&mut c.quick));
        let mut connect = |eps: &[Endpoint], most: usize| {
            for ep in eps {
                let late = running.is_some() && Instant::now() >= until;
                if dialed.eps.len() >= most || late || control.stopped() {
                    break;
                }
                self.connect_scan_peer(&mut dialed, ep, plan);
            }
            dialed.eps.len()
        };
        let missing = MAX_SCAN_PEERS - connect(&c.measured, MAX_SCAN_PEERS);
        if missing > 0 && c.rest.len() > MAX_SCAN_PEERS {
            c.rest = self.handshake_scan_peers(&c.rest, missing);
        }
        connect(&c.rest, MAX_SCAN_PEERS);
        connect(&c.slow, MIN_SCAN_PEERS);
        Some(dialed)
    }

    /// P6-X107: order the candidates of a scan from `from` by how fast they
    /// serve its first blocks; `false` when nobody served anything (the
    /// order stays, the dead ones are out).
    ///
    /// Up to [`SPEED_CHECK_PEERS`] are asked at once; when fewer than two of
    /// them are quick, as many again. The quick ones become the measured
    /// ones; everyone else is one of `c.slow`, best first. Who is slow in
    /// the group is marked, and a quick one loses its mark — but not the
    /// peers of a running session, which are busy. A refill takes only
    /// peers at least half as fast as the second-fastest of the session.
    fn check_speed(
        &self,
        c: &mut ScanCandidates,
        plan: &SwitchPlan,
        from: u64,
        running: Option<&Running<'_>>,
        control: &ScanControl,
    ) -> bool {
        use crate::scan::speed;
        let hashes: Vec<Hash256> = (from..from + speed::SPEED_BLOCKS)
            .filter_map(|h| plan.index.hash_at(h))
            .collect();
        let of_session = |ep: &Endpoint| running.is_some_and(|r| r.eps.contains(ep));
        let time = match running {
            Some(_) => speed::RUNNING_TIME,
            None => speed::START_TIME,
        };
        let mut ahead: Vec<Endpoint> = c.all().cloned().collect();
        ahead.sort_by_key(|ep| !of_session(ep));
        let mut probes = Vec::new();
        let mut ranked = speed::Ranked::default();
        for batch in ahead.chunks(SPEED_CHECK_PEERS).take(2) {
            if ranked.quick().len() >= 2 || control.stopped() {
                break;
            }
            let shown = self.probe_speed(batch, &hashes, time);
            for (ep, p) in batch.iter().zip(&shown) {
                eprintln!("live scan: speed check {ep}: {p}");
            }
            probes.extend(batch.iter().cloned().zip(shown));
            ranked = speed::Ranked::new(&probes);
        }
        for (ep, _) in &ranked.dead {
            self.record_dial(ep, false);
        }
        let dead = |ep: &Endpoint| ranked.dead.iter().any(|(e, _)| e == ep);
        if ranked.quick().is_empty() {
            for list in [&mut c.measured, &mut c.rest, &mut c.slow] {
                list.retain(|ep| !dead(ep));
            }
            return false;
        }
        let now = now_unix() as u64;
        {
            let mut slow = self.slow_peers();
            let before = slow.until.clone();
            ranked.quick().iter().for_each(|(ep, _)| slow.clear(ep));
            for ep in ranked.slow.iter().filter(|ep| !of_session(ep)) {
                slow.mark(ep, now);
            }
            if slow.until != before {
                slow.save(&self.store_dir);
            }
        }
        // Whoever served slowly in this scan is not quick.
        let back = |ep: &Endpoint| running.is_some_and(|r| r.back.contains(&ep.to_string()));
        let quick: Vec<(Endpoint, u64)> = ranked
            .quick()
            .iter()
            .filter(|(ep, _)| !back(ep))
            .cloned()
            .collect();
        // The second-fastest of the session, for a refill.
        let floor = match running.and_then(|r| r.refill) {
            Some(_) => {
                let mut own = quick.iter().filter(|(ep, _)| of_session(ep));
                own.nth(1).map_or(u64::MAX, |(_, rate)| rate / 2)
            }
            None => 0,
        };
        let shown = |ep: &Endpoint| probes.iter().any(|(e, _)| e == ep);
        let mut others: Vec<Endpoint> = ranked
            .fast
            .iter()
            .filter(|of| !quick.contains(of))
            .map(|(ep, _)| ep.clone())
            .chain(ranked.slow.iter().cloned())
            .collect();
        others.extend(c.all().filter(|ep| !shown(ep)).cloned());
        others.extend(ranked.unknown.iter().cloned());
        others.sort_by_key(back);
        if floor > 0 {
            others.clear();
        }
        *c = ScanCandidates {
            measured: quick
                .iter()
                .filter(|(_, rate)| *rate >= floor)
                .map(|(ep, _)| ep.clone())
                .collect(),
            rest: Vec::new(),
            slow: others,
            quick,
        };
        true
    }

    /// P6-X107: what `eps` show in a speed check, in their order.
    fn probe_speed(
        &self,
        eps: &[Endpoint],
        hashes: &[Hash256],
        time: Duration,
    ) -> Vec<crate::scan::speed::Probe> {
        #[cfg(test)]
        if let Some(shown) = SCRIPTED_DIALS.with_borrow_mut(|d| {
            d.as_mut().map(|d| {
                d.note(format!("speed check of {}", eps.len()));
                eps.iter().map(|ep| (d.speed)(ep)).collect()
            })
        }) {
            return shown;
        }
        self.rt.block_on(crate::scan::speed::probe(
            self.params.magic,
            self.proxy,
            eps,
            hashes,
            time,
        ))
    }

    /// P6-X107: the first `want` of `eps` that answer a handshake, fastest
    /// first.
    fn handshake_scan_peers(&self, eps: &[Endpoint], want: usize) -> Vec<Endpoint> {
        #[cfg(test)]
        if let Some(up) = SCRIPTED_DIALS.with_borrow_mut(|d| {
            d.as_mut().map(|d| {
                d.note(format!("pass of {}", eps.len()));
                d.up.clone()
            })
        }) {
            return up
                .into_iter()
                .filter(|ep| eps.contains(ep))
                .take(want)
                .collect();
        }
        let mut results = self.rt.block_on(handshake_fill(
            &self.params,
            eps,
            self.proxy,
            want,
            MAX_SCAN_PEERS,
            0,
        ));
        self.fold_refill(&results);
        results.sort_by_key(|(_, _, ms)| *ms);
        results
            .into_iter()
            .filter(|(_, h, _)| h.is_some())
            .map(|(ep, _, _)| ep)
            .collect()
    }

    /// P6-X107: connect `ep` as `dialed`'s next peer.
    fn connect_scan_peer(&self, dialed: &mut DialedPeers, ep: &Endpoint, plan: &SwitchPlan) {
        dialed.bench.retain(|(on, _)| on != ep);
        match self.open_scan_peer(ep, plan, dialed) {
            Ok(peer) => {
                eprintln!("live scan: peer up {ep}");
                dialed.peers.push(peer);
                dialed.eps.push(ep.clone());
                self.record_dial(ep, true);
            }
            // P6-A2r: report the scan dial's failure to the memory —
            // the next scan round (and every other dial round) skips
            // the endpoint for [`DIAL_FAIL_SKIP_SECS`].
            Err(e) => {
                eprintln!("live scan: peer {ep}: {e}");
                self.record_dial(ep, false);
            }
        }
    }

    fn open_scan_peer(
        &self,
        ep: &Endpoint,
        plan: &SwitchPlan,
        dialed: &DialedPeers,
    ) -> Result<Box<dyn ScanPeer>, PeerError> {
        #[cfg(test)]
        if let Some(peer) = SCRIPTED_DIALS.with_borrow_mut(|d| {
            let d = d.as_mut()?;
            d.note(ep.host.clone());
            (d.real.as_ref() != Some(ep)).then(|| (d.dial)(ep))
        }) {
            return peer.ok_or_else(|| PeerError::Failed("scripted: dead".into()));
        }
        TcpScanPeer::connect_proxied_inbound(
            self.params.magic,
            ep.clone(),
            plan.index.clone(),
            self.proxy,
            dialed.inbound.clone(),
            dialed.eps.len(),
        )
        .map(|p| Box::new(p) as Box<dyn ScanPeer>)
    }

    /// Close the open batch: hand out the withheld entries it covers,
    /// take its events, and — on the final batch — persist the session's
    /// bans to the address book (P3-H7, F22, the same persistence the
    /// one-shot scan did at its end).
    fn close_batch(&self, sess: &mut ScanSession, done: bool) -> LiveScanBatch {
        // A withheld entry lands in the scanner's list before its
        // height's Progress, so every entry at or below the frontier is
        // already present; a higher entry (its height still processing)
        // waits for the next batch — and no cap is needed for it: the
        // resume point (frontier + 1) is already at or below it.
        let withheld: Vec<(Hash256, u64)> = sess
            .scanner
            .withheld()
            .iter()
            .filter(|w| !sess.handed.contains(w) && w.1 <= sess.frontier)
            .copied()
            .chain(std::mem::take(&mut sess.switch.withheld))
            .collect();
        for w in &withheld {
            sess.handed.insert(*w);
        }
        // P6-X157: the batch hands its txs over in block order, up to the
        // frontier (see `delivery_order`). The rest stay for the next batch.
        // P6-X157-f1: a batch closed by the event cap holds them back too (a
        // spend there may still owe its coin); only the last batch, and one
        // whose held-back txs alone reach the cap, hand everything.
        let all = done || held_back(&sess.events, sess.frontier) >= SCAN_BATCH_MAX_EVENTS;
        let events = delivery_order(&mut sess.events, sess.frontier, all);
        // P4F-14 (finding 024): bans persist at EVERY batch boundary,
        // not just the final one — a session that errors mid-scan keeps
        // them in the address book (`ScanSession::drop` is the last line
        // of defence). Deduped by `bans_persisted`. The reported `banned`
        // list stays final-batch-only, as before (rl-core's contract).
        drain_session_bans(
            &sess.store_dir,
            banned_endpoints(sess.scanner.bans(), &sess.peer_eps),
            &mut sess.bans_persisted,
        );
        let banned = if done {
            banned_endpoints(sess.scanner.bans(), &sess.peer_eps)
        } else {
            Vec::new()
        };
        // Both cursors advance together: the next batch starts where this
        // one ended, so each open batch spans its own
        // [`SCAN_BATCH_BLOCKS`] blocks (P4-A6-F1) — advancing only
        // `next_start` left `batch_base` at the first batch's base, and
        // every later `drive_batch` saw `blocks_done >= SCAN_BATCH_BLOCKS`
        // at entry and returned after a single step (5,001 batches over
        // 5,000 blocks instead of 3).
        sess.next_start = sess.frontier + 1;
        sess.batch_base = sess.frontier + 1;
        LiveScanBatch {
            scanned: sess.frontier,
            events,
            withheld,
            banned,
            done,
        }
    }

    /// P6-X34: the scan's own check of its start against the store's
    /// base. A start below the base is an error, never raised to the base.
    fn refuse_below_base(start: u64, base: u64) -> Result<(), LiveError> {
        if start < base {
            return Err(LiveError::Scan(format!(
                "scan start {start} is below the stored headers (base {base}): \
                 history below {base} is not scanned yet"
            )));
        }
        Ok(())
    }

    /// Build a fresh session for `[start ..= tip]` (or an empty final
    /// batch when there is nothing to scan) and drive its first batch.
    /// Returns the batch plus the session to keep when the scan is not
    /// done (`None` on a done first batch — nothing to resume).
    fn start_session(
        &self,
        watch: &WatchSet,
        start: u64,
    ) -> Result<(LiveScanBatch, Option<ScanSession>), LiveError> {
        // P6-F017b: build the session's per-scanner control from the
        // tokens rl-core published for this scan window (the driver's
        // shutdown flag and scan-pause token — the hand-over point). The
        // scanner reads ONLY this control, so a cancel pressed mid-scan
        // is still observed (the control holds clones of the same
        // atomics) while no other scanner in the process can be affected.
        let control: ScanControl = crate::scan::scanner::published_control();
        // P5-A0-3: a stop requested before the scan even starts
        // (pressed during an earlier phase) is honoured before dialing a
        // peer — no handshake round is spent on a restore that is being
        // cancelled.
        if control.stopped() {
            return Err(LiveError::Cancelled);
        }
        // P6-X157-f1: the session watches the forks followed from here on —
        // read before its headers are copied, so a fork in between is one it
        // sees.
        let forks = ForkWatch::now();
        // P4F-15 (finding 031): the session's store comes from the
        // round's shared pool — a long-lived owner (the session lives
        // across batches), so a taken handle: zero re-reads when the
        // pool is warm, one fresh open otherwise.
        let store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .take_store()
            .map_err(|e| LiveError::Store(e.to_string()))?;
        let tip = match store.dat.tip_height() {
            Some(t) => t,
            None => {
                return Err(LiveError::Scan(
                    "store has no headers (run the header phase first)".into(),
                ));
            }
        };
        if start > tip {
            return Ok((
                LiveScanBatch {
                    scanned: tip,
                    events: Vec::new(),
                    withheld: Vec::new(),
                    banned: Vec::new(),
                    done: true,
                },
                None,
            ));
        }
        let base = store.dat.base_height();
        // P6-X34: a start below the store's base is REFUSED, never raised
        // to the base. The old clamp scanned `[base ..= tip]`, reported
        // the scan done at the tip, and every payment below the base was
        // lost for good (the resume point had passed it); its warning
        // event reached no screen. The caller's coverage gate (rl-core)
        // asks for the headers first — the header pass extends the store
        // down — and shows the range as not scanned until then; this
        // refusal is the backstop for any caller without that gate.
        if let Err(e) = Self::refuse_below_base(start, base) {
            eprintln!("live scan: {e}; the older headers are fetched first");
            return Err(e);
        }
        let (from, events) = (start, Vec::<ScanEvent>::new());
        let provider = StoreHeaders {
            store: Rc::new(store),
        };
        // rand 0.10: `StdRng::from_entropy` is gone; `make_rng` seeds an
        // `StdRng` from the OS (infallible for practical purposes).
        let mut rng: StdRng = rand::make_rng();
        // P4-A2-3 (Fable F24): the wallet's partition key — read from the
        // wallet DB settings (`bloom_partition_key`), generated + persisted
        // on first use; a fresh run-local key when no wallet DB exists in
        // this directory (probe/regtest dirs).
        let partition_key = Self::partition_key(&self.store_dir, &mut rng);
        // P4F-15 (finding 030): ONE height index for the whole session —
        // built once over `from..=tip` (one decode pass), cloned by
        // every peer (before, each peer decoded the entire range into
        // its own BTreeMap). A build failure connects no peer, and the
        // `MIN_SCAN_PEERS` check below produces the usual error.
        let clock: Rc<dyn Fn() -> u64> = Rc::new(now_unix_ms);
        #[cfg(test)]
        let clock = SCRIPTED_DIALS
            .with_borrow(|d| d.as_ref().map(|d| Arc::clone(&d.clock_ms)))
            .map_or(clock, |ms| Rc::new(move || ms.load(Ordering::Relaxed)));
        let plan = match crate::scan::tcp::HeightIndex::build(&provider, from) {
            Ok(index) => Some(SwitchPlan {
                headers: provider,
                index,
                key: partition_key,
                started: (clock() / 1000) as u32,
                clock,
            }),
            Err(e) => {
                eprintln!("live scan: height index: {e}");
                None
            }
        };
        // The connected endpoints in peer-slot order — the scanner sees
        // its peers positionally, so slot i's ban belongs to endpoint i
        // (P3-H7, F22). P4-A2-1: the ordered list (handshaken first, §5.3
        // caps), not the raw endpoint order. P5-FX-016g (P4-G-F4 parity):
        // within that list, the peers the last handshake round measured
        // dial fastest-first — the probe's "fastest peers scan" rule —
        // and the P4F-14 (finding 022) canonical rank stays the tie-break
        // and the fallback tier for peers without a sample.
        let dialed = plan
            .as_ref()
            .and_then(|plan| self.dial_scan_peers(plan, from, None, &control));
        if control.stopped() {
            return Err(LiveError::Cancelled);
        }
        let (plan, mut dialed) = match (plan, dialed) {
            (Some(plan), Some(dialed)) if dialed.eps.len() >= MIN_SCAN_PEERS => (plan, dialed),
            (_, dialed) => {
                let n = dialed.map_or(0, |d| d.eps.len());
                return Err(LiveError::Scan(format!(
                    "need at least {MIN_SCAN_PEERS} scan peers (NODE_BLOOM), connected {n}",
                )));
            }
        };
        let peer_eps = dialed.eps.clone();
        let bench = std::mem::take(&mut dialed.bench);
        let mut scanner = plan.scanner(dialed, watch, from, control)?;
        scanner.set_reserve(fastest(&bench));
        let mut sess = ScanSession {
            store_dir: self.store_dir.clone(),
            endpoints: self.endpoints.clone(),
            next_start: from,
            watch: watch.clone(),
            batch_base: from,
            // `from == 0` (a base-0 start, regtest) opens the frontier at
            // 0: height 0 is pre-counted as done before it is scanned —
            // see the `frontier` field's doc (P4-A6-F1).
            frontier: from.saturating_sub(1),
            events,
            handed: HashSet::new(),
            peer_eps,
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState {
                plan: Some(plan),
                bench,
                ..SwitchState::default()
            },
            forks,
        };
        // Drive the first batch before handing the session back: a
        // finished (or failed, `?` above) first batch leaves none
        // behind.
        let outcome = self.drive_batch(&mut sess);
        self.mark_slow_peers(&mut sess);
        let batch = match outcome {
            Ok(b) => b,
            Err(e) => {
                // P4F-14 (finding 024): a first-batch failure kills the
                // session — persist its bans before dying (the Drop
                // would too, but drain here so the error path never
                // relies on it).
                drain_session_bans(
                    &sess.store_dir,
                    banned_endpoints(sess.scanner.bans(), &sess.peer_eps),
                    &mut sess.bans_persisted,
                );
                return Err(e);
            }
        };
        // P6-X157-f2: a first drive a fork ended leaves no session either.
        let keep = !batch.done && sess.forks.reached(sess.scanner.reach()).is_none();
        Ok((batch, keep.then_some(sess)))
    }

    /// P4F-15 (finding 031): the mempool phase's shared header index
    /// (built once per tip change, extended when the tip grows, rebuilt
    /// when the base or the stored tip's hash moves — a fork follow).
    /// Errors like the per-round read used to: a store without headers
    /// is the "run the header phase first" error, a gap inside
    /// `base..=tip` a missing-header error.
    fn mempool_index(&self, store: &mut Store) -> Result<Arc<MempoolCache>, LiveError> {
        let tip = match store.dat.tip_height() {
            Some(t) => t,
            None => {
                return Err(LiveError::Mempool(
                    "store has no headers (run the header phase first)".into(),
                ));
            }
        };
        let base = store.dat.base_height();
        let tip_hash = store
            .read_header(tip)
            .ok_or_else(|| LiveError::Mempool(format!("header at {tip} missing from the store")))?
            .hash();
        let mut guard = self.mempool_index.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = guard.as_ref()
            && c.tip == tip
            && c.base == base
            && c.tip_hash == tip_hash
        {
            // A quiet round: the index still covers the stored chain.
            return Ok(Arc::clone(c));
        }
        // Extend from the previous tip only when its stored header is
        // unchanged below (a fork follow that re-grew to the old height
        // changes it → full rebuild).
        let (pairs, start) = if let Some(c) = guard.as_ref()
            && c.base == base
            && c.tip >= base
            && c.tip < tip
            && store
                .read_header(c.tip)
                .is_some_and(|h| h.hash() == c.tip_hash)
        {
            (
                c.pairs.read().unwrap_or_else(|p| p.into_inner()).clone(),
                c.tip + 1,
            )
        } else {
            (Vec::with_capacity((tip - base + 1) as usize), base)
        };
        let mut pairs = pairs;
        for h in start..=tip {
            let bh = store.read_header(h).ok_or_else(|| {
                LiveError::Mempool(format!("header at {h} missing from the store"))
            })?;
            pairs.push((h, bh));
        }
        let mut by_hash: HashMap<Hash256, (u64, Hash256)> = HashMap::with_capacity(pairs.len());
        for (h, bh) in &pairs {
            // The first (lowest) height wins on a hash collision, as the
            // old linear finds did.
            by_hash.entry(bh.hash()).or_insert((*h, bh.merkle_root));
        }
        let cache = Arc::new(MempoolCache {
            tip,
            base,
            tip_hash,
            pairs: Arc::new(RwLock::new(pairs)),
            by_hash: Arc::new(by_hash),
        });
        *guard = Some(Arc::clone(&cache));
        Ok(cache)
    }

    /// Phase 6 (step 8, P3-B4-8): the one-shot mempool view — what the
    /// peers hold NOW for `watch`, plus its InstantSend locks (PLAN
    /// §5.9). Up to [`MAX_SCAN_PEERS`] [`TcpScanPeer`]s (NODE_BLOOM only,
    /// as in [`Self::scan`]), each watched element on exactly TWO of
    /// them — a second independent relay is what upgrades a tx to
    /// `Verified` — then a [`MempoolWatcher`]: `mempool` to every peer,
    /// and `step` until nothing new arrives for `MEMPOOL_QUIET_SECS`
    /// or the `MEMPOOL_TOTAL_SECS` cap hits.
    ///
    /// `instant_send` is spork 2's STORED state (A3's
    /// [`crate::sporks::is_active`] on this store): on, the watcher
    /// fetches and verifies every `isdlock` through the shared
    /// [`verifier::IsdLockVerifier`] (a verified lock emits
    /// [`MempoolEvent::Locked`] — the "Instant" verdict); off, lock
    /// frames are ignored and nothing waits. Returns every event of the
    /// call (`Seen` / `Locked` / `Gone`) in delivery order; an empty
    /// watch set yields none at once. Following new tips while running
    /// is a later phase (the CLI is one-shot).
    ///
    /// P6-A2b2 (finding 023): the bloom sessions are HELD across calls —
    /// a quiet round reuses the live ones (no reconnect, no fresh
    /// `mempool` dump: the installed filters keep relaying matching txs
    /// as trickle `inv`s between rounds, and the settling's confirming
    /// rescan re-asks `mempool`, which Core answers as a
    /// `filterInventoryKnown` diff). Filters reload only when the watch
    /// set or the peer set changes; `mempool` is requested once per
    /// session that hasn't been served; a dropped session reconnects on
    /// the next round, dead ones are pruned, and the set is topped up
    /// to the cap. Detection is unchanged: the same relay set is seen,
    /// only the sessions are reused.
    pub fn mempool(&self, watch: &WatchSet) -> Result<Vec<MempoolEvent>, LiveError> {
        if watch.is_empty() {
            return Ok(Vec::new());
        }
        // P4F-15 (finding 031): the round's shared store — a long-lived
        // owner (the peers' height provider + the verifier's handle),
        // so a taken handle: zero re-reads when the pool is warm.
        let mut store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .take_store()
            .map_err(|e| LiveError::Store(e.to_string()))?;
        // P4F-15 (finding 031): the (height, header) pairs and the
        // hash → (height, root) maps — built ONCE per tip change and
        // extended (new headers only) when the tip grows; a quiet round
        // decodes nothing. The verifier's SML header source reads the
        // pairs, the cycle-hash map resolves an isdlock's `cycleHash`,
        // and the merkleblock proof (P3-H1, Fable F14) proves a PMT's
        // root against the stored header's merkle root.
        let cache = self.mempool_index(&mut store)?;
        let tip = cache.tip;
        let base = cache.base;
        // Spork 2's stored state — the InstantSend gate (the wallet ran
        // the spork phase before this one; an id with no stored value is
        // inactive, agreeing with Core's compile-time defaults).
        let instant_send =
            crate::sporks::is_active(store.db(), SPORK_2_INSTANTSEND, now_unix() as i64)
                .map_err(|e| LiveError::Mempool(e.to_string()))?;
        eprintln!(
            "live mempool: {tip} stored headers, spork 2 {} ({} peers' filters)",
            if instant_send { "active" } else { "inactive" },
            MAX_SCAN_PEERS
        );

        let magic = self.params.magic;

        // P6-A2b2 (finding 023): the held bloom sessions — take them
        // out for the round and put them back at the end (dead ones
        // pruned, gaps topped up). A round that finds them intact sends
        // nothing but drains the relays their filters keep queueing.
        let mut g = self
            .mempool_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut pool: MempoolSessions = g.take().unwrap_or_else(|| MempoolSessions {
            peers: Vec::new(),
            endpoints: Vec::new(),
            mempool_requested: Vec::new(),
            watch: WatchSet::default(),
            loaded_endpoints: Vec::new(),
            index: None,
        });
        // Prune the sessions that died since the last round — dropping
        // a `TcpScanPeer` closes its transport.
        for i in (0..pool.peers.len()).rev() {
            if pool.peers[i].poll_closed() {
                // P6-V40c: also a session that ended BETWEEN rounds; name why (a stayed-full inbox or the
                // unsolicited-traffic rate drop the peer, finding 043b).
                eprintln!(
                    "live mempool: peer {} down since the last round ({}) — reconnecting",
                    pool.endpoints[i],
                    pool.peers[i]
                        .failure_reason()
                        .unwrap_or_else(|| "no reason reported".to_string())
                );
                pool.peers.remove(i);
                pool.endpoints.remove(i);
                pool.mempool_requested.remove(i);
            }
        }
        // P4F-15 (finding 030): ONE shared height index — built over
        // `base..=tip` (the only range the store holds; the mempool view
        // conceptually starts at genesis, but a fresh mainnet wallet
        // cold-opens at the newest checkpoint, base far above 0, so the
        // literal 0 used to fail every peer's index build — clamp like
        // `scan` does). P6-A2b2: the held sessions share it (the peers'
        // clones hold arcs of the same allocation); rebuild only when
        // the stored range moved.
        if pool
            .index
            .as_ref()
            .is_none_or(|i| i.base() != base || i.tip() != Some(tip))
        {
            let provider = StoreHeaders {
                store: Rc::new(store),
            };
            pool.index = match crate::scan::tcp::HeightIndex::build(&provider, base) {
                Ok(i) => Some(i),
                Err(e) => {
                    eprintln!("live mempool: height index: {e}");
                    None
                }
            };
        }
        // rand 0.10: `StdRng::from_entropy` is gone; `make_rng` seeds an
        // `StdRng` from the OS (infallible for practical purposes).
        let mut rng: StdRng = rand::make_rng();
        // P4-A2-3 (Fable F24): the same per-wallet key as the scan phase
        // — the split stays stable across phases, loads and runs.
        let partition_key = Self::partition_key(&self.store_dir, &mut rng);
        // P4-A2-1: the ordered list (handshaken first, §5.3 caps), not the
        // raw endpoint order.
        // P4-A2-F3: on regtest the local harness is ONE /16, so §5.3's
        // per-/16 cap secures at most TWO peers — and with exactly two
        // peers `mempool_load` puts every element on its single stable
        // share (F26), so no payment can ever be relayed by two peers and
        // no relay could leave `Unverified`. There is no diversity to
        // order or cap (one operator), so regtest dials the supplied
        // endpoints directly and lets the usual two-of-N relay split run.
        let eps = if self.chain == Chain::Regtest {
            self.endpoints.clone()
        } else {
            self.ordered_endpoints()
        };
        // P4F-14 (finding 022): reorder by each endpoint's canonical rank
        // under the partition key, as the scan phase does — a peer's
        // relay pair becomes a function of its identity, so the same
        // peers in a different connect order get the same shares.
        let eps = canonical_peers(&partition_key, &eps);
        // P6-A2r: the mempool dial's floor is [`MIN_SCAN_PEERS`] (same as
        // the scan dial) — a failed endpoint is skipped for
        // [`DIAL_FAIL_SKIP_SECS`] unless the round would be left below it.
        let eps = self.dialable(&eps, MIN_SCAN_PEERS);
        // Top the pool up to the cap: only endpoints with no held
        // session are dialed (a held session was connected in an
        // earlier round and is still up — dialing it again would be
        // the re-handshake this exists to stop).
        for ep in &eps {
            if pool.peers.len() >= MAX_SCAN_PEERS {
                break;
            }
            if pool.endpoints.iter().any(|e| e == ep) {
                continue;
            }
            let Some(index) = pool.index.as_ref().cloned() else {
                eprintln!("live mempool: peer {ep}: no height index (see above)");
                continue;
            };
            // P6-V40c (finding 043b): a held session gets a bounded inbox
            // and is dropped once it stays full between rounds.
            match TcpScanPeer::connect_pooled(magic, ep.clone(), index, self.proxy) {
                Ok(p) => {
                    eprintln!("live mempool: peer up {ep}");
                    pool.peers.push(p);
                    pool.endpoints.push(ep.clone());
                    pool.mempool_requested.push(false);
                    self.record_dial(ep, true);
                }
                // P6-A2r: report the mempool dial's failure to the memory
                // (same floor and window as the scan dial).
                Err(e) => {
                    eprintln!("live mempool: peer {ep}: {e}");
                    self.record_dial(ep, false);
                }
            }
        }
        let n = pool.peers.len();
        if n < MIN_SCAN_PEERS {
            // Keep what survived: the next round tops the pool up
            // again (a fresh call would have dialed the whole list;
            // the retry is the same shape).
            *g = Some(pool);
            return Err(LiveError::Mempool(format!(
                "need at least {MIN_SCAN_PEERS} mempool peers (NODE_BLOOM), connected {n}",
            )));
        }
        // A replacement peer sits where the dial order put it — bring
        // the pool back to the canonical permutation so filter slot
        // `i` stays a function of the endpoint's identity (P4F-14),
        // not of the connect history.
        {
            let canon = canonical_peers(&partition_key, &pool.endpoints);
            if canon != pool.endpoints {
                let (mut np, mut ne, mut nr) = (
                    Vec::with_capacity(n),
                    Vec::with_capacity(n),
                    Vec::with_capacity(n),
                );
                for c in canon {
                    if let Some(i) = pool.endpoints.iter().position(|e| e == &c) {
                        np.push(pool.peers.swap_remove(i));
                        ne.push(pool.endpoints.swap_remove(i));
                        nr.push(pool.mempool_requested.swap_remove(i));
                    }
                }
                if np.len() == n {
                    pool.peers = np;
                    pool.endpoints = ne;
                    pool.mempool_requested = nr;
                }
            }
        }
        // PLAN §5.9's second-relay rule needs every element on TWO peers,
        // not the §5.8 scan split's one: each element goes to its
        // `share_of` peer AND that peer's successor mod n — both positions
        // derived from the element's HMAC (P4F-14, finding 022), so the
        // relay pair is a function of the element and the peers'
        // identities, not the element's index — EXCEPT with exactly two
        // peers, where the pair would be both peers (each filter the full
        // set), so each element lands on its single stable share instead
        // (P4-A2-3, Fable F26). Decoys/sizing follow the scan load.
        // P6-V43 (finding 049): with the /16 gate on, the second holder is
        // the peer the /16 keys put in a different /16 when the cohort
        // allows (`mempool_load_in`); regtest (no gate) keeps the successor.
        let load = match relay_networks(self.chain, &pool.endpoints) {
            Some(keys) => policy::mempool_load_in(watch, &keys, &partition_key, &mut rng),
            None => mempool_load(watch, n, &partition_key, &mut rng),
        };
        let filters = load.filters();
        // A session loads its filter and asks for the `mempool` dump
        // when it is new this round (a fresh connect — no filter
        // installed yet) or when the split itself moved (the watch
        // set, the peer set or the peer count changed the shares). A
        // quiet reused session sends nothing: its filter already covers
        // `watch`, and the settling below re-asks `mempool` at the
        // first quiet expiry — Core answers that rescan as a
        // `filterInventoryKnown` diff, new matches only.
        let reload = pool.watch != *watch || pool.loaded_endpoints != pool.endpoints;
        for (i, p) in pool.peers.iter_mut().enumerate() {
            if reload || !pool.mempool_requested[i] {
                p.load_filter(&filters[i])
                    .map_err(|e| LiveError::Mempool(format!("filterload peer {i}: {e}")))?;
                p.request_mempool()
                    .map_err(|e| LiveError::Mempool(format!("mempool peer {i}: {e}")))?;
                pool.mempool_requested[i] = true;
            }
        }
        if reload {
            pool.watch = watch.clone();
            pool.loaded_endpoints = pool.endpoints.clone();
        }

        // The round drives the sessions THROUGH LEASES — the watcher
        // never moves a peer, so each session survives the call and
        // the next round reuses it (P6-A2b2).
        let leases: Vec<PeerLease> = pool
            .peers
            .iter_mut()
            .map(|p| PeerLease { inner: p })
            .collect();
        let mut watcher = MempoolWatcher::new(leases, instant_send);
        // F17's rest (P4-A2-4): the second-relay upgrade needs the
        // relaying peers in different /16s — the keys come from the
        // endpoints just dialed (IPv4 first two octets; a hostname its
        // own network). P4-A2-F3: regtest is ONE /16 (a local harness),
        // so the gate is off there — the chain decides, never the
        // addresses ([`relay_networks`]).
        if let Some(keys) = relay_networks(self.chain, &pool.endpoints) {
            watcher.with_peer_networks(keys);
        }
        // P6-V43 (finding 049): who else holds each peer's items, so a
        // delivery no second relay can join (the two-peer split, or
        // partners only in the deliverer's /16) says so (`one_peer`).
        watcher.with_relay_partners(policy::mempool_relay_partners(&load));
        watcher.set_tip(tip);
        // P4F-15 (finding 031): O(1) lookups in the shared hash map
        // (before: a linear `find` over the full pair vecs per isdlock
        // and merkleblock).
        watcher.with_cycle_lookup({
            let by_hash = Arc::clone(&cache.by_hash);
            move |hash: &Hash256| by_hash.get(hash).map(|(h, _)| *h)
        });
        // Prove merkleblocks against the stored headers (P3-H1): only a
        // PMT whose root equals the stored header's merkle root may mark
        // its txids mined.
        watcher.with_header_lookup({
            let by_hash = Arc::clone(&cache.by_hash);
            move |hash: &Hash256| by_hash.get(hash).map(|(h, root)| (*h, *root))
        });
        if instant_send {
            // A second store handle: the verifier keeps its own open
            // connection for the SML quorum-history reads (the first is
            // the peers' height provider). The header source is the
            // round's shared pairs (the cache's arc — no re-copy).
            let vstore =
                Store::open(&self.store_dir).map_err(|e| LiveError::Store(e.to_string()))?;
            let verifier = verifier::IsdLockVerifier::new(
                magic,
                vstore,
                self.net.instant_send_llmq(),
                Arc::clone(&cache.pairs),
                eps.clone(),
            )
            .map_err(|e| LiveError::Mempool(format!("verifier runtime: {e}")))?;
            watcher.with_verifier(Box::new(verifier));
        }
        // Drain until the view settles. The settling rule — including the
        // P4-A5 confirming rescan at the first quiet expiry — lives in
        // [`MempoolWatcher::drain_until_settled`]; `step` is non-blocking
        // per peer, so the poll gap only bounds how late an event
        // surfaces.
        let start = Instant::now();
        let events = watcher
            .drain_until_settled(MEMPOOL_QUIET_SECS, MEMPOOL_TOTAL_SECS, MEMPOOL_POLL_SECS)
            .map_err(|e| LiveError::Mempool(e.to_string()))?;
        let dropped = watcher.dropped_locks();
        let dropped_note = if dropped > 0 {
            format!(", {dropped} locks dropped")
        } else {
            String::new()
        };
        eprintln!(
            "live mempool: settled after {:.1}s, {} events{dropped_note}",
            start.elapsed().as_secs_f32(),
            events.len()
        );
        // Drop the watcher FIRST (its leases borrow the sessions), then
        // reap the ones that died mid-drain — each reconnects on the
        // next round exactly as a fresh call would have dialed it.
        drop(watcher);
        for i in (0..pool.peers.len()).rev() {
            if pool.peers[i].dead() {
                eprintln!(
                    "live mempool: peer {} dropped — reconnecting next round",
                    pool.endpoints[i]
                );
                pool.peers.remove(i);
                pool.endpoints.remove(i);
                pool.mempool_requested.remove(i);
            }
        }
        *g = Some(pool);
        Ok(events)
    }

    // ------------------------------------------------------------- internal

    // ------------------------------------------------------------------
    // P4-A2-3 (Fable F24): the per-wallet bloom partition key
    // ------------------------------------------------------------------

    /// The wallet DB settings key holding the 32-byte partition key
    /// (made once per wallet; NOT a secret — it only decorrelates the
    /// stable element split across wallets and reloads).
    const PARTITION_KEY_SETTING: &str = "bloom_partition_key";

    /// The wallet database under `<store_dir>/wallets/`, if any. v0 runs
    /// one wallet per data dir (rl-core's `start` rejects a second file),
    /// so at most one `*.sqlite` is expected; anything else (no wallet —
    /// probe/regtest dirs — or a multi-wallet config error upstream)
    /// yields `None`.
    pub fn wallet_db_path(store_dir: &Path) -> Option<PathBuf> {
        let dir = store_dir.join("wallets");
        let mut found: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&dir).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".sqlite") && !name.ends_with("-wal") && !name.ends_with("-shm") {
                found.push(entry.path());
            }
        }
        found.sort();
        match found.len() {
            1 => Some(found.remove(0)),
            _ => None,
        }
    }

    /// Resolve this wallet's partition key (Fable F24): read it from the
    /// wallet DB's `settings`, generating and persisting it on first use.
    /// Without a wallet database — or when the DB cannot be read — return
    /// a fresh key valid for this run only (the fallback keeps the scan
    /// running; the log line names the path, never the key — rule 8).
    fn partition_key(store_dir: &Path, rng: &mut StdRng) -> [u8; 32] {
        let Some(path) = Self::wallet_db_path(store_dir) else {
            let mut k = [0u8; 32];
            rng.fill_bytes(&mut k);
            return k;
        };
        match Self::wallet_partition_key(&path, rng) {
            Ok(k) => k,
            Err(e) => {
                eprintln!(
                    "live: partition key from {}: {e}; using an ephemeral key (this run only)",
                    path.display()
                );
                let mut k = [0u8; 32];
                rng.fill_bytes(&mut k);
                k
            }
        }
    }

    /// Read `PARTITION_KEY_SETTING` out of the wallet DB; absent or
    /// corrupt values are regenerated and stored.
    fn wallet_partition_key(path: &Path, rng: &mut StdRng) -> Result<[u8; 32], String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![Self::PARTITION_KEY_SETTING],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        match stored {
            Some(value) => match Self::decode_partition_key(&value) {
                Some(k) => Ok(k),
                // A corrupt stored value: regenerate and overwrite it.
                None => Self::generate_and_store(&conn, rng),
            },
            None => Self::generate_and_store(&conn, rng),
        }
    }

    /// Generate a fresh 32-byte key and persist it as a hex setting.
    fn generate_and_store(conn: &Connection, rng: &mut StdRng) -> Result<[u8; 32], String> {
        let mut k = [0u8; 32];
        rng.fill_bytes(&mut k);
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)\n\
             ON CONFLICT(key) DO UPDATE SET\n\
                 value      = excluded.value,\n\
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')",
            params![Self::PARTITION_KEY_SETTING, Self::hex_encode(&k)],
        )
        .map_err(|e| e.to_string())?;
        Ok(k)
    }

    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

    /// Lowercase hex encoding (plain bytes — never a hash display order).
    fn hex_encode(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push(Self::HEX_DIGITS[(b >> 4) as usize] as char);
            s.push(Self::HEX_DIGITS[(b & 0xf) as usize] as char);
        }
        s
    }

    /// Strict lowercase/uppercase-hex decoding: even length, hex digits only.
    fn hex_decode(s: &str) -> Option<Vec<u8>> {
        let b = s.as_bytes();
        if b.is_empty() || !b.len().is_multiple_of(2) || b.iter().any(|c| !c.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = Vec::with_capacity(b.len() / 2);
        let mut i = 0;
        while i < b.len() {
            let hi = (b[i] as char).to_digit(16)?;
            let lo = (b[i + 1] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        Some(out)
    }

    fn decode_partition_key(value: &str) -> Option<[u8; 32]> {
        Self::hex_decode(value)?.as_slice().try_into().ok()
    }

    /// The base-resolution semantics of `sync_probe`'s mainnet branch:
    /// the committed generated table, birthday base (newest checkpoint
    /// ≤ now − 1 day), and the §5.4 warm window when the base is the
    /// table's newest checkpoint. Regtest starts from genesis.
    ///
    /// Fable 016 (D3): a configured cover-from height moves the base —
    /// a cold store starts at the newest checkpoint at or below it
    /// (`Some(0)`: genesis, full history). The warm window still seeds
    /// only when the base IS the table's newest checkpoint (an older
    /// cover base has no embedded pre-headers; its first 60 headers
    /// verify under the min-difficulty era when the base is young
    /// enough, otherwise the extension fails closed on the difficulty
    /// window — the documented cold-start contract).
    ///
    /// P5-FX-RESTORE-R (F1/F2): the returned mode is the NO-COVER fallback
    /// — each pass hands it to [`Self::pass_driver`], which uses it as-is
    /// when no cover-from is set (regtest: `Base(0)`; mainnet: the
    /// birthday mode, so a new wallet starts at the newest checkpoint
    /// with the warm window — unchanged) and picks the store's anchor
    /// when one is. The `base` returned here stays the cover-aware base
    /// the store opens at.
    fn resolve_base(
        &self,
    ) -> Result<(SyncMode, Option<CheckpointTable>, u64, Vec<BlockHeader>), LiveError> {
        match self.chain {
            Chain::Regtest => Ok((SyncMode::Base(0), None, 0, Vec::new())),
            Chain::Mainnet => {
                let table: MainnetTable = serde_json::from_str(TABLE_JSON)
                    .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))?;
                table
                    .validate()
                    .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))?;
                let rows = table
                    .to_checkpoints()
                    .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))?;
                let cps =
                    CheckpointTable::load(&rows).map_err(|e| LiveError::Sync(e.to_string()))?;
                let base = Self::base_at(cps.as_slice(), self.cover_from());
                // Warm window (PLAN §5.4): the table embeds the 60 headers
                // preceding its newest checkpoint; decode them so a cold
                // start seeds the dat and the DGW window is full at the
                // first diffbits gate.
                let mut pre_headers = Vec::new();
                if Some(base) == table.newest_checkpoint() && !table.headers.is_empty() {
                    let decoded: Vec<Vec<u8>> = table
                        .headers
                        .iter()
                        .map(|s| decode_hex160(s))
                        .collect::<Result<_, _>>()
                        .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))?;
                    let raw = decoded.concat();
                    pre_headers = (0..decoded.len())
                        .map(|i| gen_checkpoints::decode_header_at(&raw, i))
                        .collect::<Result<_, _>>()
                        .map_err(|e| LiveError::Sync(format!("checkpoints table: {e}")))?;
                }
                Ok((
                    SyncMode::Birthday(now_unix() as u64),
                    Some(cps),
                    base,
                    pre_headers,
                ))
            }
        }
    }

    /// P3-B4-10 (PLAN §5.10): reorg across restarts. A new process
    /// starts with an EMPTY `TipState`, so it cannot see that a block it
    /// stored has gone; the only witness is the network. Before syncing,
    /// ask every connected peer `getheaders` with a locator built from
    /// the stored chain (Core `CChain::GetLocator` shape).
    ///
    /// P4F-11 (Fable F016/F021, decisions 1+3): a vote alone never moves
    /// the store. Two shapes, two paths:
    /// - A NON-empty reply that names a fork point (`Fork(h)`) SHOWS the
    ///   branch's headers. When such votes clear the quorum
    ///   ([`fold_fork_votes`]: ≥ 2 peers in ≥ 2 /16s — regtest, one /16:
    ///   ≥ 2 peers — above the stored ChainLock), the winning branch is
    ///   fetched from its tallest serving peer into a side buffer,
    ///   gate-verified ([`Self::verify_fork_branch`]) and followed only
    ///   when it carries MORE chainwork above the fork point than ours
    ///   (PLAN §5.10's "follow most work"). An empty reply casts NO vote
    ///   (finding 016: it was a free `Fork(peer_height)` vote — no
    ///   header, no PoW, no work).
    /// - No fork vote at all, yet a quorum of serving peers sits BELOW
    ///   our stored tip and none reaches it — the headerless
    ///   `invalidateblock` shape (the regtest reorg test): roll the store
    ///   back to the quorum's height ([`rollback_below_tip`] — the kept
    ///   behaviour of the old empty-reply vote, now driven by the
    ///   handshake's announced heights instead).
    ///
    /// Both truncations cancel the abandoned branch's audits FIRST
    /// ([`AuditPool::drop_range`] for the still-pending ones, then the
    /// run's fork floor so [`PowPolicy::collect`] ignores what settles
    /// afterwards — finding 021: an orphaned audit's failure must not
    /// truncate the new branch).
    ///
    /// The followed height is what `forked_at` reports. A refusal (the
    /// quorum unmet, the ChainLock floor, a branch that fails the gate or
    /// carries no more work) keeps our chain and returns `None` with a
    /// warning on stderr.
    ///
    /// With nothing stored yet (`tip_height` `None`, or a tip still
    /// below `fork_floor` — a fresh cold start with only pre-headers)
    /// there is no block to have gone, so this is a no-op.
    async fn resolve_fork(
        &self,
        fetcher: &TcpSegmentFetcher,
        results: &[(Endpoint, Option<u64>, u64)],
        store: &mut Store,
        fork_floor: u64,
        remaining: Duration,
    ) -> Result<Option<u64>, LiveError> {
        // P4F-10 (Fable F019): the probe opens a fresh `getheaders`
        // connection per peer (read timeout [`SEGMENT_READ_TIMEOUT`] each).
        // With less than one read-timeout left in the pass budget, a single
        // slow peer would swallow the rest of it, so the probe is skipped
        // (a reorg still surfaces on the next call) and the run goes
        // straight to the driver.
        if remaining < SEGMENT_READ_TIMEOUT {
            eprintln!(
                "live: fork probe skipped ({remaining:?} left in the pass budget, \
                 under one {SEGMENT_READ_TIMEOUT:?} read timeout)"
            );
            return Ok(None);
        }
        // P4F-11: disarm a floor armed by an earlier pass's truncation —
        // a pass that truncates arms it again before the driver drains.
        self.policy()?.clear_fork_floor();
        let Some(tip) = store.dat.tip_height() else {
            return Ok(None);
        };
        if tip < fork_floor {
            return Ok(None);
        }
        let base = store.dat.base_height();
        let mut locator: Vec<Hash256> = Vec::with_capacity(locator_heights(tip, base).len());
        for h in locator_heights(tip, base) {
            match store.read_header(h) {
                Some(hdr) => locator.push(hdr.hash()),
                None => {
                    eprintln!("live: fork probe: stored header {h} is missing — no fork vote");
                    return Ok(None);
                }
            }
        }
        let chainlock_height = match crate::chainlock::last_accepted_height(store) {
            Ok(h) if h > 0 => Some(h as u64),
            Ok(_) => None,
            Err(e) => {
                eprintln!("live: fork probe: reading the stored ChainLock height: {e}");
                None
            }
        };
        // Probe every handshaken peer that announced a height, keeping the
        // raw reply: a `Fork(h)` vote carries the branch's headers, which
        // `fold_fork_votes`'s winner is then fetched, gated and
        // work-compared before the store moves (P4F-11, decision 1).
        #[derive(Clone)]
        struct Probe {
            ep: Endpoint,
            height: u64,
            vote: PeerForkVote,
            reply: Vec<BlockHeader>,
        }
        let mut probes: Vec<Probe> = Vec::with_capacity(results.len());
        let mut votes: Vec<ForkVote> = Vec::with_capacity(results.len());
        for (ep, height, _ms) in results {
            let (vote, reply) = match height {
                None => (PeerForkVote::Unknown, Vec::new()),
                Some(peer_height) => match fetcher.probe_headers(ep, &locator, tip).await {
                    Ok(reply) => (
                        classify_peer_reply(&reply, *peer_height, tip, base, store),
                        reply,
                    ),
                    Err(e) => {
                        eprintln!("live: fork probe {ep}: {e} — peer casts no vote");
                        (PeerForkVote::Unknown, Vec::new())
                    }
                },
            };
            votes.push(ForkVote {
                vote,
                subnet: sixteen_key(&ep.host),
                peer_height: height.unwrap_or(0),
            });
            if let Some(h) = height {
                probes.push(Probe {
                    ep: ep.clone(),
                    height: *h,
                    vote,
                    reply,
                });
            }
        }
        match fold_fork_votes(&votes, chainlock_height, self.chain) {
            ForkVerdict::None => {
                // No fork vote: no competing branch was shown. The
                // headerless `invalidateblock` shape (the regtest reorg
                // test) leaves no headers to vote with — roll back to the
                // height a serving quorum agrees on, when nobody reaches
                // our tip (P4F-11, decision 2).
                match rollback_below_tip(results, tip, chainlock_height, self.chain) {
                    Some(h) => {
                        self.truncate_follow(
                            store,
                            tip,
                            h,
                            "a quorum of peers sits below our tip and none reaches it — \
                             the invalidateblock shape (PLAN §5.10)",
                        )?;
                        Ok(Some(h))
                    }
                    None => Ok(None),
                }
            }
            ForkVerdict::Follow(fork) => {
                // The most-work fork clears the quorum — but a vote alone
                // never moves the store (P4F-11, Fable F016): fetch the
                // winning branch from its tallest serving peer, gate it,
                // and require strictly more chainwork above the fork
                // point than ours (PLAN §5.10).
                let winner = probes
                    .iter()
                    .filter(|p| p.vote == PeerForkVote::Fork(fork))
                    .max_by_key(|p| p.height)
                    .cloned();
                let Some(winner) = winner else {
                    // Unreachable: the verdict came from these votes.
                    return Ok(None);
                };
                eprintln!(
                    "live: fork at {fork} clears the quorum — verifying the branch served by {} (announced tip {})",
                    winner.ep, winner.height
                );
                match self
                    .verify_fork_branch(
                        fetcher,
                        &winner.ep,
                        fork,
                        winner.height,
                        winner.reply,
                        store,
                        tip,
                        remaining,
                    )
                    .await
                {
                    Ok(branch) => {
                        let Some(first_hdr) = branch.first() else {
                            // Unreachable: verify_fork_branch never returns
                            // an empty branch.
                            return Ok(None);
                        };
                        let first = first_hdr.hash();
                        let last = *self
                            .last_follow
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if !should_follow_again(last, fork, first) {
                            eprintln!(
                                "live: already followed the branch at {fork} (header {first}) — no new headers, keeping the store"
                            );
                            return Ok(None);
                        }
                        self.truncate_follow(
                            store,
                            tip,
                            fork,
                            "the verified branch carries more work above the fork point \
                             (PLAN §5.10)",
                        )?;
                        *self
                            .last_follow
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = Some((fork, first));
                        Ok(Some(fork))
                    }
                    Err(refused) => {
                        eprintln!("live: fork {fork} refused — {refused}");
                        Ok(None)
                    }
                }
            }
            ForkVerdict::Refused(msg) => {
                eprintln!("live: {msg}");
                Ok(None)
            }
        }
    }

    /// P4F-11 (Fable F021): cut the store below `fork + 1` with the
    /// abandoned branch's audits cancelled FIRST — `drop_range` cancels
    /// the still-pending items, and the run's fork floor (armed here)
    /// makes [`PowPolicy::collect`] ignore whatever settles after the
    /// truncation, so an orphaned audit's failure can never truncate the
    /// new branch.
    fn truncate_follow(
        &self,
        store: &mut Store,
        tip: u64,
        fork: u64,
        reason: &str,
    ) -> Result<(), LiveError> {
        // P6-X27: the note goes to disk before any header is dropped.
        Self::record_fork_followed(&self.store_dir, fork)?;
        // P6-X157-f1: and a scan session of this store learns of it at its
        // next batch boundary (`forked_under`).
        note_followed_fork(&self.store_dir, fork);
        let policy = self.policy()?;
        // 021: cancel the orphaned audits of the branch we are
        // abandoning BEFORE truncating (decision 3).
        policy.drop_range(fork + 1, u64::MAX);
        let new_tip = store.truncate_below(fork + 1).unwrap_or(fork);
        self.drop_sml_above(store, fork)?;
        store
            .dat
            .flush()
            .map_err(|e| LiveError::Store(e.to_string()))?;
        policy.arm_fork_floor(fork);
        eprintln!("live: header store truncated {tip} → {new_tip} — {reason}");
        Ok(())
    }

    /// P6-X27 (a4F F5, a4G F2): note [`FORK_FOLLOWED_SETTING`] = `fork` in
    /// the wallet db (a lower pending fork stays). The runtime books it and
    /// clears it, so a process that ends after the truncation still rolls
    /// the ledger back on its next start. No wallet db: nothing to roll
    /// back. A failed write is an error and nothing is truncated (the next
    /// pass follows the fork again). P6-X34 (a4 Gemini p2 F3): the write
    /// waits up to [`FORK_NOTE_BUSY_WAIT`] for another writer of the wallet
    /// db, set here in so many words (rusqlite's own default on open is
    /// the same 5 s, so this pins the wait instead of changing it); a db
    /// locked for longer, or read-only, still refuses.
    fn record_fork_followed(store_dir: &Path, fork: u64) -> Result<(), LiveError> {
        let Some(path) = Self::wallet_db_path(store_dir) else {
            return Ok(());
        };
        Connection::open(&path)
            .and_then(|c| {
                c.busy_timeout(FORK_NOTE_BUSY_WAIT)?;
                c.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)\n\
                     ON CONFLICT(key) DO UPDATE SET\n\
                         value      = excluded.value,\n\
                         updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')\n\
                     WHERE settings.value = ''\n\
                        OR CAST(settings.value AS INTEGER) > CAST(excluded.value AS INTEGER)",
                    params![FORK_FOLLOWED_SETTING, fork.to_string()],
                )
            })
            .map(|_| ())
            .map_err(|e| LiveError::Store(format!("noting the followed fork: {e}")))
    }

    /// P4F-11 (Fable F016, decision 1): fetch the winning fork branch
    /// from `peer` — extending `reply` (the first ≤ 2000 headers above
    /// `fork` from the probe) up to the peer's announced tip, batch by
    /// batch (the `fetch_headers` continuation pattern) — gate it (the
    /// same checks the driver's batch gate runs: linkage, nBits on
    /// every header, the tip-window GhostRider PoW), and require that it
    /// carries MORE chainwork above `fork` than the stored chain.
    /// Returns the verified branch, or a refusal reason — a refused fork
    /// keeps the store untouched (never an error).
    #[allow(clippy::too_many_arguments)] // 8 data params — the fork probe's full context
    async fn verify_fork_branch(
        &self,
        fetcher: &TcpSegmentFetcher,
        peer: &Endpoint,
        fork: u64,
        peer_tip: u64,
        mut branch: Vec<BlockHeader>,
        store: &mut Store,
        tip: u64,
        remaining: Duration,
    ) -> Result<Vec<BlockHeader>, String> {
        let t0 = Instant::now();
        if branch.is_empty() {
            return Err("no headers served — a vote without headers never moves the store".into());
        }
        // Linkage: the branch must build on the stored fork point.
        let Some(fork_hdr) = store.read_header(fork) else {
            return Err(format!("stored fork point {fork} is missing"));
        };
        if branch[0].prev_block != fork_hdr.hash() {
            // The reply may LEAD WITH SHARED headers: the deepest locator
            // hash the peer holds can sit below the fork point, in which
            // case the reply runs from there (first header = the shared
            // header at L+1). Find that height in the stored chain (bounded
            // walk, as the probe's placement) and strip the shared prefix —
            // the branch to verify is everything above the fork point.
            let mut h0: Option<u64> = None;
            let mut h = fork;
            let mut walked = 0u64;
            while walked <= FORK_WALK_MAX && h0.is_none() {
                if let Some(stored) = store.read_header(h)
                    && stored.hash() == branch[0].hash()
                {
                    h0 = Some(h);
                }
                if h == 0 {
                    break;
                }
                h -= 1;
                walked += 1;
            }
            let Some(h0) = h0 else {
                return Err(format!(
                    "the reply's first header is not in the stored chain at or below {fork}"
                ));
            };
            let strip = (fork - h0 + 1) as usize;
            if strip >= branch.len() {
                return Err(
                    "the reply is entirely shared headers — nothing above the fork point"
                        .to_string(),
                );
            }
            for (i, hsh) in branch[..strip].iter().enumerate() {
                let height = h0 + i as u64;
                let Some(stored) = store.read_header(height) else {
                    return Err(format!(
                        "stored header {height} is missing — cannot verify the shared prefix"
                    ));
                };
                if stored.hash() != hsh.hash() {
                    return Err(format!(
                        "the reply's shared prefix diverges from the stored chain at {height}"
                    ));
                }
            }
            let rest = branch[strip..].to_vec();
            branch = rest;
            if branch[0].prev_block != fork_hdr.hash() {
                return Err(format!(
                    "the branch does not build on the stored fork point {fork}"
                ));
            }
        }
        // Continuation fetch to the peer's announced tip.
        while (fork + branch.len() as u64) < peer_tip {
            if t0.elapsed() > remaining {
                return Err("budget exhausted while fetching the branch — not followed".into());
            }
            if branch.len() >= FORK_BRANCH_MAX_HEADERS {
                return Err(format!(
                    "the branch exceeds the probe cap ({FORK_BRANCH_MAX_HEADERS} headers) — not followed"
                ));
            }
            let Some(cursor_hdr) = branch.last() else {
                return Err("branch became empty mid-fetch — not followed".into());
            };
            let cursor = cursor_hdr.hash();
            let cursor_height = fork + branch.len() as u64;
            let batch = match fetcher
                .probe_headers(peer, std::slice::from_ref(&cursor), cursor_height)
                .await
            {
                Ok(b) => b,
                Err(e) => return Err(format!("continuation fetch from {peer}: {e}")),
            };
            if batch.is_empty() {
                return Err(format!(
                    "{peer} announced tip {peer_tip} but serves nothing past height {cursor_height} — the branch cannot be verified to its tip"
                ));
            }
            if batch[0].prev_block != cursor {
                return Err(format!(
                    "the continuation is not linked at height {} — the peer's chain moved",
                    cursor_height + 1
                ));
            }
            branch.extend(batch);
        }
        // Internal linkage (beyond the first link checked above and the
        // per-batch cursor link).
        for (i, w) in branch.windows(2).enumerate() {
            if w[1].prev_block != w[0].hash() {
                return Err(format!(
                    "the branch is not internally linked at height {}",
                    fork + 2 + i as u64
                ));
            }
        }
        // Gate: the driver's batch checks — nBits on every header
        // (bad-diffbits runs on ALL headers, pre/post-checkpoint), the
        // tip-window GhostRider PoW in parallel (tip = the branch's own
        // announced tip, so its newest headers are verified NOW; older
        // ones classify as Audit and are re-enqueued when the driver
        // re-fetches the branch after the truncation — enqueuing them
        // HERE would orphan them if the follow were refused).
        let base_h = store.dat.base_height();
        let lo = fork.saturating_sub(60).max(base_h);
        let mut window: Vec<HeaderMeta> = Vec::with_capacity((fork - lo + 1) as usize);
        for h in lo..=fork {
            let hdr = match store.read_header(h) {
                Some(x) => x,
                None => {
                    return Err(format!(
                        "stored header {h} is missing — cannot gate the branch"
                    ));
                }
            };
            window.push(HeaderMeta {
                height: h,
                time: hdr.time,
                bits: hdr.bits,
            });
        }
        let mut prefix: Vec<HeaderMeta> = Vec::with_capacity(branch.len());
        let mut priors: Vec<Vec<HeaderMeta>> = Vec::with_capacity(branch.len());
        for hdr in &branch {
            let mut prior: Vec<HeaderMeta> = Vec::with_capacity(window.len() + prefix.len());
            let wstart = window.len().saturating_sub(61);
            prior.extend_from_slice(&window[wstart..]);
            prior.extend_from_slice(&prefix);
            if prior.len() > 61 {
                prior.drain(0..prior.len() - 61);
            }
            priors.push(prior);
            prefix.push(HeaderMeta {
                height: fork + 1 + (prefix.len() as u64),
                time: hdr.time,
                bits: hdr.bits,
            });
        }
        let items: Vec<SyncBatchItem> = branch
            .iter()
            .enumerate()
            .map(|(i, hdr)| SyncBatchItem {
                header: hdr,
                ctx: SyncContext {
                    params: self.net,
                    prior: &priors[i],
                    tip_height: peer_tip,
                },
            })
            .collect();
        let classes = self
            .policy()
            .map_err(|e| e.to_string())?
            .verify_batch_sync(&items)
            .map_err(|e| format!("the branch failed the PoW gate: {e}"))?;
        let in_window = classes
            .iter()
            .filter(|c| matches!(c, crate::pow::verify::HeaderClass::TipWindow))
            .count();
        eprintln!(
            "live: fork branch {}..{} gated ({} headers, {} in the tip window)",
            fork + 1,
            fork + branch.len() as u64,
            branch.len(),
            in_window
        );
        // Work: strictly more chainwork above the fork point than ours
        // (PLAN §5.10 — "follow most work").
        let mut stored: Vec<BlockHeader> = Vec::with_capacity((tip - fork) as usize);
        for h in (fork + 1)..=tip {
            match store.read_header(h) {
                Some(hdr) => stored.push(hdr),
                None => {
                    return Err(format!(
                        "stored header {h} is missing — cannot compare work"
                    ));
                }
            }
        }
        if !branch_work_exceeds(&branch, &stored) {
            return Err(format!(
                "the branch does not carry more chainwork above {fork} than the stored chain — keeping our chain"
            ));
        }
        Ok(branch)
    }

    /// P3-B4-10: after truncating below a followed fork, the SML
    /// snapshot (the sliding `latest` row) may sit above it — re-anchor
    /// it to the newest stored snapshot at or below the fork
    /// ([`SmlStore::load_newest_at_or_below`]); when none reaches that
    /// far down, the row is deleted (a fresh full diff rebuilds it).
    fn drop_sml_above(&self, store: &Store, fork: u64) -> Result<(), LiveError> {
        let db = store.db();
        let Some(latest) = SmlStore::load_latest(db)
            .map_err(|e| LiveError::Sml(format!("latest snapshot: {e}")))?
        else {
            return Ok(());
        };
        if (latest.height() as u64) <= fork {
            return Ok(());
        }
        match SmlStore::load_newest_at_or_below(db, fork as i64)
            .map_err(|e| LiveError::Sml(format!("re-anchoring at {fork}: {e}")))?
        {
            Some(state) => SmlStore::save(db, &state)
                .map_err(|e| LiveError::Sml(format!("saving the re-anchored snapshot: {e}")))?,
            None => {
                db.execute(
                    "DELETE FROM sml_snapshots WHERE height = ?",
                    params![LATEST_SNAPSHOT_HEIGHT],
                )
                .map_err(|e| LiveError::Sml(format!("deleting the stale latest snapshot: {e}")))?;
            }
        }
        eprintln!(
            "live: SML snapshot above the fork dropped (was {})",
            latest.height()
        );
        Ok(())
    }

    /// One `headers()` call: address book + base resolution, then the
    /// pass loop (handshake → fork probe → store open/resume → driver
    /// pass). The fork probe (P3-B4-10) runs before syncing, so a
    /// restart learns about a reorg its fresh `TipState` cannot see.
    /// Stops on a synced verdict, on the deadline, or once a pass made
    /// no progress while sitting at (within 2 of) the best announced tip
    /// — loopback clusters (one /16) never reach the §5.13 synced
    /// verdict, so that condition is what makes repeated calls cheap.
    async fn headers_async(&self) -> Result<LiveTip, LiveError> {
        // P6-X52b: this pass's own extension progress.
        self.extension_progressed.store(false, Ordering::Release);
        // Address book over the `peers` table (created alongside
        // chain.sqlite by SqliteAddressStore::open).
        let addr_store = SqliteAddressStore::open(&self.store_dir.join("chain.sqlite"))
            .map_err(|e| LiveError::Store(e.to_string()))?;
        let mut mgr = PeerManager::new(addr_store);
        mgr.add_candidates(&self.endpoints, CandidateSource::Seed);

        // With a cover-from the returned mode is only used as the no-cover
        // fallback: each pass picks the driver mode via `pass_driver`
        // (P5-FX-RESTORE-R F1/F2 — this mode when no cover-from is set,
        // the store's anchor when one is). The `base` returned here stays
        // the cover-aware base the store opens at.
        let (mode, cps, cold_base, pre_headers) = self.resolve_base()?;
        let cps_override: Option<&CheckpointTable> = cps.as_ref();
        // P5-FX-016f (PLAN §3.3): every non-genesis base opens 60 records
        // below the base so the first diffbits gate above it has its full
        // DGW window — the newest checkpoint's embedded pre-headers, or a
        // fetched warm window (seeded into the dat in this pass, below).
        // Genesis opens at 0 (PLAN §3.3 rules 1–2: its first blocks are
        // min-difficulty).
        let pre_window_base = cold_base.saturating_sub(if cold_base == 0 {
            0
        } else {
            (pre_headers.len().max(DGW_WINDOW as usize)) as u64
        });

        // One shared pool + policy + driver (P4-G-F2 decision 2): the
        // policy is held by the LiveNet — the pool outlives this call, so
        // audits enqueued on an earlier pass keep hashing in the steady
        // state and this run collects their settled outcomes (driver step
        // 5), advancing the persisted mark; a failure rolls back and bans.
        // The driver (fetcher, agreement) is still per call.
        let policy = self.policy()?;
        let fetcher =
            TcpSegmentFetcher::new(self.params.magic).with_read_timeout(SEGMENT_READ_TIMEOUT);
        // P4F-12: header segments ride the side's routing (direct default;
        // a SOCKS5 failure is a fetch error, never a direct fallback).
        let fetcher = match self.proxy {
            Proxy::Socks5(addr) => fetcher.with_proxy(addr),
            Proxy::None => fetcher,
        };
        let mut driver = SyncDriver::new(*self.net, policy, fetcher, self.params.genesis_hash);

        let start = Instant::now();
        let overall = start + self.headers_deadline;
        // P3-B4-10: the fork height a pass's probe followed, if any —
        // reported through `forked_at` on the returned tip.
        let mut forked_at: Option<u64> = None;
        // Peers that handshaked on the last pass (P3-H4): the count the
        // fallback exit reports when the loop leaves without one.
        let mut last_peers = 0;
        // A separate fetcher for the fork probes (the driver owns its
        // own): probes open a fresh connection per round-trip, so the
        // two share nothing. Same routing as the driver's (P4F-12).
        let probe_fetcher =
            TcpSegmentFetcher::new(self.params.magic).with_read_timeout(SEGMENT_READ_TIMEOUT);
        let probe_fetcher = match self.proxy {
            Proxy::Socks5(addr) => probe_fetcher.with_proxy(addr),
            Proxy::None => probe_fetcher,
        };
        // A separate fetcher for the downward extension (Fable 016): the
        // driver owns its own (moved), so the extension gets a third —
        // fresh connection per fetch, same routing as both (P4F-12).
        let ext_fetcher =
            TcpSegmentFetcher::new(self.params.magic).with_read_timeout(SEGMENT_READ_TIMEOUT);
        let ext_fetcher = match self.proxy {
            Proxy::Socks5(addr) => ext_fetcher.with_proxy(addr),
            Proxy::None => ext_fetcher,
        };

        for pass in 1..=MAX_PASSES {
            // P5-A0-3: between rounds — a stop request ends the header
            // sync cleanly (a typed cancel, not a failed pass that
            // would retry into a new handshake round).
            if stop_requested() {
                return Err(LiveError::Cancelled);
            }
            // P4F-10 (Fable F019): the remaining budget must SHRINK — the
            // old `overall - start` was the full deadline, so the loop's
            // own exit never fired and every pass after the deadline still
            // paid for a full handshake round. `saturating_duration_since`
            // is zero once the deadline passes; we break out and leave via
            // the budget exit below.
            let remaining = overall.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                eprintln!("live: deadline reached — leaving the pass loop");
                break;
            }
            let now = now_unix();
            // P4-A2-1: the per-run ordered list (handshaken first from
            // pass 2 on, §5.3 caps, shuffled ties), not the raw endpoint
            // order. P6-X107: more candidates than the eight the round
            // keeps, while fewer than eight are wired.
            let eps = self.round_endpoints();
            // P4F-13 (Fable F020): the steady pump probes first
            // (`peer_tips`) and only then runs a pass when the probe saw
            // a new tip — pass 1 reuses the fresh probe's handshake
            // results instead of opening one more connection per peer.
            // Passes 2+ always dial: they exist because pass 1 did not
            // converge, so its handshake round is spent.
            // P6-A2b item 2: the quiet round's probe handshakes a
            // ROTATING SUBSET of the pass's endpoints, so the cache
            // covers `eps` only partially — SUPERSET reuse: take every
            // fresh (< [`PROBE_REUSE_SECS`]) cached handshake whose
            // endpoint is in the round, and dial exactly the rest. A
            // widened probe (or a too-small / single-/16 pool, which
            // probes everything) cached the whole list and dials none.
            let cached = if pass == 1 {
                let g = self.last_probe.lock().unwrap_or_else(|p| p.into_inner());
                g.as_ref()
                    .filter(|(ts, _)| now.saturating_sub(*ts) < PROBE_REUSE_SECS)
                    .map(|(_, c)| c.clone())
            } else {
                None
            };
            let (results, reused, dialed) = match cached {
                Some(c) => {
                    let key = |e: &Endpoint| (e.host.clone(), e.port);
                    let in_cache: Vec<(Endpoint, Option<u64>, u64)> = c
                        .into_iter()
                        .filter(|(ep, _, _)| eps.iter().any(|e| key(e) == key(ep)))
                        .collect();
                    let missing: Vec<Endpoint> = eps
                        .iter()
                        .filter(|e| !in_cache.iter().any(|(ce, _, _)| key(ce) == key(e)))
                        .cloned()
                        .collect();
                    let have = in_cache.iter().filter(|(_, h, _)| h.is_some()).count();
                    if in_cache.is_empty() {
                        let r = handshake_fill(
                            &self.params,
                            &eps,
                            self.proxy,
                            OUTBOUND_PEERS,
                            OUTBOUND_PEERS,
                            0,
                        )
                        .await;
                        (r, 0, eps.len())
                    } else {
                        // P6-X107: the cached handshakes count; the dial
                        // ends when the rest make eight.
                        let fresh = handshake_fill(
                            &self.params,
                            &missing,
                            self.proxy,
                            OUTBOUND_PEERS,
                            OUTBOUND_PEERS.saturating_sub(in_cache.len()),
                            have,
                        )
                        .await;
                        let reused_n = in_cache.len();
                        (
                            in_cache.into_iter().chain(fresh).collect(),
                            reused_n,
                            missing.len(),
                        )
                    }
                }
                None => {
                    let r = handshake_fill(
                        &self.params,
                        &eps,
                        self.proxy,
                        OUTBOUND_PEERS,
                        OUTBOUND_PEERS,
                        0,
                    )
                    .await;
                    (r, 0, eps.len())
                }
            };
            // P6-A2r: fold this round's handshake outcomes into the
            // failure memory — an endpoint that just failed (refused,
            // timed out, or never completed its handshake) is skipped by
            // every later dial round for [`DIAL_FAIL_SKIP_SECS`]; a
            // successful handshake clears its mark. (Cached pass-1
            // results carry the probe round's own outcomes — re-folding
            // them is idempotent: the probe already settled them.)
            self.settle_dials(&results);
            if reused > 0 {
                eprintln!(
                    "live: pass {pass}: reusing {reused} tip-probe handshakes, dialing {dialed} more"
                );
            } else {
                eprintln!("live: pass {pass}: handshaking {} peers", dialed);
            }
            // P5-FX-016g: keep the round's raw handshakes for the scan
            // phase's dial list — fastest responders first (probe parity,
            // P4-G-F4). Cached pass-1 results carry the probe's own
            // measurements, equally fresh.
            *self
                .last_handshake_ms
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = results
                .iter()
                .filter(|(_, h, _)| h.is_some())
                .map(|(ep, _, ms)| (ep.clone(), *ms))
                .collect();
            // P4-A2-F1: the handshaken list is cumulative across passes —
            // earlier entries are carried into `settle_handshaken`: every
            // peer that answered this pass stays (or enters) regardless of
            // `mark_connected`'s verdict, an entry not tried this pass
            // carries over, a failed handshake drops its entry.
            let carried =
                std::mem::take(&mut *self.handshaken.lock().unwrap_or_else(|p| p.into_inner()));
            let passed = crate::peers::settle_handshaken(&mut mgr, carried, &results, now);
            let mut tips = Vec::new();
            for (ep, height, _) in &results {
                if let Some(h) = height {
                    tips.push(PeerTip {
                        endpoint: ep.clone(),
                        height: *h,
                    });
                }
            }
            *self.handshaken.lock().unwrap_or_else(|p| p.into_inner()) = passed;
            if tips.is_empty() {
                return Err(LiveError::NoPeers);
            }
            last_peers = tips.len();

            // P4-G-F3 decision 1: the peers pre-sorted
            // fastest-handshake-first (this pass measured each handshake);
            // failed handshakes are excluded — they cannot serve batches.
            // The driver serves batches from the head of the list and
            // demotes a peer whose batch times out. The downward
            // extension (Fable 016) uses the same order.
            let mut batch_peers: Vec<(u64, Endpoint)> = results
                .iter()
                .filter(|(_, h, _)| h.is_some())
                .map(|(ep, _, ms)| (*ms, ep.clone()))
                .collect();
            batch_peers.sort_by_key(|(ms, _)| *ms);
            let batch_peers: Vec<Endpoint> = batch_peers.into_iter().map(|(_, ep)| ep).collect();

            // P4F-15 (finding 031): the run's own handle — taken from
            // the round's shared pool when one is warm (the dat is
            // unchanged on disk at the run's start: the run itself is
            // what grows it), so a quiet-tip run pays no re-read. The
            // run closes its handle (flush + checkpoint) at the end;
            // the pool reopens after, when the dat has grown anyway.
            let mut store = header_run_store(&self.store_dir, pre_window_base)?;
            // P3-B4-10 (PLAN §5.10): reorg across restarts — BEFORE
            // syncing, ask the connected peers where our stored tip
            // went (a fresh process's `TipState` cannot see an
            // invalidated block). A followed fork truncates the store;
            // the sync below then resumes from the truncated tip.
            // P7-S4: "only pre-headers" is judged by the store's own anchor
            // (a store older than this table's newest row has a real tip
            // below `cold_base`).
            let anchor = Self::store_anchor(
                cps_override.map(CheckpointTable::as_slice).unwrap_or(&[]),
                store.dat.base_height(),
            );
            let fork_base = anchor.map_or(cold_base, |a| a.min(cold_base));
            if let Some(fork) = self
                .resolve_fork(&probe_fetcher, &results, &mut store, fork_base, remaining)
                .await?
            {
                forked_at = Some(fork);
            }
            // Warm-window top-up (PLAN §5.4), idempotent across crashes:
            // the dat's records are contiguous from record 0, so a
            // partially seeded store resumes where it stopped. A dat
            // whose base is not the pre-window base (another run's layout)
            // is left untouched — the window then degenerates as in A5-1.
            let mut dbase = store.dat.base_height();
            if !pre_headers.is_empty() && dbase == pre_window_base {
                let target = pre_headers.len() as u64;
                let have = store
                    .dat
                    .tip_height()
                    .map_or(0, |t| (t - dbase + 1).min(target));
                for (i, hdr) in pre_headers.iter().enumerate().skip(have as usize) {
                    let h = store
                        .append(hdr)
                        .map_err(|e| LiveError::Store(format!("pre-header seed: {e}")))?;
                    let expect = dbase + i as u64;
                    if h != expect {
                        return Err(LiveError::Store(format!(
                            "pre-header seed wrote height {h}, expected {expect}"
                        )));
                    }
                }
            }
            // P5-FX-016f (PLAN §3.3): a base WITHOUT embedded pre-headers
            // (any cover-aware base except the newest checkpoint and
            // genesis) seeds its 60-header DGW window the same way: the
            // dat opened 60 records below the base (pre_window_base) is
            // filled with the fetched window (or rebuilt, when an older
            // layout has the anchor at record 0). Without it the first
            // diffbits gate above the base would fail closed to powLimit
            // (the F2 stall). Genesis keeps PLAN §3.3 rules 1–2.
            if pre_headers.is_empty() && cold_base > 0 {
                let changed = self
                    .seed_warm_window(
                        &mut store,
                        cps_override.map(CheckpointTable::as_slice).unwrap_or(&[]),
                        &batch_peers,
                        cold_base,
                        &ext_fetcher,
                        remaining,
                    )
                    .await?;
                if let Some(new_base) = changed {
                    eprintln!("live: pass {pass}: warm window in place (dat base {new_base})");
                    drop(store);
                    store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                        .take_store()
                        .map_err(|e| LiveError::Store(e.to_string()))?;
                    dbase = store.dat.base_height();
                }
            }
            // Fable 016 (D3): the configured cover-from height may sit
            // below the store's base — a restore needs history the store
            // never had. Extend the store down BEFORE the driver run
            // (the fork probe above never changes the base): checkpoint-
            // anchored fetch of `[a..b)` into a temp file, then an
            // atomic swap over the dat. A failed attempt leaves the
            // store untouched; its temp file lets the next pass resume
            // without re-fetching.
            if self.cover_from().is_some() && dbase > cold_base {
                match self
                    .extend_down(
                        &mut store,
                        cps_override,
                        &batch_peers,
                        cold_base,
                        &ext_fetcher,
                        remaining,
                    )
                    .await
                {
                    Ok(true) => {
                        eprintln!("live: pass {pass}: store extended down to base {cold_base}");
                        drop(store);
                        store = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                            .take_store()
                            .map_err(|e| LiveError::Store(e.to_string()))?;
                        dbase = store.dat.base_height();
                    }
                    Ok(false) => {}
                    Err(e) => eprintln!(
                        "live: pass {pass}: extension to {cold_base} not done this pass: {e}"
                    ),
                }
            }
            // P5-FX-RESTORE-R (F1/F2): the driver starts where the store
            // is anchored THIS pass — a fresh store at the cover-aware
            // base (0 = genesis), a just-extended store at the new lower
            // base, a store whose extension failed or didn't run at its
            // own base (the coverage gate keeps the scan refused, never
            // a BrokenLink); no cover-from: the chain's own mode from
            // resolve_base (regtest Base(0); mainnet's birthday mode —
            // unchanged). A freshly seeded store's tip sits below the
            // base (the pre-headers only) — the driver still cold-starts
            // from the base (it fetches and appends the base header as
            // the next record). Any other tip below the base keeps the
            // driver's ResumeBelowBase guard (foreign dat layout).
            let (driver_mode, resume_from) = Self::pass_driver(
                cps_override.map(CheckpointTable::as_slice).unwrap_or(&[]),
                self.cover_from(),
                dbase,
                store.dat.tip_height(),
                cold_base,
                mode,
            )?;
            let pre_tip = store.dat.tip_height().unwrap_or(0);

            let result = driver
                .run(
                    &mut store,
                    &batch_peers,
                    &tips,
                    &RunRequest {
                        cps_override,
                        mode: driver_mode,
                        resume_from,
                        // The absolute overall deadline (Fable F019): the
                        // driver honours it on its own; the loop's shrinking
                        // `remaining` only gates *starting* another pass.
                        deadline: Some(overall),
                    },
                )
                .await;

            // Apply bans (sync gate + audit-pool hook) to the address
            // book.
            if let Ok(report) = &result {
                for b in report.bans.entries() {
                    let _ = mgr.ban(&b.endpoint, b.reason, now);
                }
                if let Ok(mut rec) = self.ban_hook.recorded.lock() {
                    for (peer_str, _height) in rec.drain(..) {
                        if let Ok(ep) = Endpoint::parse(&peer_str) {
                            let _ = mgr.ban(&ep, BadData::InvalidPowTipWindow, now);
                        }
                    }
                }
                let _ = mgr.persist(now);
            }

            // The run closed the store; the tip is read back fresh.
            let cur_tip = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
                .with_store(|s| s.dat.tip_height().unwrap_or(0))
                .unwrap_or(0);
            match &result {
                Ok(report) => {
                    for w in &report.decision.warnings {
                        eprintln!("live: warning: {w}");
                    }
                    eprintln!(
                        "live: pass {pass}: tip={} target={} synced={} eta={:?}",
                        report.progress.height,
                        report.decision.target,
                        report.decision.synced,
                        report.progress.eta
                    );
                    if report.decision.synced {
                        return self.tip_from(
                            cur_tip,
                            forked_at,
                            tips.len(),
                            HeadersExit::Synced.agreed(self.chain),
                        );
                    }
                }
                Err(SyncError::Deadline) => {
                    eprintln!("live: pass {pass}: deadline inside the run");
                }
                Err(e) => return Err(LiveError::Sync(e.to_string())),
            }
            // No progress while sitting at the quorum target: caught up.
            // (A loopback-only cluster — one /16 — never reaches the
            // §5.13 synced verdict, so this is what stops the loop.)
            // P3-H4 (Fable F16): only regtest's exit is peer-agreed —
            // on mainnet a handful of peers' tips (possibly one) is not
            // agreement, and the tip reports `agreed: false`.
            // P4F-10 (Fable F015/F018): compare against the QUORUM target,
            // not the maximum announced — a lone liar announcing
            // `tip + 100` must not keep the loop spinning past the tip.
            let agreed_target = match &result {
                Ok(report) => report.decision.target,
                // Deadline inside the run: no report; re-derive the quorum
                // target from the handshaken tips at the current tip.
                Err(_) => TipAgreement::default().decide(&tips, cur_tip).target,
            };
            if cur_tip == pre_tip && cur_tip >= agreed_target.saturating_sub(2) {
                eprintln!(
                    "live: pass {pass}: no progress at {cur_tip} ({} peers, quorum target {agreed_target})",
                    tips.len()
                );
                return self.tip_from(
                    cur_tip,
                    forked_at,
                    tips.len(),
                    HeadersExit::NoProgress.agreed(self.chain),
                );
            }
        }

        let tip = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .with_store(|s| s.dat.tip_height().unwrap_or(0))
            .unwrap_or(0);
        if tip == 0 {
            return Err(LiveError::Sync(
                "no progress: no headers were stored".into(),
            ));
        }
        eprintln!("live: pass budget exhausted at tip {tip} (last pass saw {last_peers} peers)");
        self.tip_from(
            tip,
            forked_at,
            last_peers,
            HeadersExit::Budget.agreed(self.chain),
        )
    }

    /// The [`LiveTip`] for a stored tip height; `pow_verified_through` is
    /// the driver's honest mark (P3-H3), `forked_at` carries the pass that
    /// followed a peer-agreed reorg (P3-B4-10), `None` when no fork was
    /// found; `peers`/`agreed` report the exit's peer-agreement fact
    /// (P3-H4, Fable F16).
    fn tip_from(
        &self,
        height: u64,
        forked_at: Option<u64>,
        peers: usize,
        agreed: bool,
    ) -> Result<LiveTip, LiveError> {
        // P4F-15 (finding 031): read-only — the round's shared store
        // (stays warm in the pool for the next round).
        let mut lease = crate::live::shared_store::SharedStore::for_dir(&self.store_dir)
            .lease()
            .map_err(|e| LiveError::Store(e.to_string()))?;
        let store = lease
            .store_mut()
            .ok_or_else(|| LiveError::Store("pool produced no store".to_string()))?;
        let hash = store
            .read_header(height)
            .ok_or_else(|| LiveError::Store(format!("no stored header at tip {height}")))?
            .hash();
        // Honest bound (P3-H3): the run's driver persisted the highest
        // fully PoW-verified height; it can sit below the tip when the
        // drain left audits unfinished (the next run re-audits them).
        // Absent (a store that predates P3-H3) reads as the checkpoint
        // floor, as P3-H3 defined it — headers at or below the newest
        // checkpoint count as verified (the checkpoint table's job), so
        // the floor is `height.min(newest_checkpoint_height)`, the
        // driver's own floor term.
        let pow_verified_through = headers_dat::get_meta(store.db(), "pow_audited_through")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(self.net.newest_checkpoint_height)
            .min(height);
        if pow_verified_through < height {
            eprintln!("live: pow verified through {pow_verified_through} of tip {height}");
        }
        // P6-X52b (X34 review C4): the test of `extension_pending`, on
        // the store this pass leaves behind.
        let extension_pending = self
            .cover_from()
            .and_then(|cover| self.cold_base_for(Some(cover)))
            .is_some_and(|cold_base| store.dat.base_height() > cold_base);
        Ok(LiveTip {
            height,
            hash,
            pow_verified_through,
            forked_at,
            peers,
            agreed,
            extension_pending,
            extension_progressed: self.extension_progressed.load(Ordering::Acquire),
        })
    }
}

/// Fable 016 (D3): the newest embedded mainnet checkpoint at or below
/// time `at` (unix seconds). A restore with birthday `B` needs the
/// checkpoint at or below `B − 1 day` covered before it may scan from
/// `B`; a created wallet's `scan_from` is the checkpoint at or below
/// `now − 1 day` — exactly where the live side's cold store starts
/// (`base_at` with `None`), so a fresh wallet's first scan is fully
/// covered. Regtest has no table: genesis (`0`). `None` when the
/// embedded table fails to load.
#[must_use]
pub fn checkpoint_at_or_below(chain: Chain, at: u64) -> Option<u64> {
    match chain {
        Chain::Regtest => Some(0),
        Chain::Mainnet => {
            let rows = LiveNet::mainnet_rows().ok()?;
            rows.iter()
                .filter(|c| u64::from(c.time) <= at)
                .map(|c| c.height)
                .max()
        }
    }
}

/// One concurrent handshake pass, collected in **completion order**
/// (P4-G-F3; the fix for R2's non-blocking note on F2 — awaiting the
/// spawned handles in seed order made "the 8th answer" mean "the 8th seed
/// in the list", so a dead or slow seed among the first eight held the
/// whole pass for its connect + handshake timeouts).
///
/// Grace (P4-G-F2 decision 3): once enough successful handshakes have
/// arrived (a failure does not count — it is the absence of an answer),
/// the rest get a shared 2 s grace; when it runs out the pass goes on
/// without them — their tasks keep running in the background and any late
/// result is discarded. The threshold is `min(8, total - 1)`: on a pool
/// bigger than 8 that is the 8th success, but a single dead peer caps an
/// 8-endpoint pass at 7 successes, so the threshold drops to "all but one
/// have answered" and the lone straggler gets the grace instead of holding
/// the pass for its full connect timeout (P4-G-F12). Below the threshold
/// the pass ends when every task has finished.
///
/// Each handle resolves to (endpoint, announced height — `None` when the
/// handshake failed, wall ms). Each task owns its failure logging; `label`
/// is the log prefix (`"live"`, `"sync_probe"`).
pub async fn handshake_grace_pass(
    label: &str,
    handles: Vec<tokio::task::JoinHandle<(Endpoint, Option<u64>, u64)>>,
) -> Vec<(Endpoint, Option<u64>, u64)> {
    const ANSWERS_BEFORE_GRACE: usize = 8;
    const GRACE: Duration = Duration::from_secs(2);
    // Results flow through a channel so the collector sees them in
    // completion order (a JoinSet cannot adopt externally spawned handles,
    // and the `futures` crate is not on the deps-allowlist). A forwarder
    // per handle also turns a task panic into a reported error, so no
    // well-behaved or panicking task can strand the pass.
    let total = handles.len();
    // P4-G-F12: a straggler (dead or just slow) must not hold the pass for its
    // full connect timeout once enough peers have answered. On a pool of
    // `total` endpoints the grace therefore arms at the
    // `ANSWERS_BEFORE_GRACE`-th success, or earlier — at "all but one have
    // answered" (`total - 1`) — so a dead peer among a small pool (8
    // endpoints, one dead → only 7 can succeed) cannot stall the pass for its
    // whole 10 s connect budget.
    let grace_at = ANSWERS_BEFORE_GRACE.min(total.saturating_sub(1));
    let (tx, mut rx) =
        tokio::sync::mpsc::unbounded_channel::<Result<(Endpoint, Option<u64>, u64), String>>();
    for handle in handles {
        let tx = tx.clone();
        tokio::spawn(async move {
            let res = handle.await.map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
    }
    drop(tx); // the forwarders' clones keep the channel open until they finish
    let mut out = Vec::with_capacity(total);
    let mut succeeded = 0usize;
    let mut grace: Option<Instant> = None;
    let mut done = 0usize;
    loop {
        let recv = rx.recv();
        let item = match grace {
            // The grace has run out: stop waiting on the stragglers.
            Some(g) if g <= Instant::now() => break,
            Some(g) => tokio::select! {
                m = recv => Some(m),
                _ = tokio::time::sleep(g - Instant::now()) => None,
            },
            None => Some(recv.await),
        };
        let msg = match item {
            Some(m) => m,
            None => break, // grace ran out while the last message was pending
        };
        match msg {
            Some(Ok((ep, height, ms))) => {
                if height.is_some() {
                    succeeded += 1;
                    if succeeded >= grace_at && grace.is_none() {
                        grace = Some(Instant::now() + GRACE);
                    }
                } else {
                    eprintln!("{label}: {ep}: handshake failed (see the worker's log line)");
                }
                out.push((ep, height, ms));
            }
            Some(Err(join_err)) => {
                eprintln!("{label}: a handshake task did not finish: {join_err}");
            }
            None => break, // every forwarder finished
        }
        done += 1;
        if done >= total {
            break;
        }
    }
    out
}

/// P6-X107: a handshake round that dials more candidates than it keeps
/// ([`DIALS_PER_MISSING_PEER`]), in completion order like
/// [`handshake_grace_pass`]. `want` peers end it at once, with no grace;
/// `have` of them are known already (a cached probe's). The tasks still
/// running then are aborted.
///
/// It never takes longer than the round of the first `first` candidates
/// alone would have, plus half a second: the 2 s grace arms when all but one
/// of the wanted peers have answered (the old rule's 7 of 8), and the pass
/// ends half a second after the first `first` candidates have all settled
/// with at least one answer. With no answer at all it waits for every task.
/// With no more candidates than `first` it IS [`handshake_grace_pass`] (a
/// small pool, the regtest harness).
async fn handshake_fill_pass(
    label: &str,
    handles: Vec<tokio::task::JoinHandle<(Endpoint, Option<u64>, u64)>>,
    want: usize,
    first: usize,
    have: usize,
) -> Vec<(Endpoint, Option<u64>, u64)> {
    const GRACE: Duration = Duration::from_secs(2);
    const SETTLED_GRACE: Duration = Duration::from_millis(500);
    if handles.len() <= first {
        return handshake_grace_pass(label, handles).await;
    }
    let aborts: Vec<tokio::task::AbortHandle> = handles.iter().map(|h| h.abort_handle()).collect();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    for (i, handle) in handles.into_iter().enumerate() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = tx.send((i, handle.await));
        });
    }
    drop(tx); // the forwarders' clones keep the channel open until they finish
    let mut out = Vec::new();
    let mut up = have;
    let mut first_open = first;
    let mut grace: Option<tokio::time::Instant> = None;
    let mut settled_grace = None;
    while up < want {
        let end = [grace, settled_grace].into_iter().flatten().min();
        let item = match end {
            Some(at) => tokio::select! {
                biased;
                m = rx.recv() => m,
                () = tokio::time::sleep_until(at) => break,
            },
            None => rx.recv().await,
        };
        let Some((i, settled)) = item else {
            break; // every forwarder finished
        };
        match settled {
            Ok((ep, height, ms)) => {
                match height {
                    Some(_) => up += 1,
                    None => {
                        eprintln!("{label}: {ep}: handshake failed (see the worker's log line)");
                    }
                }
                out.push((ep, height, ms));
            }
            Err(e) => eprintln!("{label}: a handshake task did not finish: {e}"),
        }
        if i < first {
            first_open -= 1;
        }
        let now = tokio::time::Instant::now();
        if grace.is_none() && up > 0 && up + 1 >= want {
            grace = Some(now + GRACE);
        }
        if settled_grace.is_none() && up > 0 && first_open == 0 {
            settled_grace = Some(now + SETTLED_GRACE);
        }
    }
    for task in aborts {
        task.abort();
    }
    out
}

/// Handshake the ordered endpoint list concurrently; return (endpoint,
/// announced height, per-peer wall ms). A failed handshake yields
/// `height = None`.
///
/// `proxy` routes every connect (P4F-12): a proxy failure is a failed
/// handshake for that peer, never a direct fallback.
///
/// Completion-order grace semantics: see [`handshake_grace_pass`] (shared
/// with sync_probe's `handshake_all` — P4-G-F3).
async fn handshake_all(
    params: &Params,
    eps: &[Endpoint],
    proxy: Proxy,
) -> Vec<(Endpoint, Option<u64>, u64)> {
    handshake_grace_pass("live", spawn_handshakes(params, eps, proxy)).await
}

/// P6-X107: [`handshake_all`] over more candidates than the round keeps —
/// see [`handshake_fill_pass`].
async fn handshake_fill(
    params: &Params,
    eps: &[Endpoint],
    proxy: Proxy,
    want: usize,
    first: usize,
    have: usize,
) -> Vec<(Endpoint, Option<u64>, u64)> {
    if have >= want {
        return Vec::new();
    }
    let handles = spawn_handshakes(params, eps, proxy);
    handshake_fill_pass("live", handles, want, first, have).await
}

/// Spawn one handshake task per endpoint.
fn spawn_handshakes(
    params: &Params,
    eps: &[Endpoint],
    proxy: Proxy,
) -> Vec<tokio::task::JoinHandle<(Endpoint, Option<u64>, u64)>> {
    let cfg = HandshakeConfig::from_params(params);
    eps.iter()
        .map(|ep| {
            let ep = ep.clone();
            let cfg = cfg.clone();
            tokio::spawn(async move {
                let t0 = Instant::now();
                let result = async {
                    let transport = connect(&ep, proxy, CONNECT_TIMEOUT).await?;
                    let mut hs = Handshake::new(transport, cfg);
                    let info = hs.start(CONNECT_TIMEOUT).await?;
                    Ok::<_, HandshakeError>(info)
                }
                .await;
                let ms = t0.elapsed().as_millis() as u64;
                let height = match result {
                    Ok(info) => Some(info.starting_height.map(|h| h.max(0) as u64).unwrap_or(0)),
                    Err(err) => {
                        eprintln!("live: {ep}: {err}");
                        None
                    }
                };
                (ep, height, ms)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::block::BlockHash;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// P6-X45c fix round (X45c review C3). A pass resumes at 2001
    /// records with only hostile peers: an unlinked first header takes
    /// it back to 1, a good batch brings the same 2000 headers again,
    /// then the stall cap ends it. The pass ends where it started, so it
    /// reports no progress. Before, the count was held against the
    /// fewest records of the pass (1), the re-fetch counted, and the
    /// pacing stayed at its short interval.
    #[test]
    fn x45c_headers_fetched_again_after_a_rewind_are_no_progress() {
        let flag = AtomicBool::new(false);
        let count = ExtensionCount::new(2001, &flag);
        count.rewound(1);
        assert!(!flag.load(Ordering::Acquire));
        count.appended(2000);
        assert!(
            !flag.load(Ordering::Acquire),
            "2001 records again: where the pass started"
        );
        // The next batch passes the opening count: progress.
        count.appended(2000);
        assert!(flag.load(Ordering::Acquire));
        // Taken back and fetched again up to where the pass passed:
        // above the opening count is progress again (P6-X82, X45c-d1
        // review C3 — the pass's forged-record peak no longer shadows
        // the honest re-fetch).
        count.rewound(1);
        assert!(!flag.load(Ordering::Acquire), "a rewind clears it");
        count.appended(2000);
        assert!(
            !flag.load(Ordering::Acquire),
            "2001 again: where the pass started"
        );
        count.appended(2000);
        assert!(flag.load(Ordering::Acquire), "4001: above the opening 2001");
        // A plain pass (no rewind) progresses with its first batch.
        let flag = AtomicBool::new(false);
        let count = ExtensionCount::new(0, &flag);
        count.appended(1);
        assert!(flag.load(Ordering::Acquire));
    }

    /// P6-X82 (X45c-d1 review C3). A forged prefix pushes the file past
    /// the honest total (8001 records), a bad batch takes it back to the
    /// single anchor, and the honest refetch ends at 6001 records: below
    /// the forged peak, above the OPENING count. The pass got somewhere
    /// — it must report progress (the peak held it at "none").
    #[test]
    fn x82_forged_records_then_a_rewind_report_progress_at_the_opening_gain() {
        let flag = AtomicBool::new(false);
        let count = ExtensionCount::new(1, &flag);
        count.appended(8000);
        assert!(flag.load(Ordering::Acquire), "8001 > the opening 1");
        count.rewound(1);
        assert!(!flag.load(Ordering::Acquire), "the rewind clears it");
        count.appended(6000);
        assert!(
            flag.load(Ordering::Acquire),
            "6001 > the opening 1: progress (below the forged peak 8001)"
        );
    }

    /// P6-X60: a header extension used to run for minutes with nothing
    /// to show (the import screen sat at "Importing… starting"). A shown
    /// count publishes `(records, total)` as it moves, tells the observer
    /// each time, and clears when the pass ends. A count nobody shows
    /// (the test above) publishes nothing.
    #[test]
    fn x60_a_shown_extension_count_publishes_its_progress() {
        static HEARD: AtomicUsize = AtomicUsize::new(0);
        set_extension_observer(Some(Arc::new(|| {
            HEARD.fetch_add(1, Ordering::SeqCst);
        })));
        let flag = AtomicBool::new(false);
        {
            let count = ExtensionCount::new(100, &flag).shown(5000);
            assert_eq!(header_extension_progress(), Some((100, 5000)));
            count.appended(2000);
            assert_eq!(header_extension_progress(), Some((2100, 5000)));
            count.rewound(1);
            assert_eq!(header_extension_progress(), Some((1, 5000)));
        }
        assert_eq!(header_extension_progress(), None, "the pass ended");
        assert_eq!(
            HEARD.load(Ordering::SeqCst),
            4,
            "start, append, rewind, end"
        );
        set_extension_observer(None);
        let count = ExtensionCount::new(0, &flag);
        count.appended(1);
        drop(count);
        assert_eq!(header_extension_progress(), None);
        assert_eq!(HEARD.load(Ordering::SeqCst), 4);
    }

    /// P3-G-F1 regression: a fresh mainnet store cold-opens at the newest
    /// checkpoint (base ≈ 1,459,940) while mainnet's live ChainLock sits
    /// at 1,122,354 — the guard window `1122346..=1122354` is not stored,
    /// so the wallet runs in no-ChainLock mode instead of erroring on
    /// `no stored header at 1122346`.
    #[test]
    fn guard_chain_stored_fresh_wallet_lock_below_base() {
        assert!(!guard_chain_stored(1_122_354, 8, 1_459_940, 1_463_932));
    }

    /// The window's bottom edge exactly at the store base is stored.
    #[test]
    fn guard_chain_stored_window_bottom_at_base() {
        assert!(guard_chain_stored(1_122_354, 8, 1_122_346, 1_463_932));
    }

    /// A lock at the store tip pins; one above it does not.
    #[test]
    fn guard_chain_stored_at_and_above_tip() {
        assert!(guard_chain_stored(1_463_932, 8, 1_122_346, 1_463_932));
        assert!(!guard_chain_stored(1_463_933, 8, 1_122_346, 1_463_932));
    }

    /// A clsig below the sign-height offset never pins.
    #[test]
    fn guard_chain_stored_below_offset() {
        assert!(!guard_chain_stored(7, 8, 0, 1_463_932));
    }

    /// P5-FX-016f (item 4): the fresh-directory probe shape — no store
    /// yet (`MissingStore`), or a store whose checkpoint table is not
    /// seeded yet (`Uninitialised`, P6-X82: its own variant now) — skips
    /// silently; every other error still logs.
    #[test]
    fn smartnode_probe_skip_fresh_dir_shapes() {
        use shared_store::ShareError;
        assert!(smartnode_probe_skip(&ShareError::MissingStore(
            PathBuf::from("/x")
        )));
        assert!(smartnode_probe_skip(&ShareError::Uninitialised(
            PathBuf::from("/x")
        )));
        assert!(!smartnode_probe_skip(&ShareError::Other(
            "hash mismatch for Core checkpoint".to_string()
        )));
        assert!(!smartnode_probe_skip(&ShareError::Other(
            "disk full".to_string()
        )));
    }

    /// P6-X82 (X45d review C2): the header run cold-opens only an
    /// UNINITIALISED store. A fresh directory (no `chain.sqlite`) and a
    /// store with no checkpoint rows both get the cold open; a store
    /// whose open fails any OTHER way (here: a dropped `meta` table, a
    /// SQL error) is surfaced — and never cold-opened over, which would
    /// have overwritten the damaged store.
    #[test]
    fn x82_the_header_run_cold_opens_only_an_uninitialised_store() {
        use crate::store::Store;
        let tmp =
            std::env::temp_dir().join(format!("rl-x82-header-run-store-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let fresh = tmp.join("fresh");
        let seeded = tmp.join("seeded");
        let damaged = tmp.join("damaged");
        let _ = std::fs::create_dir_all(&fresh);
        let _ = std::fs::create_dir_all(&seeded);
        let _ = std::fs::create_dir_all(&damaged);

        // 1. Fresh dir: no `chain.sqlite` at all — the cold open runs
        // and seeds the checkpoint rows + base.
        let store = header_run_store(&fresh, 100).expect("fresh dir cold-opens");
        assert_eq!(base_of(&store), 100);
        drop(store);

        // 2. A store with rows: the pool opens it warm — no cold open
        // needed, nothing re-seeded.
        {
            let s = Store::open_cold(&seeded, 100).expect("seed the warm dir");
            drop(s);
        }
        let store = header_run_store(&seeded, 100).expect("seeded store opens warm");
        assert_eq!(base_of(&store), 100);
        drop(store);

        // 3. A damaged store: the meta table is dropped, so `Store::open`
        // fails with a SQL error — not an uninitialised shape. The
        // header run must surface it, NOT cold-open over the damage.
        {
            let store = Store::open_cold(&damaged, 100).expect("seed the damaged dir first");
            store
                .db()
                .execute("DROP TABLE meta", ())
                .expect("damage the store");
        }
        let err = header_run_store(&damaged, 200).expect_err("a SQL error is surfaced");
        match err {
            LiveError::Store(msg) => assert!(!msg.is_empty()),
            other => panic!("expected the store error to surface as a store error, got {other:?}"),
        }
        // The cold open must NOT have repaired/overwritten the damage:
        // a plain open of the same directory still fails the same way.
        assert!(Store::open(&damaged).is_err());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// P6-X100 (G1 guard): a store that HOLDS RECORDS is never reseeded —
    /// whatever its base. A foreign base (the store extended down, or the
    /// pass targets another checkpoint) resumes from wherever the store
    /// stands; a cold open there would discard the records. The one
    /// exception is the lost-dat shape — an EMPTY dat at a base that is
    /// not the run's base (pinned end-to-end by
    /// `warm_window::a_pending_marker_with_a_lost_dat_reseeds_at_the_run_base`).
    #[test]
    fn x100_a_store_with_records_at_a_foreign_base_is_not_reseeded() {
        let dir = headers_store("x100-guard", 3);
        let base = MAINNET.newest_checkpoint_height;

        // 1. Records at a foreign base: the pass's cold base is another
        // checkpoint — the store is returned as-is, records intact.
        let store = header_run_store(&dir, base + 10).expect("the store opens warm");
        assert_eq!(base_of(&store), base, "the store keeps its own base");
        assert_eq!(store.dat.len(), 3, "the records are untouched");
        drop(store);

        // 2. The empty side of the same rule: the dat is lost, the open
        // recreates it empty at the old base — a different cold base now
        // cold-opens at the run's base (the run's window seed refills it).
        std::fs::remove_file(dir.join("headers.dat")).expect("lose the dat");
        let store = header_run_store(&dir, base + 10).expect("the lost-dat store opens");
        assert_eq!(
            base_of(&store),
            base + 10,
            "an empty dat at a foreign base cold-opens at the run's base"
        );
        assert_eq!(store.dat.len(), 0);
        drop(store);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The store's persisted base (the test's stand-in for a base
    /// accessor; `Store` exposes no getter).
    fn base_of(store: &crate::store::Store) -> u64 {
        let v = store
            .db()
            .query_row(
                "SELECT value FROM meta WHERE key = 'base_height'",
                (),
                |r| r.get::<_, String>(0),
            )
            .expect("base_height row");
        v.parse().expect("numeric base")
    }

    /// `height` is `Some(h)` only when the lock is live — an unverified
    /// (possibly forged) clsig must not carry the ledger's `cl_ok` pin.
    #[test]
    fn pinned_height_live_only() {
        assert_eq!(pinned_height(1_122_354, true), Some(1_122_354));
        assert_eq!(pinned_height(1_122_354, false), None);
    }

    /// A fresh chain dir holding three fixture headers at
    /// `base..=base + 2`, with `base` the newest mainnet checkpoint — the
    /// shape of a fresh wallet's store (P3-H3-F1).
    fn three_header_store(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rl-spv-live-tipfrom-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let base = MAINNET.newest_checkpoint_height;
        let mut store = Store::open_cold(&dir, base).unwrap();
        let mut prev = BlockHash::ZERO;
        for _ in 0..3 {
            let hdr = BlockHeader {
                version: 0x04,
                prev_block: prev,
                merkle_root: BlockHash::ZERO,
                time: 1_700_000_000,
                bits: 0x2000_ffff,
                nonce: 0,
            };
            prev = hdr.hash();
            store.append(&hdr).unwrap();
        }
        store.close().unwrap();
        dir
    }

    /// A fresh chain dir holding `n` fixture headers at
    /// `base..=base + n − 1`, with `base` the newest mainnet checkpoint.
    fn headers_store(tag: &str, n: u64) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rl-spv-live-fork-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let base = MAINNET.newest_checkpoint_height;
        let mut store = Store::open_cold(&dir, base).unwrap();
        let mut prev = BlockHash::ZERO;
        for _ in 0..n {
            let hdr = BlockHeader {
                version: 0x04,
                prev_block: prev,
                merkle_root: BlockHash::ZERO,
                time: 1_700_000_000,
                bits: 0x2000_ffff,
                nonce: 0,
            };
            prev = hdr.hash();
            store.append(&hdr).unwrap();
        }
        store.close().unwrap();
        dir
    }

    /// P4F-11 (Fable F016): an empty reply is never a vote — not for a
    /// peer below our tip (the old code read that as `Fork(peer_height)`,
    /// a free fork vote with no header), not at our tip (the old code
    /// read `Extends`), and not above it.
    #[test]
    fn empty_reply_casts_no_vote() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("empty");
        let mut store = Store::open(&dir).unwrap();
        let tip = base + 2;
        for peer_height in [base + 1, tip, tip + 5] {
            assert_eq!(
                classify_peer_reply(&[], peer_height, tip, base, &mut store),
                PeerForkVote::Unknown,
                "empty reply from a peer at {peer_height} (tip {tip}) must cast no vote"
            );
        }
    }

    /// P4F-11: a fork whose point sits BETWEEN locator hashes (the
    /// reply's first header is still shared) names its fork point via
    /// the upward reply walk — the old first-header-only comparison read
    /// this as `Extends` and the branch was never followed, even with
    /// more work. Store: S0..S6 at base..base+6 (locator from tip
    /// base+6: base+6, base+5, base+3, base). Branch: shares S0..S4,
    /// diverges at base+5 — the reply is [S4 (shared), B5′, B6′].
    #[test]
    fn reply_walk_names_a_fork_between_locator_gaps() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = headers_store("gap", 7);
        let mut store = Store::open(&dir).unwrap();
        let tip = base + 6;
        let s4 = store.read_header(base + 4).unwrap();
        let s5 = store.read_header(base + 5).unwrap(); // kept only for its parent link
        let b5 = BlockHeader {
            nonce: 1,
            prev_block: s4.hash(),
            ..s5
        };
        let b6 = BlockHeader {
            nonce: 2,
            prev_block: b5.hash(),
            ..s5
        };
        assert_eq!(
            classify_peer_reply(&[b5, b6], tip, tip, base, &mut store),
            PeerForkVote::Fork(base + 4),
            "a shared first header must not hide the divergence two headers later"
        );
    }

    /// P6-WALK0 (seen in a ui-shots run, 11-20): on a store that starts at
    /// height 0 (regtest: no checkpoint, `base` 0), a reply whose parent
    /// matches no stored header walked down to 0 and then subtracted past
    /// it, panicking the spv-pump thread in debug builds. A peer's stale
    /// handshake height can start the walk below the header the reply
    /// builds on. It casts no vote.
    #[test]
    fn a_reply_matching_nothing_down_to_height_0_casts_no_vote() {
        let dir = std::env::temp_dir().join(format!("rl-spv-live-walk0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open_cold(&dir, 0).unwrap();
        let mut prev = BlockHash::ZERO;
        for _ in 0..3 {
            let hdr = BlockHeader {
                version: 0x04,
                prev_block: prev,
                merkle_root: BlockHash::ZERO,
                time: 1_700_000_000,
                bits: 0x2000_ffff,
                nonce: 0,
            };
            prev = hdr.hash();
            store.append(&hdr).unwrap();
        }
        let elsewhere = BlockHeader {
            version: 0x04,
            prev_block: BlockHash::ZERO,
            merkle_root: BlockHash::ZERO,
            time: 1_700_000_000,
            bits: 0x2000_ffff,
            nonce: 99,
        };
        let stranger = BlockHeader {
            prev_block: elsewhere.hash(),
            ..elsewhere
        };
        assert_eq!(
            classify_peer_reply(&[stranger], 2, 2, 0, &mut store),
            PeerForkVote::Unknown,
            "no stored parent down to height 0: no vote, no panic"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer merely BEHIND us on our own chain (its reply is fully
    /// shared with the store) extends us — no fork.
    #[test]
    fn behind_peer_on_our_chain_is_extends() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = headers_store("behind", 7);
        let mut store = Store::open(&dir).unwrap();
        let tip = base + 6;
        let s4 = store.read_header(base + 4).unwrap();
        assert_eq!(
            classify_peer_reply(&[s4], base + 4, tip, base, &mut store),
            PeerForkVote::Extends
        );
    }

    /// P4F-11 (decision 2): the headerless `invalidateblock` shape —
    /// quorum of serving peers below our tip, none at or above it: roll
    /// back to the HIGHEST quorum height. A peer at our tip vetoes;
    /// one quorum short never rolls back; the ChainLock floor holds;
    /// regtest's single /16 counts peers, not subnets.
    #[test]
    fn rollback_quorum_rules() {
        let tip = 100u64;
        let h = 95u64;
        let ep = |s: &str| Endpoint::parse(s).unwrap();
        let p1 = ep("1.2.3.4:8333");
        let p2 = ep("9.8.7.6:8333");
        let p3 = ep("1.2.9.9:8333"); // same /16 as p1
        let res = vec![(p1.clone(), Some(h), 0u64), (p2.clone(), Some(h), 0)];

        // Mainnet: two /16s below the tip, nobody at or above it.
        assert_eq!(rollback_below_tip(&res, tip, None, Chain::Mainnet), Some(h));
        // A peer AT our tip vetoes: the stored tip still exists.
        let veto = vec![
            (p1.clone(), Some(h), 0u64),
            (p2.clone(), Some(h), 0),
            (ep("5.6.7.8:8333"), Some(tip), 0),
        ];
        assert_eq!(rollback_below_tip(&veto, tip, None, Chain::Mainnet), None);
        // Same /16 twice: no quorum on mainnet...
        let same16 = vec![(p1.clone(), Some(h), 0u64), (p3.clone(), Some(h), 0)];
        assert_eq!(rollback_below_tip(&same16, tip, None, Chain::Mainnet), None);
        // ...but regtest is ONE /16: two peers suffice.
        assert_eq!(
            rollback_below_tip(&same16, tip, None, Chain::Regtest),
            Some(h)
        );
        // The ChainLock floor: nothing strictly below it reorgs (a
        // rollback AT the lock height keeps the locked block — the same
        // boundary as `fold_fork_votes`).
        assert_eq!(
            rollback_below_tip(&res, tip, Some(96), Chain::Mainnet),
            None
        );
        assert_eq!(
            rollback_below_tip(&res, tip, Some(95), Chain::Mainnet),
            Some(h)
        );
        // Two quorum heights: the highest wins.
        let both = vec![
            (p1.clone(), Some(90), 0u64),
            (p2.clone(), Some(90), 0),
            (p1.clone(), Some(95), 0),
            (p2.clone(), Some(95), 0),
        ];
        assert_eq!(
            rollback_below_tip(&both, tip, None, Chain::Mainnet),
            Some(95)
        );
        // Unannounced peers serve nothing: they cast no vote either way.
        let silent = vec![(p1.clone(), Some(h), 0u64), (p2.clone(), None, 0)];
        assert_eq!(rollback_below_tip(&silent, tip, None, Chain::Mainnet), None);
    }

    /// P4F-11 (PLAN §5.10): "more work" is STRICT — equal or lesser
    /// chainwork above the fork point never reorgs.
    #[test]
    fn branch_work_is_strictly_more() {
        let lo = BlockHeader {
            version: 0x04,
            prev_block: BlockHash::ZERO,
            merkle_root: BlockHash::ZERO,
            time: 1_700_000_000,
            bits: 0x2000_ffff, // easy (regtest-like)
            nonce: 0,
        };
        let hi = BlockHeader {
            bits: 0x1d00_ffff, // hard — more work per block
            ..lo
        };
        let two_lo = vec![lo, lo];
        assert!(
            !branch_work_exceeds(&two_lo, &[hi]),
            "two easy blocks cannot out-work one hard block"
        );
        assert!(
            branch_work_exceeds(&[hi], &[lo]),
            "one hard block out-works one easy block"
        );
        assert!(
            !branch_work_exceeds(&two_lo, &two_lo),
            "equal work never reorgs (strict comparison)"
        );
    }

    /// P4F-11 (decision 2): a follow to the same height re-truncates
    /// only with a NEW first header.
    #[test]
    fn follow_guard_requires_new_headers() {
        let a = Hash256::ZERO;
        let b = Hash256::from_stored([1u8; 32]);
        assert!(should_follow_again(None, 100, a));
        assert!(!should_follow_again(Some((100, a)), 100, a));
        assert!(
            should_follow_again(Some((100, a)), 100, b),
            "a new first header at the same height re-follows"
        );
        assert!(
            should_follow_again(Some((100, a)), 99, a),
            "a different height re-follows"
        );
    }

    /// P3-H3-F1 (finding 1): `tip_from` must report the driver's persisted
    /// audit mark, not the tip. A store whose mark sits below the tip (a
    /// drain that left audits unfinished) must say so — reverting
    /// `tip_from` to claim the tip passes every other test, so this pins
    /// the read itself.
    #[test]
    fn tip_from_reports_persisted_mark_below_tip() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("mark");
        let tip = base + 2;
        // The previous run's mark: its drain left the tip header's audit
        // unfinished, so the persisted mark sits one below the tip.
        let mut store = Store::open(&dir).unwrap();
        headers_dat::set_meta(store.db(), "pow_audited_through", &(base + 1).to_string()).unwrap();
        store.close().unwrap();
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        let t = net.tip_from(tip, None, 3, true).unwrap();
        assert_eq!(t.height, tip);
        assert_eq!(
            t.pow_verified_through,
            base + 1,
            "the persisted mark — not the tip"
        );
        assert!(t.pow_verified_through < t.height);
        assert_eq!(t.peers, 3);
        assert!(t.agreed);
    }

    /// P3-H3-F1 (finding 1, second case): a store without the mark (one
    /// that predates P3-H3) reads as the checkpoint floor P3-H3 defined —
    /// `min(tip, newest_checkpoint_height)` — not 0: headers at or below
    /// the checkpoint count as verified, the checkpoint table's job.
    #[test]
    fn tip_from_without_mark_reads_checkpoint_floor() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("floor");
        let tip = base + 2;
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        let t = net.tip_from(tip, None, 3, true).unwrap();
        assert_eq!(t.height, tip);
        assert_eq!(
            t.pow_verified_through, base,
            "no mark: the checkpoint floor ({base}), not 0"
        );
        assert!(
            t.pow_verified_through < t.height,
            "the floor sits below the tip"
        );
        assert_eq!(t.peers, 3);
        assert!(t.agreed);
    }

    /// P6-X34: a scan start below the store's base is refused before a
    /// single peer is dialed — never raised to the base. The old clamp
    /// scanned `[base ..= tip]`, called the scan done, and every payment
    /// below the base was lost without a word (an import of a
    /// 3.5M RTM address showed 466k). Red on 8f82d230: the clamp goes on
    /// to dial the (unroutable) peer and fails with a peer error instead.
    #[test]
    fn scan_below_the_store_base_is_refused_not_clamped() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("x34-refuse");
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        let mut watch = WatchSet::default();
        watch.hash160s.push(Hash160::from_stored([7u8; 20]));
        let err = match net.scan_batch(&watch, 1) {
            Ok(b) => panic!(
                "a scan from 1 on a store based at {base} must be refused, got scanned={}",
                b.scanned
            ),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("below the stored headers") && err.contains(&base.to_string()),
            "the refusal names the base, got: {err}"
        );
        // A covered start passes the check. Asked of the check itself:
        // `scan_batch` would go on to dial the peers.
        assert!(LiveNet::refuse_below_base(base, base).is_ok());
        assert!(LiveNet::refuse_below_base(base + 1, base).is_ok());
        assert!(LiveNet::refuse_below_base(base - 1, base).is_err());
        // The steady round's "don't even ask" check (review C3).
        assert!(net.below_base(1) && net.below_base(base - 1));
        assert!(!net.below_base(base), "the base itself is stored");
        assert!(
            !net.below_base(base + 3),
            "one past the tip is not below the base"
        );
        // A start past the tip is nothing to scan, not a refusal.
        let past = net.scan_batch(&watch, base + 3).expect("nothing to scan");
        assert!(past.done && past.events.is_empty());
    }

    /// P6-X34: the steady round's "is there header work below the base"
    /// question — only a cover that resolves below the store's base.
    #[test]
    fn extension_pending_only_for_a_cover_below_the_base() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("x34-pending");
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        assert!(
            !net.extension_pending(),
            "no cover asked: nothing to extend"
        );
        net.set_cover_from(base + 1);
        assert!(!net.extension_pending(), "a cover at the base is held");
        net.set_cover_from(1);
        assert!(
            net.extension_pending(),
            "a full-history cover resolves to genesis, below base {base}"
        );
        net.set_cover_from(base - 1);
        assert!(
            net.extension_pending(),
            "a cover just under the base resolves to an older checkpoint"
        );
        let empty = std::env::temp_dir().join(format!("rl-spv-x34-nostore-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let cold = LiveNet::new(
            Chain::Mainnet,
            &empty,
            vec![("10.9.0.1".into(), 10226)],
            None,
        )
        .unwrap();
        cold.set_cover_from(1);
        assert!(
            !cold.extension_pending(),
            "no store yet: the cold pass handles it"
        );
    }

    /// P6-X52b (X34 review C4): the embedded checkpoint table is parsed
    /// and validated once per process: every call hands out the same
    /// rows. Before this, `extension_pending` (asked on every quiet round,
    /// for every wallet) parsed the 56 KB of JSON each time.
    #[test]
    fn x52b_mainnet_rows_are_parsed_once() {
        let a = LiveNet::mainnet_rows().expect("embedded mainnet table");
        let b = LiveNet::mainnet_rows().expect("embedded mainnet table");
        assert!(!a.is_empty());
        assert!(std::ptr::eq(a, b), "the cached rows, not a second parse");
        assert!(
            a.iter()
                .any(|c| c.height == MAINNET.newest_checkpoint_height),
            "the table the params were generated from"
        );
    }

    /// P6-X52b (X34 review C4): the tip a header pass returns says whether
    /// a downward extension is still owed (the test of
    /// `extension_pending`, on the store the pass leaves) and whether this
    /// pass stored part of it. A failed extension is only logged inside
    /// the pass, so these two facts are how the steady round learns of it.
    #[test]
    fn x52b_tip_reports_a_pending_extension_and_its_progress() {
        let base = MAINNET.newest_checkpoint_height;
        let dir = three_header_store("x52b-tip");
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        let tip = || net.tip_from(base + 2, None, 3, true).unwrap();
        let t = tip();
        assert!(!t.extension_pending, "no cover asked: nothing owed");
        assert!(!t.extension_progressed);
        net.set_cover_from(base + 1);
        assert!(!tip().extension_pending, "a cover at the base is held");
        net.set_cover_from(1);
        let t = tip();
        assert!(net.extension_pending());
        assert!(
            t.extension_pending,
            "full history resolves below base {base}: still owed"
        );
        assert!(!t.extension_progressed, "and this pass stored none of it");
        // What `extend_down`'s persist step records for a stored batch.
        net.extension_progressed.store(true, Ordering::Release);
        let t = tip();
        assert!(t.extension_pending && t.extension_progressed, "under way");
    }

    /// P3-H4 (Fable F16): the `agreed` flag each header-phase exit
    /// reports. The hole: the no-progress exit was written for the
    /// one-/16 regtest cluster and, left unflagged, accepted a single
    /// connected mainnet peer as "synced" — letting Final by depth
    /// advance on a tip no peers agreed on.
    #[test]
    fn headers_exit_agreed_flags() {
        // Mainnet: only the §5.13 synced verdict is agreement.
        assert!(
            HeadersExit::Synced.agreed(Chain::Mainnet),
            "the synced verdict is agreement by definition"
        );
        assert!(
            !HeadersExit::NoProgress.agreed(Chain::Mainnet),
            "mainnet no-progress exit: a handful of peers (possibly one) is not agreement"
        );
        assert!(
            !HeadersExit::Budget.agreed(Chain::Mainnet),
            "the pass-budget exit never saw a synced verdict"
        );
        // Regtest: the loopback cluster is one /16, so the synced verdict
        // is unreachable and the no-progress stop keeps its pre-P3-H4
        // (agreed) behaviour; the budget exit still never did.
        assert!(HeadersExit::Synced.agreed(Chain::Regtest));
        assert!(
            HeadersExit::NoProgress.agreed(Chain::Regtest),
            "regtest's caught-up stop stays agreed"
        );
        assert!(!HeadersExit::Budget.agreed(Chain::Regtest));
    }

    /// P3-H7 (F22): a scanner ban is positional (peer index) — the
    /// LiveScan maps it back to the endpoint that actually connected so
    /// the caller persists it in the address book. A slot that never
    /// connected has no endpoint and is dropped.
    #[test]
    fn scan_ban_maps_to_the_connected_endpoint() {
        let eps = vec![
            Endpoint::parse("10.9.0.1:10226").unwrap(),
            Endpoint::parse("10.9.0.2:10226").unwrap(),
        ];
        assert_eq!(
            banned_endpoints(vec![(1, BadData::InvalidPmt)], &eps),
            vec![(eps[1].clone(), BadData::InvalidPmt)]
        );
        assert!(
            banned_endpoints(Vec::<(usize, BadData)>::new(), &eps).is_empty(),
            "no bans: nothing to persist"
        );
        assert!(
            banned_endpoints(vec![(9, BadData::MalformedMessage)], &eps).is_empty(),
            "a slot that never connected has no endpoint"
        );
    }

    // ----------------------------------------------------------------
    // P4-A6-F1 — batch-boundary regression (the P4-A6-R reviewer's repro)
    // ----------------------------------------------------------------

    use crate::bloom::BloomFilter;
    use crate::scan::{PeerError, ScanMessage};
    use rand::SeedableRng;
    use rl_p2p::MerkleBlock;
    use rl_p2p::pmt::PartialMerkleTree as WirePmt;
    use rl_primitives::encoding::{Decoder, Encoder};
    use rl_primitives::hash::Hash160;
    use rl_primitives::merkle::{PartialMerkleTree, merkle_root};
    use rl_primitives::tx::RawTx;
    use rl_primitives::{Decodable, Encodable};

    /// Deterministic test tx (distinct `nlocktime` => distinct txid).
    fn repro_make_tx(seed: u32) -> RawTx {
        RawTx {
            version: 3,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: seed,
            extra_payload: Vec::new(),
        }
    }

    /// One deterministic block: 2 txs, valid merkle root, distinct header.
    #[derive(Clone)]
    struct ReproBlock {
        header: BlockHeader,
        ids: Vec<Hash256>,
    }

    /// `n` blocks at dat heights `1..=n`.
    fn repro_build_chain(n: u64) -> Vec<ReproBlock> {
        let mut prev = Hash256::ZERO;
        let mut blocks = Vec::with_capacity(n as usize);
        for h in 0..n {
            let txs: Vec<RawTx> = (0..2u32)
                .map(|i| repro_make_tx((h as u32) * 1000 + i))
                .collect();
            let ids: Vec<Hash256> = txs.iter().map(|t| t.txid()).collect();
            let header = BlockHeader {
                version: 3,
                prev_block: prev,
                merkle_root: merkle_root(&ids),
                time: 1_700_000_000 + h as u32,
                bits: 0x1d00_ffff,
                nonce: h as u32,
            };
            prev = header.hash();
            blocks.push(ReproBlock { header, ids });
        }
        blocks
    }

    /// The 80-byte wire encoding of a header.
    fn repro_header_bytes(h: &BlockHeader) -> [u8; 80] {
        let mut e = Encoder::new();
        h.encode(&mut e).unwrap();
        let v = e.finish();
        assert_eq!(v.len(), 80, "header must encode to 80 bytes");
        let mut out = [0u8; 80];
        out.copy_from_slice(&v);
        out
    }

    /// A BIP37 merkleblock for `b` matching nothing (the boundary test
    /// counts progress, not deliveries).
    fn repro_merkleblock(b: &ReproBlock) -> MerkleBlock {
        let mask = vec![false; b.ids.len()];
        let pmt = PartialMerkleTree::build(&b.ids, &mask);
        let mut e = Encoder::new();
        pmt.encode(&mut e).unwrap();
        let raw = e.finish();
        let mut d = Decoder::new(&raw);
        MerkleBlock {
            header: repro_header_bytes(&b.header),
            mtree: WirePmt::decode(&mut d).unwrap(),
        }
    }

    /// A scripted peer that SERVES the whole chain on demand: every
    /// `request_filtered_blocks` answer is built from the chain the peer
    /// holds (dense dat heights `1..=blocks.len()`). Unlike a pre-queued
    /// peer it never drains mid-scan — a real scan peer keeps answering
    /// for the life of the session, including the defence pass's
    /// re-request of its window — so it reports `exhausted() == false`
    /// forever (a drained queue would zero the live-peer count exactly
    /// at the 500-block reload that lands on block 5000 and fail the
    /// scan).
    ///
    /// P6-A2d additions (all optional — `new()` behaves as before):
    /// - `with_held`: one height is never served until the peer's poll
    ///   count reaches `release_after` (the block is then injected at
    ///   the FRONT of the queue by `next_message`) — a block not yet
    ///   booked, stalling the contiguous frontier below it;
    /// - `with_stop_trip`: once this peer's poll count reaches the
    ///   shared threshold, the shared stop flag is set — the scanner
    ///   sees it at its next batch boundary and returns `Cancelled`
    ///   (the shape of a deadline- or `--timeout`-cut sync: rl-core's
    ///   loop stops between batches and the last finished batch keeps
    ///   its persisted resume point).
    struct AutoPeer {
        blocks: Vec<ReproBlock>,
        pending: std::collections::VecDeque<ScanMessage>,
        trip: StopTrip,
    }

    impl AutoPeer {
        fn new(blocks: Vec<ReproBlock>) -> Self {
            Self {
                blocks,
                pending: std::collections::VecDeque::new(),
                trip: StopTrip::default(),
            }
        }

        /// P6-A2d (a/b): trip the shared stop flag when this peer's
        /// poll count reaches the shared threshold (the test
        /// calibrates it after an observed batch close via `pops`).
        fn with_stop_trip(
            mut self,
            trip: Arc<AtomicUsize>,
            flag: Arc<AtomicBool>,
            pops: Arc<AtomicUsize>,
        ) -> Self {
            self.trip = StopTrip {
                count: 0,
                trip: Some(trip),
                flag: Some(flag),
                pops: Some(pops),
            };
            self
        }

        /// One merkleblock per requested height (the chain is dense from
        /// height 1, so the block index is `height - 1`).
        fn serve(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            for &h in heights {
                let Some(b) = self.blocks.get((h - 1) as usize) else {
                    return Err(PeerError::Failed(format!(
                        "auto peer asked for height {h} it does not hold"
                    )));
                };
                self.pending
                    .push_back(ScanMessage::MerkleBlock(repro_merkleblock(b)));
            }
            Ok(())
        }
    }

    impl ScanPeer for AutoPeer {
        fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
            Ok(())
        }

        fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            self.serve(heights)
        }

        fn request_txs(&mut self, _txids: &[Hash256]) -> Result<(), PeerError> {
            // Nothing matches the filter (no watched material in the
            // chain), so no re-requests happen.
            Ok(())
        }

        fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
            Ok(())
        }

        fn next_message(&mut self) -> Option<ScanMessage> {
            // Poll counter: one per poll, served message or not — the
            // trip calibrates against poll rounds, so it fires
            // deterministically even when the queue runs dry (a stalled
            // scan polls empty peers).
            self.trip.on_poll();
            self.pending.pop_front()
        }

        /// Always able to serve another request (a live TCP peer stays
        /// up for the whole session; see the struct's doc).
        fn exhausted(&self) -> bool {
            false
        }
    }

    /// P6-A2d (a/b): the deadline trip shared by a run's peers — once
    /// one peer's poll count reaches the shared threshold (`trip`),
    /// the shared stop flag (`flag`) is set; the scanner observes it
    /// at its next batch boundary (a 500-height batch becoming
    /// globally complete, or a new batch request) and cancels. `pops`
    /// counts polls across all peers so the test can calibrate the
    /// trip right after an observed batch close (peers are in
    /// lockstep, so `pops / 2` is a peer's own count).
    #[derive(Default)]
    struct StopTrip {
        count: usize,
        trip: Option<Arc<AtomicUsize>>,
        flag: Option<Arc<AtomicBool>>,
        pops: Option<Arc<AtomicUsize>>,
    }

    impl StopTrip {
        fn on_poll(&mut self) {
            self.count += 1;
            if let Some(p) = &self.pops {
                p.fetch_add(1, Ordering::SeqCst);
            }
            if let (Some(f), Some(t)) = (&self.flag, &self.trip)
                && self.count >= t.load(Ordering::SeqCst)
            {
                f.store(true, Ordering::SeqCst);
            }
        }
    }

    /// A `MerkleBlock` whose PMT lists EVERY txid of the block (full
    /// mask — the superset match a MatchAllPeer serves).
    fn repro_fullmask_block(b: &ReproBlock) -> MerkleBlock {
        let mask = vec![true; b.ids.len()];
        let pmt = PartialMerkleTree::build(&b.ids, &mask);
        let mut e = Encoder::new();
        pmt.encode(&mut e).unwrap();
        let raw = e.finish();
        let mut d = Decoder::new(&raw);
        MerkleBlock {
            header: repro_header_bytes(&b.header),
            mtree: WirePmt::decode(&mut d).unwrap(),
        }
    }

    /// P6-A2d (b): a peer that lists EVERY txid in every PMT and serves
    /// every requested tx — the superset delivery model. Every
    /// strategy (uncut, cut + resume) must give the same ledger no
    /// matter how the shares partition matches, so a peer that matches
    /// everything is the strongest such check. Its txs are rebuilt with
    /// the same deterministic formula as [`repro_build_chain`], so the
    /// txids line up with the chain's merkle roots.
    struct MatchAllPeer {
        blocks: Vec<ReproBlock>,
        by_txid: std::collections::HashMap<Hash256, RawTx>,
        pending: std::collections::VecDeque<ScanMessage>,
        held: Option<u64>,
        release_after: usize,
        held_released: bool,
        trip: StopTrip,
    }

    impl MatchAllPeer {
        fn new(blocks: Vec<ReproBlock>) -> Self {
            // Serve the txs the chain ACTUALLY holds. `repro_build_chain`
            // gives block `idx` (0-based; dat height `idx + 1`) the two
            // txs `repro_make_tx(idx * 1000 + i)`, so the txids at dat
            // height `H` come from seed `(H - 1) * 1000 + i` — NOT
            // `H * 1000` (that would be one block high: height 1's real
            // txs, seeds 0 and 1, would be unservable and end up
            // withheld instead of delivered).
            let mut by_txid = std::collections::HashMap::new();
            for (idx, b) in blocks.iter().enumerate() {
                for i in 0..2u32 {
                    let t = repro_make_tx((idx as u32) * 1000 + i);
                    debug_assert_eq!(t.txid(), b.ids[i as usize]);
                    by_txid.insert(t.txid(), t);
                }
            }
            Self {
                blocks,
                by_txid,
                pending: std::collections::VecDeque::new(),
                held: None,
                release_after: 0,
                held_released: false,
                trip: StopTrip::default(),
            }
        }

        /// P6-A2d (c): withhold `held` (its PMT — its txs are owed only
        /// through the PMT, so they are held with it) until the peer's
        /// poll count reaches `release_after`.
        fn with_held(mut self, held: u64, release_after: usize) -> Self {
            self.held = Some(held);
            self.release_after = release_after;
            self
        }

        fn with_stop_trip(
            mut self,
            trip: Arc<AtomicUsize>,
            flag: Arc<AtomicBool>,
            pops: Arc<AtomicUsize>,
        ) -> Self {
            self.trip = StopTrip {
                count: 0,
                trip: Some(trip),
                flag: Some(flag),
                pops: Some(pops),
            };
            self
        }

        /// One full-mask merkleblock per requested height (every txid
        /// listed — the superset match).
        /// A held height is not served here — `next_message` injects it
        /// once its release count is reached.
        fn serve(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            for &h in heights {
                if self.held == Some(h) {
                    continue; // P6-A2d (c): not yet booked — withheld.
                }
                let Some(b) = self.blocks.get((h - 1) as usize) else {
                    return Err(PeerError::Failed(format!(
                        "match-all peer asked for height {h} it does not hold"
                    )));
                };
                self.pending
                    .push_back(ScanMessage::MerkleBlock(repro_fullmask_block(b)));
            }
            Ok(())
        }
    }

    impl ScanPeer for MatchAllPeer {
        fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
            Ok(())
        }

        fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            self.serve(heights)
        }

        /// The full tx for every requested txid (the superset peer
        /// withholds nothing).
        fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
            for t in txids {
                if let Some(tx) = self.by_txid.get(t) {
                    self.pending.push_back(ScanMessage::Tx(tx.clone()));
                }
            }
            Ok(())
        }

        fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
            Ok(())
        }

        fn next_message(&mut self) -> Option<ScanMessage> {
            // Poll counter (one per poll, served message or not) — same
            // calibration as the AutoPeer's trip.
            self.trip.on_poll();
            // P6-A2d (c): release the held height on its release poll —
            // `push_front` makes it the NEXT message, so it lands one
            // poll after the release (a deterministic cut point).
            if !self.held_released
                && self.trip.count >= self.release_after
                && let Some(h) = self.held
                && let Some(b) = self.blocks.get((h - 1) as usize)
            {
                self.pending
                    .push_front(ScanMessage::MerkleBlock(repro_fullmask_block(b)));
                self.held_released = true;
            }
            self.pending.pop_front()
        }

        fn exhausted(&self) -> bool {
            false
        }
    }

    /// A unique temp dir for a repro scan store (the existing tests use
    /// pid + nanos in the name; this keeps the three P6-A2d tests
    /// uniform).
    fn repro_temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// P4-A6-F1 (regression) / P6-A2d: each open batch spans its own
    /// [`SCAN_PERSIST_BLOCKS`] blocks. Drive a real streaming session
    /// over a 5,000-block chain and record every `drive_batch` result.
    ///
    /// Since P6-A2d the persistence unit is 500 blocks (the frontier is
    /// reported — and the runtime persists `scanned_height` — at every
    /// close), so the scan is 500 × 10: ten persist closes (500, 1000,
    /// …, 5000) plus ONE terminal `done` batch — the frontier lands
    /// exactly on the 5,000 mark, so pass 1 ends inside the last
    /// close's step, and the defence + audit passes then drain without
    /// advancing the frontier and close once more at the same height.
    /// (Before P6-A2d they were 2000 / 2000 / 1000 — three calls, the
    /// terminal close folded into the last one. Before the P4-A6-F1
    /// fix, `close_batch` advanced `next_start` but never `batch_base`,
    /// so every call after the first saw
    /// `frontier - batch_base + 1 >= SCAN_PERSIST_BLOCKS` already true
    /// at entry and returned after ONE `step()` — 5,001 per-round
    /// batches instead of 10; each one is a `persist_scanned_height`
    /// write in rl-core.)
    #[test]
    fn batches_span_their_own_persist_blocks() {
        let dir = repro_temp_dir("p6a2d-batch");
        let blocks = repro_build_chain(5000); // dat heights 1..=5000
        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        assert_eq!(store.dat.tip_height(), Some(5000));
        let watch = WatchSet {
            hash160s: vec![Hash160::from_stored([9u8; 20])],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let peers: Vec<Box<dyn ScanPeer>> = vec![
            Box::new(AutoPeer::new(blocks.clone())),
            Box::new(AutoPeer::new(blocks.clone())),
        ];
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch.clone(),
            [9u8; 32], // partition key: any 32 bytes (boundary, not secrecy)
            StdRng::seed_from_u64(1),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl::default(),
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let mut sess = ScanSession {
            store_dir: dir.clone(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: watch.clone(),
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: std::collections::HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::default(),
        };

        let mut batches = Vec::new();
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 10_000, "scan did not finish");
            let b = net.drive_batch(&mut sess).unwrap();
            batches.push(b.clone());
            if b.done {
                break;
            }
        }
        std::fs::remove_dir_all(&dir).ok();

        // Design: 5000 blocks / 500-per-persistence-unit => ten persist
        // closes (500, 1000, …, 5000) plus the terminal `done` batch,
        // which reports the same frontier (the defence + audit passes
        // drain without advancing it).
        assert_eq!(
            batches.len(),
            11,
            "expected 10 persist closes + 1 terminal done batch, got {} (per-round batches?)",
            batches.len()
        );
        let expected: Vec<u64> = (1..=10u64)
            .map(|i| i * SCAN_PERSIST_BLOCKS)
            .chain([SCAN_PERSIST_BLOCKS * 10])
            .collect();
        assert_eq!(
            batches.iter().map(|b| b.scanned).collect::<Vec<_>>(),
            expected,
            "each batch closes at its own 500-block frontier mark"
        );
        assert!(batches[10].done, "the last batch ends the scan");
        assert!(batches[..10].iter().all(|b| !b.done));
    }

    // ----------------------------------------------------------------
    // P6-X64a — capped scan batches; no redundant minted pass
    // ----------------------------------------------------------------

    use crate::scan::scanner::{p2pkh_hash160, script_pushes};
    use rl_primitives::hash::sha256;
    use rl_primitives::tx::{OutPoint, TxOut};
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    /// A deterministic receive: one P2PKH output paying `h160`
    /// (distinct `nlocktime` => distinct txid).
    fn repro_receive_tx(seed: u32, h160: Hash160) -> RawTx {
        let mut script = vec![0x76u8, 0xa9, 0x14];
        script.extend_from_slice(h160.as_bytes());
        script.extend_from_slice(&[0x88u8, 0xac]);
        RawTx {
            version: 3,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: vec![TxOut {
                value: 1_000_000_000,
                script,
            }],
            nlocktime: seed,
            extra_payload: Vec::new(),
        }
    }

    /// `n` blocks at dat heights `1..=n`: `per_block` deterministic noise
    /// txs each, plus `extras[h - 1]` (the extra txs of that block).
    /// Returns the txs indexed by txid for the scripted peer.
    fn repro_chain_extras(
        n: u64,
        per_block: u32,
        extras: &[Vec<RawTx>],
    ) -> (Vec<ReproBlock>, HashMap<Hash256, RawTx>) {
        let mut prev = Hash256::ZERO;
        let mut blocks = Vec::with_capacity(n as usize);
        let mut by_txid = HashMap::with_capacity((n as usize) * (per_block as usize + 1).max(1));
        for h in 0..n {
            let txs: Vec<RawTx> = (0..per_block)
                .map(|i| repro_make_tx((h as u32) * 100 + i))
                .collect();
            let txs = {
                let mut t = txs;
                t.extend_from_slice(&extras[h as usize]);
                t
            };
            for t in &txs {
                by_txid.insert(t.txid(), t.clone());
            }
            let ids: Vec<Hash256> = txs.iter().map(|t| t.txid()).collect();
            let header = BlockHeader {
                version: 3,
                prev_block: prev,
                merkle_root: merkle_root(&ids),
                time: 1_700_000_000 + (h * 10) as u32,
                bits: 0x1d00_ffff,
                nonce: h as u32,
            };
            let hash = header.hash();
            blocks.push(ReproBlock { header, ids });
            prev = hash;
        }
        (blocks, by_txid)
    }

    /// A scripted scan peer that, like Core, matches every block's txs
    /// against the installed filter (an output's P2PKH hash160 or an
    /// input's outpoint in the filter) plus a deterministic ~2%
    /// false-positive set that is fresh per load (the PMT lists a txid
    /// when sha256(nTweak ‖ txid) % 50 == 0 — each reload under a fresh
    /// nTweak matches a different 2% of the chain, like the real
    /// filter's false positives). Serves the whole chain for its
    /// lifetime (`exhausted()` is always false). `load_counter` and
    /// `add_counter` count filter loads and filteradd elements across
    /// both peers, so a test can count passes behaviourally (one load
    /// per peer per pass: main, second, defence, audit).
    struct FpPeer {
        blocks: Vec<ReproBlock>,
        by_txid: HashMap<Hash256, RawTx>,
        pending: std::collections::VecDeque<ScanMessage>,
        filter: Option<BloomFilter>,
        load_counter: std::sync::Arc<AtomicUsize>,
        add_counter: std::sync::Arc<AtomicUsize>,
        /// The last filter load, mirrored for the test (X64a review F1:
        /// assert what a LATER pass installed — the scanner's peers are
        /// boxed, so the test reads the last load through this handle).
        last_probe: std::sync::Arc<std::sync::Mutex<Option<BloomFilter>>>,
    }

    impl FpPeer {
        fn new(
            blocks: Vec<ReproBlock>,
            by_txid: HashMap<Hash256, RawTx>,
            load_counter: std::sync::Arc<AtomicUsize>,
            add_counter: std::sync::Arc<AtomicUsize>,
            last_probe: std::sync::Arc<std::sync::Mutex<Option<BloomFilter>>>,
        ) -> Self {
            FpPeer {
                blocks,
                by_txid,
                pending: std::collections::VecDeque::new(),
                filter: None,
                load_counter,
                add_counter,
                last_probe,
            }
        }

        /// Core's matching rule against the installed filter.
        fn matches(&self, tx: &RawTx) -> bool {
            let Some(filter) = self.filter.as_ref() else {
                return false;
            };
            for out in &tx.outputs {
                if p2pkh_hash160(&out.script).is_some_and(|h| filter.contains(h.as_bytes())) {
                    return true;
                }
            }
            for input in &tx.inputs {
                if filter.contains(&policy::outpoint_bytes(&input.prev_out)) {
                    return true;
                }
                // P6-X157-f1: Core also tests every scriptSig push (a spend's
                // pubkey).
                if script_pushes(&input.script_sig).any(|d| filter.contains(d)) {
                    return true;
                }
            }
            let mut data = [0u8; 36];
            data[..4].copy_from_slice(&filter.n_tweak().to_le_bytes());
            data[4..].copy_from_slice(tx.txid().as_bytes());
            (sha256(&data)[0] as u64).is_multiple_of(50)
        }
    }

    impl ScanPeer for FpPeer {
        fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
            self.filter = Some(filter.clone());
            *self.last_probe.lock().unwrap() = Some(filter.clone());
            self.load_counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            for h in heights {
                let b = &self.blocks[(*h - 1) as usize];
                let mask: Vec<bool> = b
                    .ids
                    .iter()
                    .map(|id| self.by_txid.get(id).is_some_and(|t| self.matches(t)))
                    .collect();
                let pmt = PartialMerkleTree::build(&b.ids, &mask);
                let mut e = Encoder::new();
                pmt.encode(&mut e).unwrap();
                let raw = e.finish();
                let mut d = Decoder::new(&raw);
                self.pending
                    .push_back(ScanMessage::MerkleBlock(MerkleBlock {
                        header: repro_header_bytes(&b.header),
                        mtree: WirePmt::decode(&mut d).unwrap(),
                    }));
            }
            Ok(())
        }

        fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
            for id in txids {
                let t = self
                    .by_txid
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| repro_make_tx(0));
                self.pending.push_back(ScanMessage::Tx(t));
            }
            Ok(())
        }

        fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
            self.add_counter.fetch_add(items.len(), Ordering::Relaxed);
            Ok(())
        }

        fn next_message(&mut self) -> Option<ScanMessage> {
            self.pending.pop_front()
        }

        fn exhausted(&self) -> bool {
            false
        }
    }

    /// P6-X64a (W1): a long many-receive scan (20k blocks × 20 txs,
    /// receives early in the chain, a growth rescan armed late). The
    /// later scanner passes (the minted second pass, the growth rescan,
    /// the defence window, the audit) deliver events without advancing
    /// the contiguous frontier, so before the event cap the terminal
    /// batch accumulates all of them — O(passes × chain length) — while
    /// every earlier batch closes at its 500-block frontier. The cap
    /// closes the open batch just like the frontier: the caller resumes
    /// at `scanned + 1` and the scanner keeps its internal state, so
    /// this is transport only (no header/PoW/merkle re-verification, no
    /// re-requested blocks). On the pre-fix tree the last batch holds
    /// well over the cap; after it, every batch stays at most
    /// `SCAN_BATCH_MAX_EVENTS`. Prints the fingerprint (the same txs
    /// booked, the same final marker) for the before/after comparison.
    #[test]
    fn capped_scan_batches_bound_the_terminal_batch() {
        const N_BLOCKS: u64 = 20_000;
        const NOISE: u32 = 20;
        const CAP: usize = 5_000; // = SCAN_BATCH_MAX_EVENTS (P6-X64a)

        let dir = repro_temp_dir("x64a-cap");
        let watch_h = Hash160::from_stored([11u8; 20]);
        let receives: Vec<RawTx> = (0..3u32)
            .map(|k| repro_receive_tx(10_000_000 + k, watch_h))
            .collect();
        let mut extras = vec![Vec::new(); N_BLOCKS as usize];
        for (k, h) in [100u64, 150, 200].iter().enumerate() {
            extras[(*h - 1) as usize].push(receives[k].clone());
        }
        let (blocks, by_txid) = repro_chain_extras(N_BLOCKS, NOISE, &extras);

        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        assert_eq!(store.dat.tip_height(), Some(N_BLOCKS));

        let watch = WatchSet {
            hash160s: vec![watch_h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let loads = std::sync::Arc::new(AtomicUsize::new(0));
        let adds = std::sync::Arc::new(AtomicUsize::new(0));
        let peers: Vec<Box<dyn ScanPeer>> = (0..MIN_SCAN_PEERS)
            .map(|_| {
                Box::new(FpPeer::new(
                    blocks.clone(),
                    by_txid.clone(),
                    loads.clone(),
                    adds.clone(),
                    std::sync::Arc::new(std::sync::Mutex::new(None)),
                )) as Box<dyn ScanPeer>
            })
            .collect();
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch.clone(),
            [9u8; 32],
            StdRng::seed_from_u64(1),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl::default(),
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let mut sess = ScanSession {
            store_dir: dir.clone(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: watch.clone(),
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: std::collections::HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::default(),
        };

        let mut batches = Vec::new();
        let mut guard = 0;
        let mut growth_armed = false;
        loop {
            guard += 1;
            assert!(guard < 500, "scan did not finish in {guard} batches");
            let b = net.drive_batch(&mut sess).unwrap();
            // Arm the growth rescan late (a grown-watch handover): the
            // re-request covers the whole requested range — nearly the
            // full chain — under a fresh nTweak, so a fresh 2% of the
            // 400k txs false-positives into the terminal batches.
            if !growth_armed && b.scanned >= 18_000 {
                growth_armed = true;
                let grown = WatchSet {
                    hash160s: vec![watch_h],
                    outpoints: vec![OutPoint {
                        txid: Hash256::from_stored([42u8; 32]),
                        vout: 0,
                    }],
                    keyed: Default::default(),
                    pubkeys: Vec::new(),
                };
                sess.scanner.extend_watch(&grown).unwrap();
                sess.watch = grown;
            }
            let done = b.done;
            batches.push(b);
            if done {
                break;
            }
        }

        let delivered: Vec<(u64, Hash256)> = batches
            .iter()
            .flat_map(|b| b.events.iter())
            .filter_map(|ev| match ev {
                ScanEvent::Tx { tx, height, .. } => Some((*height, tx.txid())),
                _ => None,
            })
            .collect();
        let withheld: Vec<(Hash256, u64)> = batches
            .iter()
            .flat_map(|b| b.withheld.iter().copied())
            .collect();
        let mut joined = String::new();
        for (h, t) in &delivered {
            joined.push_str(&format!("{h}:{}\n", t.to_display_hex()));
        }
        let fp = Hash256::of(joined.as_bytes()).to_display_hex();
        let max_events = batches.iter().map(|b| b.events.len()).max().unwrap_or(0);
        eprintln!(
            "X64a-cap: batches={} delivered={} withheld={} last_scanned={} max_batch_events={} fingerprint={fp}",
            batches.len(),
            delivered.len(),
            withheld.len(),
            batches.last().unwrap().scanned,
            max_events
        );
        // No wallet tx in the scanned range can be missed: every
        // receive is delivered.
        for r in &receives {
            assert!(
                delivered.iter().any(|(_, t)| *t == r.txid()),
                "receive {} missed",
                r.txid().to_display_hex()
            );
        }
        assert!(batches.last().unwrap().done, "the last batch ends the scan");
        assert_eq!(
            batches.last().unwrap().scanned,
            N_BLOCKS,
            "the scan reaches the tip"
        );
        // W1: every batch — especially the terminal one draining the
        // later passes — stays within the event cap.
        for (i, b) in batches.iter().enumerate() {
            assert!(
                b.events.len() <= CAP,
                "batch {} holds {} events (cap {CAP})",
                i,
                b.events.len()
            );
        }
        assert!(
            max_events <= CAP,
            "peak batch size {max_events} exceeds the cap {CAP}"
        );
    }

    /// P6-X64a (4a): a watch that already holds the receive's outpoint
    /// (rl-core's second pass books every receive into the initial
    /// watch — its `minted`/`received` bookkeeping). The re-delivered
    /// receive must not "mint" again: no mint height, no filteradd, no
    /// redundant whole-range second pass. Passes are counted
    /// behaviourally — one filter load per peer per pass (main, second,
    /// defence, audit). On the pre-fix tree the re-mint arms a second
    /// pass (8 loads, 1 filteradd); after it, 6 loads and 0 filteradds.
    #[test]
    fn redelivered_receive_already_in_the_watch_mints_nothing() {
        const N_BLOCKS: u64 = 1_000;
        const NOISE: u32 = 10;

        let dir = repro_temp_dir("x64a-nomint");
        let watch_h = Hash160::from_stored([13u8; 20]);
        let rx = repro_receive_tx(20_000_000, watch_h);
        let rx_outpoint = OutPoint {
            txid: rx.txid(),
            vout: 0,
        };
        let mut extras = vec![Vec::new(); N_BLOCKS as usize];
        extras[99].push(rx.clone());
        let (blocks, by_txid) = repro_chain_extras(N_BLOCKS, NOISE, &extras);

        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        assert_eq!(store.dat.tip_height(), Some(N_BLOCKS));

        // The receive is already booked: its hash160 and its outpoint
        // are in the initial watch.
        let watch = WatchSet {
            hash160s: vec![watch_h],
            outpoints: vec![rx_outpoint],
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let loads = std::sync::Arc::new(AtomicUsize::new(0));
        let adds = std::sync::Arc::new(AtomicUsize::new(0));
        let peers: Vec<Box<dyn ScanPeer>> = (0..MIN_SCAN_PEERS)
            .map(|_| {
                Box::new(FpPeer::new(
                    blocks.clone(),
                    by_txid.clone(),
                    loads.clone(),
                    adds.clone(),
                    std::sync::Arc::new(std::sync::Mutex::new(None)),
                )) as Box<dyn ScanPeer>
            })
            .collect();
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch.clone(),
            [10u8; 32],
            StdRng::seed_from_u64(2),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl::default(),
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let mut sess = ScanSession {
            store_dir: dir.clone(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: watch.clone(),
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: std::collections::HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::default(),
        };

        let mut batches = Vec::new();
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 200, "scan did not finish in {guard} batches");
            let b = net.drive_batch(&mut sess).unwrap();
            let done = b.done;
            batches.push(b);
            if done {
                break;
            }
        }
        let delivered: Vec<Hash256> = batches
            .iter()
            .flat_map(|b| b.events.iter())
            .filter_map(|ev| match ev {
                ScanEvent::Tx { tx, .. } => Some(tx.txid()),
                _ => None,
            })
            .collect();
        // Nothing missed: the receive is still delivered, the scan
        // reaches the tip.
        assert!(delivered.contains(&rx.txid()), "receive missed");
        assert!(batches.last().unwrap().done);
        assert_eq!(batches.last().unwrap().scanned, N_BLOCKS);
        // Loads per peer: main 2 (initial + the periodic reload at
        // RELOAD_EVERY_BLOCKS=500 over this 1000-block pass), defence 2
        // (same shape over its window), audit 1 (its re-salt) = 5. A
        // redundant minted pass (a re-delivered receive whose outpoint
        // is already watched triggering a whole-range second pass)
        // would add 2 more (initial + reload) — 7.
        assert_eq!(
            loads.load(Ordering::Relaxed),
            MIN_SCAN_PEERS * 5,
            "no redundant minted pass (expected {} filter loads, got {})",
            MIN_SCAN_PEERS * 5,
            loads.load(Ordering::Relaxed)
        );
        // No redundant filteradd of an already-watched outpoint.
        assert_eq!(
            adds.load(Ordering::Relaxed),
            0,
            "no filteradd of an already-watched outpoint"
        );
    }

    /// X64a review F1: the mixed case the (4a) test does not cover — the
    /// watch holds an ALREADY-booked receive's outpoint AND a second,
    /// not-yet-watched receive mints a new one in the same session. The
    /// re-delivered receive no longer mints (4a), but its outpoint must
    /// still land in `minted`: `begin_second_pass` replaces the watch's
    /// outpoints with `minted`, so once the NEW outpoint arms pass 2,
    /// every later load (pass 2, the defence window, the audit) is built
    /// without the already-watched outpoint — the missing-tx defence and
    /// the audit stop seeing spends of the wallet's unspent coin, and the
    /// next covering hand-over re-adds it and queues a growth rescan.
    /// Record ALL of `mints`; only the new ones arm the second pass and
    /// `filteradd`. Asserted on the peers' LAST load (the audit pass,
    /// re-salted): some peer's filter still holds the already-watched
    /// outpoint (the partition puts each element in exactly one share),
    /// and `adds` counts only the new mint. Red on the pre-fix tree:
    /// the outpoint falls out of every later load.
    #[test]
    fn new_mint_keeps_already_watched_outpoint_in_later_pass_filters() {
        const N_BLOCKS: u64 = 1_000;
        const NOISE: u32 = 10;

        let dir = repro_temp_dir("x64a-f1-mixed");
        let watch_h = Hash160::from_stored([15u8; 20]);
        // Already booked: its outpoint is in the initial watch (like
        // rl-core's second pass, which books every receive).
        let rx1 = repro_receive_tx(40_000_000, watch_h);
        let rx1_op = OutPoint {
            txid: rx1.txid(),
            vout: 0,
        };
        // Not yet watched: a fresh mint in the same session that arms
        // the second pass.
        let rx2 = repro_receive_tx(40_000_001, watch_h);
        let mut extras = vec![Vec::new(); N_BLOCKS as usize];
        extras[99].push(rx1.clone()); // height 100
        extras[199].push(rx2.clone()); // height 200
        let (blocks, by_txid) = repro_chain_extras(N_BLOCKS, NOISE, &extras);

        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        assert_eq!(store.dat.tip_height(), Some(N_BLOCKS));

        let watch = WatchSet {
            hash160s: vec![watch_h],
            outpoints: vec![rx1_op],
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let loads = std::sync::Arc::new(AtomicUsize::new(0));
        let adds = std::sync::Arc::new(AtomicUsize::new(0));
        let probes: Vec<std::sync::Arc<std::sync::Mutex<Option<BloomFilter>>>> = (0
            ..MIN_SCAN_PEERS)
            .map(|_| std::sync::Arc::new(std::sync::Mutex::new(None)))
            .collect();
        let peers: Vec<Box<dyn ScanPeer>> = (0..MIN_SCAN_PEERS)
            .map(|i| {
                Box::new(FpPeer::new(
                    blocks.clone(),
                    by_txid.clone(),
                    loads.clone(),
                    adds.clone(),
                    std::sync::Arc::clone(&probes[i]),
                )) as Box<dyn ScanPeer>
            })
            .collect();
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch.clone(),
            [15u8; 32],
            StdRng::seed_from_u64(4),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl::default(),
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let mut sess = ScanSession {
            store_dir: dir.clone(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: watch.clone(),
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: std::collections::HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::default(),
        };

        let mut batches = Vec::new();
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 200, "scan did not finish in {guard} batches");
            let b = net.drive_batch(&mut sess).unwrap();
            let done = b.done;
            batches.push(b);
            if done {
                break;
            }
        }
        let delivered: Vec<Hash256> = batches
            .iter()
            .flat_map(|b| b.events.iter())
            .filter_map(|ev| match ev {
                ScanEvent::Tx { tx, .. } => Some(tx.txid()),
                _ => None,
            })
            .collect();
        // Nothing missed: both receives are delivered, the scan reaches
        // the tip.
        assert!(delivered.contains(&rx1.txid()), "booked receive missed");
        assert!(delivered.contains(&rx2.txid()), "new receive missed");
        assert!(batches.last().unwrap().done);
        assert_eq!(batches.last().unwrap().scanned, N_BLOCKS);
        // 4a stays: only the NEW outpoint is filteradd'd.
        assert_eq!(
            adds.load(Ordering::Relaxed),
            1,
            "filteradd counts only the new mint (got {})",
            adds.load(Ordering::Relaxed)
        );
        // F1: pass 2 (and the defence/audit loads after it) are built
        // from `minted`, which must still hold the already-watched
        // outpoint. The partition puts each element in exactly one
        // peer's share, so SOME peer's last load (the audit pass)
        // contains it — on the pre-fix tree none do.
        let kept = probes.iter().any(|p| {
            p.lock()
                .unwrap()
                .as_ref()
                .is_some_and(|f| f.contains(&policy::outpoint_bytes(&rx1_op)))
        });
        assert!(
            kept,
            "the already-watched outpoint fell out of every later pass's filter"
        );
    }

    /// P6-A2d (Fable 023 / P5 report open issue 6), test (a): a scan cut
    /// by its deadline after ≥ 500 but < 2,000 blocks keeps
    /// `scanned_height` ≥ start + 500 (the card's wording; at 1-based
    /// dat heights the 500th block past `start` is at start + 500 − 1)
    /// and < the cut point. A one-shot `rl-cli sync` that ends mid-batch
    /// saved nothing before P6-A2d (only the 2,000-block batch or the
    /// tip persisted), so short polls could never catch up a stale
    /// wallet. Here: batch 1 persists 500; the deadline trips on the
    /// next served message (mid-batch 2); the scanner's next batch
    /// boundary — the [501..=1000] completion, where its stop checks
    /// live — cancels the run. The cut lands at 1,000; the persisted
    /// frontier is 500.
    #[test]
    fn deadline_cut_keeps_the_last_persist_frontier() {
        let dir = repro_temp_dir("p6a2d-cut");
        let blocks = repro_build_chain(3000); // dat heights 1..=3000
        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        assert_eq!(store.dat.tip_height(), Some(3000));
        let watch = WatchSet {
            hash160s: vec![Hash160::from_stored([9u8; 20])],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let flag = Arc::new(AtomicBool::new(false));
        let trip = Arc::new(AtomicUsize::new(usize::MAX)); // trip later
        let pops = Arc::new(AtomicUsize::new(0));
        let peers: Vec<Box<dyn ScanPeer>> = vec![
            Box::new(AutoPeer::new(blocks.clone()).with_stop_trip(
                Arc::clone(&trip),
                Arc::clone(&flag),
                Arc::clone(&pops),
            )),
            Box::new(AutoPeer::new(blocks.clone()).with_stop_trip(
                Arc::clone(&trip),
                Arc::clone(&flag),
                Arc::clone(&pops),
            )),
        ];
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch,
            [9u8; 32],
            StdRng::seed_from_u64(1),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl {
                stop: Arc::clone(&flag),
                pause: Arc::new(AtomicBool::new(false)),
            },
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let mut sess = ScanSession {
            store_dir: dir.clone(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: WatchSet {
                hash160s: vec![Hash160::from_stored([9u8; 20])],
                outpoints: Vec::new(),
                keyed: Default::default(),
                pubkeys: Vec::new(),
            },
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: std::collections::HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: std::collections::BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::default(),
        };

        // Batch 1: the first 500 fully-scanned blocks close and persist.
        let b1 = net.drive_batch(&mut sess).unwrap();
        assert!(!b1.done);
        assert_eq!(b1.scanned, SCAN_PERSIST_BLOCKS, "first close at 500");
        // The deadline trips on the next served message (mid-batch 2 —
        // after ≥ 500 blocks, before the old 2,000-block boundary).
        trip.store(pops.load(Ordering::SeqCst) / 2 + 1, Ordering::SeqCst);
        // Batch 2 runs until the scanner's next batch boundary, where
        // its stop check cancels the run: the cut lands at 1,000.
        let err = net.drive_batch(&mut sess).unwrap_err();
        assert!(
            matches!(err, LiveError::Cancelled),
            "the deadline cut is a clean cancel, got {err:?}"
        );
        let cut = sess.scanner.progress().iter().max().copied().unwrap_or(0);
        assert_eq!(cut, 1000, "deterministic cut at the [501..=1000] boundary");
        assert!(
            cut.saturating_sub(1) >= 500 && cut < 2000 + 1,
            "cut point {cut} outside ≥ 500 / < 2,000 blocks past start"
        );
        // The persisted frontier (what rl-core wrote as scanned_height
        // after batch 1): the last fully-scanned 500-block mark.
        assert!(
            b1.scanned >= 1 + SCAN_PERSIST_BLOCKS - 1,
            "card: scanned_height ≥ start + 500 (500 blocks scanned past start)"
        );
        assert!(
            b1.scanned < cut,
            "persisted {} must trail the cut point {cut}",
            b1.scanned
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-A2d, test (b): resuming from the last persisted frontier
    /// gives a ledger byte-equal to an uncut scan of the same range.
    ///
    /// Cut run (the deadline shape of spv.rs's batch loop — it stops
    /// BETWEEN batches and persists every returned batch): batch 1
    /// closes at 500 and persists; the deadline trips on the next
    /// poll; the in-flight batch 2 runs on to its own 500-block close
    /// (1,000) and persists; only then does the stop flag reach the
    /// scanner's next batch boundary — the defence-start request
    /// after pass 1 completes — and cancel the run. The cut lands at
    /// 1,200 (the pass-1 tip): every block fully scanned AND booked
    /// (nothing half-written). Persisted frontiers: [500, 1000].
    ///
    /// Resuming from 1,001 re-scans 1001..=1200 and the ledger is
    /// byte-equal to the uncut scan's. Under the old 2,000-block
    /// boundary this run would persist NOTHING (1,200 < 2,000 — closes
    /// happen only at the 2,000 mark or the tip, and the tip never
    /// arrived): the resume would restart at 1 and redo all 1,200
    /// blocks. That is why short polls could never catch up a stale
    /// wallet (P5 report open issue 6; Fable 023).
    #[test]
    fn resume_from_persisted_frontier_matches_uncut_scan() {
        // Ledger rows: (height, block_hash, txid, encoded tx bytes) —
        // the wallet's booking content. `dedupe` models the txid-keyed
        // ledger (re-delivering a booked txid is a no-op) and sorts
        // for the byte comparison.
        type Ledger = Vec<(u64, Hash256, Hash256, Vec<u8>)>;
        fn collect(batch: &LiveScanBatch, ledger: &mut Ledger) {
            for ev in &batch.events {
                if let ScanEvent::Tx {
                    tx,
                    height,
                    block_hash,
                    txid,
                } = ev
                {
                    let mut e = Encoder::new();
                    tx.encode(&mut e).unwrap();
                    ledger.push((*height, *block_hash, *txid, e.finish()));
                }
            }
        }
        fn dedupe(ledger: &mut Ledger) {
            ledger.sort_by_key(|r| (r.0, r.2));
            ledger.dedup_by(|a, b| a.2 == b.2);
        }
        let dir = repro_temp_dir("p6a2d-resume");
        let blocks = repro_build_chain(1200); // dat heights 1..=1200
        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        // Flush before any OTHER handle opens this dir: `append` keeps
        // its records in the handle's buffer (the file carries a
        // pre-grown zero tail until `flush` truncates it), and a fresh
        // `open_cold` recovers its record count from the FILE SIZE — it
        // would see the tail as phantom records (tip 2,048, not 1,200),
        // and the scanner would faithfully request them.
        store.dat.flush().unwrap();
        assert_eq!(store.dat.tip_height(), Some(1200));
        let watch = WatchSet {
            hash160s: vec![Hash160::from_stored([9u8; 20])],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let fresh_session = |start: u64| -> ScanSession {
            ScanSession {
                store_dir: dir.clone(),
                endpoints: Vec::new(),
                next_start: start,
                watch: watch.clone(),
                batch_base: start,
                frontier: 0,
                events: Vec::new(),
                handed: std::collections::HashSet::new(),
                peer_eps: Vec::new(),
                scanner: Scanner::new(
                    StoreHeaders {
                        store: Rc::new(Store::open_cold(&dir, 1).unwrap()),
                    },
                    vec![
                        Box::new(MatchAllPeer::new(blocks.clone())) as Box<dyn ScanPeer>,
                        Box::new(MatchAllPeer::new(blocks.clone())),
                    ],
                    watch.clone(),
                    [9u8; 32],
                    StdRng::seed_from_u64(1),
                    Box::new(|| 1_700_000_000),
                    start,
                    ScanControl::default(),
                )
                .unwrap(),
                bans_persisted: std::collections::BTreeSet::new(),
                switch: SwitchState::default(),
                forks: ForkWatch::default(),
            }
        };
        let drive_to_done = |net: &LiveNet, sess: &mut ScanSession, ledger: &mut Ledger| {
            let mut guard = 0;
            loop {
                guard += 1;
                assert!(guard < 10_000, "scan did not finish");
                let b = net.drive_batch(sess).unwrap();
                collect(&b, ledger);
                if b.done {
                    return;
                }
            }
        };

        // --- reference: one uncut scan over 1..=1200 (its store drops
        // with the session, before any other run opens one) ---
        let ledger_ref = {
            let mut sess = fresh_session(1);
            let mut ledger = Vec::new();
            drive_to_done(&net, &mut sess, &mut ledger);
            assert_eq!(ledger.len(), 2400, "2 txs per block x 1200 blocks");
            dedupe(&mut ledger);
            assert_eq!(ledger.len(), 2400, "no duplicates in the uncut ledger");
            ledger
        };

        // --- cut run: batch 1 persists 500; the deadline trips; batch 2
        // finishes at 1000 (persists); then the cut lands ---
        let mut ledger_cut = Vec::new();
        let persisted = {
            let flag = Arc::new(AtomicBool::new(false));
            let trip = Arc::new(AtomicUsize::new(usize::MAX));
            let pops = Arc::new(AtomicUsize::new(0));
            let store = Store::open_cold(&dir, 1).unwrap();
            let trip_peer = |blocks: Vec<ReproBlock>| {
                Box::new(MatchAllPeer::new(blocks).with_stop_trip(
                    Arc::clone(&trip),
                    Arc::clone(&flag),
                    Arc::clone(&pops),
                )) as Box<dyn ScanPeer>
            };
            let scanner = Scanner::new(
                StoreHeaders {
                    store: Rc::new(store),
                },
                vec![trip_peer(blocks.clone()), trip_peer(blocks.clone())],
                watch.clone(),
                [9u8; 32],
                StdRng::seed_from_u64(1),
                Box::new(|| 1_700_000_000),
                1,
                ScanControl {
                    stop: Arc::clone(&flag),
                    pause: Arc::new(AtomicBool::new(false)),
                },
            )
            .unwrap();
            let mut cut_sess = ScanSession {
                store_dir: dir.clone(),
                endpoints: Vec::new(),
                next_start: 1,
                watch: watch.clone(),
                batch_base: 1,
                frontier: 0,
                events: Vec::new(),
                handed: std::collections::HashSet::new(),
                peer_eps: Vec::new(),
                scanner,
                bans_persisted: std::collections::BTreeSet::new(),
                switch: SwitchState::default(),
                forks: ForkWatch::default(),
            };

            // Batch 1: the first 500 fully-scanned blocks close and persist.
            let b1 = net.drive_batch(&mut cut_sess).unwrap();
            assert!(!b1.done);
            assert_eq!(b1.scanned, SCAN_PERSIST_BLOCKS, "first close at 500");
            collect(&b1, &mut ledger_cut);
            // The deadline trips on the next poll (mid-batch 2 — after
            // >= 500 blocks, well before the old 2,000-block boundary).
            trip.store(pops.load(Ordering::SeqCst) / 2 + 1, Ordering::SeqCst);
            // Batch 2: the in-flight batch the deadline caught runs on
            // to its own 500-block close and persists.
            let b2 = net.drive_batch(&mut cut_sess).unwrap();
            assert!(!b2.done);
            assert_eq!(b2.scanned, 1000, "second close at 1000");
            collect(&b2, &mut ledger_cut);
            // Batch 3: the stop flag reaches the scanner's next batch
            // boundary — the defence-start request after pass 1
            // completes — and cancels the run.
            let err = net.drive_batch(&mut cut_sess).unwrap_err();
            assert!(
                matches!(err, LiveError::Cancelled),
                "the deadline cut is a clean cancel, got {err:?}"
            );
            let cut = cut_sess
                .scanner
                .progress()
                .iter()
                .max()
                .copied()
                .unwrap_or(0);
            assert_eq!(cut, 1200, "cut at the pass-1 tip: every block fully booked");
            (b1.scanned, b2.scanned, cut)
        };
        let (b1_scanned, b2_scanned, cut) = persisted;
        assert_eq!((b1_scanned, b2_scanned), (SCAN_PERSIST_BLOCKS, 1000));
        assert!(
            b2_scanned < cut,
            "the persisted frontier must trail the cut point {cut}"
        );

        // --- resume run: from the last persisted frontier + 1 ---
        let mut sess = fresh_session(b2_scanned + 1);
        drive_to_done(&net, &mut sess, &mut ledger_cut);
        dedupe(&mut ledger_cut);

        // The cut + resume ledger is byte-equal to the uncut scan's.
        assert_eq!(
            ledger_cut, ledger_ref,
            "resuming from the persisted frontier must reproduce the uncut ledger"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-A2d, test (c): a gap below the frontier (one block not yet
    /// booked) is never skipped. Both peers hold height 600 until their
    /// poll count reaches 900 — a slow peer: the block is simply not
    /// confirmed/booked yet. Batch 1 closes at 500 — BELOW the gap: a
    /// sync cut right there resumes at 501 and re-covers 600 instead of
    /// skipping it. While 600 is unbooked the contiguous frontier
    /// stalls at 599 (601..=900 confirm ahead of it) —
    /// `complete_if_done` will not advance a height whose block is not
    /// fully booked — so no persistence may jump over the gap: the
    /// next close lands at 1,000, only once 600 is booked. The run is
    /// cut by the deadline (as in (b)) and resumed from 501: the
    /// ledger is byte-equal to the uncut scan's and carries 600's txs
    /// — the gap was re-covered, never skipped.
    #[test]
    fn gap_below_frontier_is_never_skipped() {
        // Ledger rows: (height, block_hash, txid, encoded tx bytes) —
        // the wallet's booking content.
        type Ledger = Vec<(u64, Hash256, Hash256, Vec<u8>)>;
        fn collect(batch: &LiveScanBatch, ledger: &mut Ledger) {
            for ev in &batch.events {
                if let ScanEvent::Tx {
                    tx,
                    height,
                    block_hash,
                    txid,
                } = ev
                {
                    let mut e = Encoder::new();
                    tx.encode(&mut e).unwrap();
                    ledger.push((*height, *block_hash, *txid, e.finish()));
                }
            }
        }
        fn dedupe(ledger: &mut Ledger) {
            ledger.sort_by_key(|r| (r.0, r.2));
            ledger.dedup_by(|a, b| a.2 == b.2);
        }
        let dir = repro_temp_dir("p6a2d-gap");
        let blocks = repro_build_chain(1200); // dat heights 1..=1200
        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        // Flush before any OTHER handle opens this dir — same reason as
        // (b): an unflushed append tail would be recovered as phantom
        // records by the fresh handles the reference and resume runs open.
        store.dat.flush().unwrap();
        assert_eq!(store.dat.tip_height(), Some(1200));
        let watch = WatchSet {
            hash160s: vec![Hash160::from_stored([9u8; 20])],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        };
        let net = LiveNet::new(
            Chain::Regtest,
            &dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let gap = 600u64;
        let release_after = 900usize;
        let fresh_session = |start: u64, held: bool| -> ScanSession {
            let mk = |held: bool| {
                let mut peer = MatchAllPeer::new(blocks.clone());
                if held {
                    peer = peer.with_held(gap, release_after);
                }
                peer
            };
            ScanSession {
                store_dir: dir.clone(),
                endpoints: Vec::new(),
                next_start: start,
                watch: watch.clone(),
                batch_base: start,
                frontier: 0,
                events: Vec::new(),
                handed: std::collections::HashSet::new(),
                peer_eps: Vec::new(),
                scanner: Scanner::new(
                    StoreHeaders {
                        store: Rc::new(Store::open_cold(&dir, 1).unwrap()),
                    },
                    vec![Box::new(mk(held)) as Box<dyn ScanPeer>, Box::new(mk(held))],
                    watch.clone(),
                    [9u8; 32],
                    StdRng::seed_from_u64(1),
                    Box::new(|| 1_700_000_000),
                    start,
                    ScanControl::default(),
                )
                .unwrap(),
                bans_persisted: std::collections::BTreeSet::new(),
                switch: SwitchState::default(),
                forks: ForkWatch::default(),
            }
        };
        let drive_to_done = |net: &LiveNet, sess: &mut ScanSession, ledger: &mut Ledger| {
            let mut guard = 0;
            loop {
                guard += 1;
                assert!(guard < 10_000, "scan did not finish");
                let b = net.drive_batch(sess).unwrap();
                collect(&b, ledger);
                if b.done {
                    return;
                }
            }
        };

        // --- reference: one uncut scan over 1..=1200 (no hold) ---
        let ledger_ref = {
            let mut sess = fresh_session(1, false);
            let mut ledger = Vec::new();
            drive_to_done(&net, &mut sess, &mut ledger);
            assert_eq!(ledger.len(), 2400, "2 txs per block x 1200 blocks");
            dedupe(&mut ledger);
            ledger
        };

        // --- cut run: 600 held; batch 1 persists 500 (below the gap);
        // the deadline trips; the cut lands after 600 is booked ---
        let mut ledger_cut = Vec::new();
        let (b1_scanned, b2_scanned, cut) = {
            let flag = Arc::new(AtomicBool::new(false));
            let trip = Arc::new(AtomicUsize::new(usize::MAX));
            let pops = Arc::new(AtomicUsize::new(0));
            let store = Store::open_cold(&dir, 1).unwrap();
            let held_peer = |blocks: Vec<ReproBlock>| {
                Box::new(
                    MatchAllPeer::new(blocks)
                        .with_held(gap, release_after)
                        .with_stop_trip(Arc::clone(&trip), Arc::clone(&flag), Arc::clone(&pops)),
                ) as Box<dyn ScanPeer>
            };
            let scanner = Scanner::new(
                StoreHeaders {
                    store: Rc::new(store),
                },
                vec![held_peer(blocks.clone()), held_peer(blocks.clone())],
                watch.clone(),
                [9u8; 32],
                StdRng::seed_from_u64(1),
                Box::new(|| 1_700_000_000),
                1,
                ScanControl {
                    stop: Arc::clone(&flag),
                    pause: Arc::new(AtomicBool::new(false)),
                },
            )
            .unwrap();
            let mut cut_sess = ScanSession {
                store_dir: dir.clone(),
                endpoints: Vec::new(),
                next_start: 1,
                watch: watch.clone(),
                batch_base: 1,
                frontier: 0,
                events: Vec::new(),
                handed: std::collections::HashSet::new(),
                peer_eps: Vec::new(),
                scanner,
                bans_persisted: std::collections::BTreeSet::new(),
                switch: SwitchState::default(),
                forks: ForkWatch::default(),
            };

            // Batch 1: the first 500 fully-scanned blocks close and
            // persist — BELOW the gap.
            let b1 = net.drive_batch(&mut cut_sess).unwrap();
            assert!(!b1.done);
            assert_eq!(b1.scanned, SCAN_PERSIST_BLOCKS, "first close at 500");
            assert!(b1.scanned < gap, "batch 1 closes BELOW the gap ({gap})");
            collect(&b1, &mut ledger_cut);
            // The deadline trips on the next poll (after >= 500 blocks,
            // before the old 2,000-block boundary).
            trip.store(pops.load(Ordering::SeqCst) / 2 + 1, Ordering::SeqCst);
            // Batch 2: the frontier stalls at 599 while 600 is
            // unbooked (601..=900 confirm ahead of it); once 600 is
            // booked the frontier crosses 1,000 and the close lands —
            // only AFTER the gap is covered.
            let b2 = net.drive_batch(&mut cut_sess).unwrap();
            assert!(!b2.done);
            assert_eq!(
                b2.scanned, 1000,
                "the next close lands at 1000, after 600 is booked"
            );
            collect(&b2, &mut ledger_cut);
            // Batch 3: the stop flag reaches the scanner's next batch
            // boundary — the defence-start request after pass 1
            // completes — and cancels the run.
            let err = net.drive_batch(&mut cut_sess).unwrap_err();
            assert!(
                matches!(err, LiveError::Cancelled),
                "the deadline cut is a clean cancel, got {err:?}"
            );
            let cut = cut_sess
                .scanner
                .progress()
                .iter()
                .max()
                .copied()
                .unwrap_or(0);
            assert_eq!(cut, 1200, "cut at the pass-1 tip: every block fully booked");
            (b1.scanned, b2.scanned, cut)
        };
        assert_eq!(b1_scanned, SCAN_PERSIST_BLOCKS);
        assert!(
            !((b1_scanned + 1)..gap).contains(&b2_scanned) || b2_scanned >= gap,
            "no persisted frontier may sit between the first mark and the gap"
        );
        assert_eq!(cut, 1200);

        // --- resume run: from the FIRST persisted frontier + 1 — the
        // cut right after batch 1 resumes HERE, re-covering the held
        // block ---
        let mut sess = fresh_session(b1_scanned + 1, false);
        drive_to_done(&net, &mut sess, &mut ledger_cut);
        dedupe(&mut ledger_cut);

        assert_eq!(
            ledger_cut, ledger_ref,
            "resuming from below the gap must re-cover it and reproduce the uncut ledger"
        );
        let rows_at_gap = ledger_cut.iter().filter(|r| r.0 == gap).count();
        assert_eq!(
            rows_at_gap, 2,
            "height {gap}'s two txs are booked — the gap was re-covered"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P4-G-F3 (R2's non-blocking note on F2): the first of 9 handles never
    /// answers while the other 8 answer at once — the pass returns the 8
    /// after the 2 s grace (~2 s), NOT after the straggler's 10 s timeout.
    /// Paused tokio time makes the straggler's sleep a virtual 10 s.
    #[tokio::test(start_paused = true)]
    async fn handshake_grace_pass_returns_at_eight_successes_plus_grace() {
        let ep = |i: u8| Endpoint::new(format!("10.0.{i}.1"), 10226);
        let mut handles = Vec::new();
        // Peer 0 never answers within the pass window: its task sits out
        // the full per-attempt connect/handshake budget (10 s).
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            (ep(0), Some(1), 10_000)
        }));
        // Peers 1..=8 answer at once (t = 0).
        for i in 1..=8u8 {
            handles.push(tokio::spawn(async move {
                (ep(i), Some(1_000_000 + i as u64), 5)
            }));
        }
        let t0 = tokio::time::Instant::now();
        let out = handshake_grace_pass("test", handles).await;
        let elapsed = t0.elapsed();
        // 8 peers back, the straggler left behind (its late result is
        // discarded when the pass ends).
        assert_eq!(out.len(), 8);
        assert!(
            out.iter()
                .all(|(e, h, _)| e.host != "10.0.0.1" && h.is_some()),
            "straggler must not be in the result: {out:?}"
        );
        // ~2 s (8th success + grace), not the straggler's 10 s.
        assert_eq!(elapsed.as_millis(), 2_000, "grace timing off: {elapsed:?}");
    }

    /// Fewer than 8 peers succeed: the pass waits for EVERY task (no grace
    /// starts) and reports all of them, successes and failures alike.
    #[tokio::test(start_paused = true)]
    async fn handshake_grace_pass_waits_for_all_when_under_eight_succeed() {
        let ep = |i: u8| Endpoint::new(format!("10.1.{i}.1"), 10226);
        let mut handles = Vec::new();
        // 3 fast successes, 2 tasks that fail late (connect timeout, 10 s).
        for i in 0..3u8 {
            handles.push(tokio::spawn(
                async move { (ep(i), Some(500 + i as u64), 3) },
            ));
        }
        for i in 3..5u8 {
            handles.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                (ep(i), None, 10_000)
            }));
        }
        let t0 = tokio::time::Instant::now();
        let out = handshake_grace_pass("test", handles).await;
        let elapsed = t0.elapsed();
        assert_eq!(out.len(), 5, "all five results must be reported: {out:?}");
        assert_eq!(out.iter().filter(|(_, h, _)| h.is_some()).count(), 3);
        assert_eq!(
            elapsed.as_millis(),
            10_000,
            "must wait for the late tasks: {elapsed:?}"
        );
    }

    /// Eight endpoints, one dead (its task sits out the full 10 s connect
    /// timeout): the pass returns the 7 live peers after the 2 s grace, NOT
    /// after the dead peer's 10 s (P4-G-F12 — once enough peers have answered,
    /// a straggler can't hold the pass for its full connect timeout).
    #[tokio::test(start_paused = true)]
    async fn handshake_grace_pass_does_not_wait_out_a_dead_peer() {
        let ep = |i: u8| Endpoint::new(format!("10.2.{i}.1"), 10226);
        let mut handles = Vec::new();
        // Peer 0 is dead: its task sits out the full per-attempt budget (10 s).
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            (ep(0), None, 10_000)
        }));
        // Peers 1..=7 answer at once (t = 0): 7 successes. On an 8-endpoint
        // pool the grace arms at the 7th (total - 1), not the 8th.
        for i in 1..=7u8 {
            handles.push(tokio::spawn(async move {
                (ep(i), Some(1_000_000 + i as u64), 5)
            }));
        }
        let t0 = tokio::time::Instant::now();
        let out = handshake_grace_pass("test", handles).await;
        let elapsed = t0.elapsed();
        // 7 peers back (the dead one's late result is discarded); ~2 s grace,
        // NOT the dead peer's 10 s.
        assert_eq!(out.len(), 7, "the 7 live peers must come back: {out:?}");
        assert!(
            out.iter().all(|(_, h, _)| h.is_some()),
            "the dead peer must not be in the result: {out:?}"
        );
        assert_eq!(elapsed.as_millis(), 2_000, "grace timing off: {elapsed:?}");
    }

    /// One scripted handshake: it settles after `ms`, up or not.
    fn scripted_dial(
        i: usize,
        ms: u64,
        up: bool,
    ) -> tokio::task::JoinHandle<(Endpoint, Option<u64>, u64)> {
        let ep = Endpoint::new(format!("10.{i}.0.1"), 10226);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            (ep, up.then_some(1_000_000), ms)
        })
    }

    /// Run a fill pass for eight peers over `dials` ((ms, up) each): the
    /// peers up, and how long it took.
    async fn fill_pass(dials: &[(u64, bool)], have: usize) -> (usize, u64) {
        let handles = dials
            .iter()
            .enumerate()
            .map(|(i, &(ms, up))| scripted_dial(i, ms, up))
            .collect();
        let t0 = tokio::time::Instant::now();
        let out = handshake_fill_pass("test", handles, OUTBOUND_PEERS, OUTBOUND_PEERS, have).await;
        let up = out.iter().filter(|(_, h, _)| h.is_some()).count();
        (up, t0.elapsed().as_millis() as u64)
    }

    /// P6-X107 7b: 24 candidates, 16 of them dead: the pass keeps the 8
    /// that answer and ends at the 8th, at once.
    #[tokio::test(start_paused = true)]
    async fn fill_pass_ends_at_the_eighth_of_twenty_four() {
        // Every third candidate is up: answers at 10, 40, ... 220 ms.
        let dials: Vec<(u64, bool)> = (0..24u64)
            .map(|i| {
                if i % 3 == 0 {
                    (10 + 10 * i, true)
                } else {
                    (4_000, false)
                }
            })
            .collect();
        assert_eq!(fill_pass(&dials, 0).await, (8, 220));
        // All 24 up: eight are kept, the late ones are dropped.
        let dials: Vec<(u64, bool)> = (0..24u64).map(|i| (10 + i, true)).collect();
        assert_eq!(fill_pass(&dials, 0).await, (8, 17));
        // Three are known already: five more end it.
        assert_eq!(fill_pass(&dials, 3).await, (5, 14));
    }

    /// P6-X107 7b: 24 candidates, 3 alive: the pass ends when the dead ones
    /// have settled (4 s), with the 3.
    #[tokio::test(start_paused = true)]
    async fn fill_pass_with_three_alive_ends_as_before() {
        let dials: Vec<(u64, bool)> = (0..24usize)
            .map(|i| {
                if [2, 11, 20].contains(&i) {
                    (50, true)
                } else {
                    (4_000, false)
                }
            })
            .collect();
        assert_eq!(fill_pass(&dials, 0).await, (3, 4_000));
        // Nobody up: every task is waited for, as before.
        assert_eq!(fill_pass(&[(4_000, false); 24], 0).await, (0, 4_000));
    }

    /// P6-X107 7b: seven up arm the 2 s grace, as before; the eighth ends
    /// it early.
    #[tokio::test(start_paused = true)]
    async fn fill_pass_keeps_the_grace_at_seven() {
        let mut dials = vec![(100, true); 7];
        dials.extend([(4_000, false); 17]);
        assert_eq!(fill_pass(&dials, 0).await, (7, 2_100));
        dials[20] = (700, true);
        assert_eq!(fill_pass(&dials, 0).await, (8, 700));
    }

    /// P6-X107: the extra candidates never hold a round whose first eight
    /// have settled for more than half a second.
    #[tokio::test(start_paused = true)]
    async fn fill_pass_does_not_wait_for_the_extra_candidates() {
        let mut dials = vec![(200, true), (300, true)];
        dials.extend([(300, false); 6]);
        dials.extend([(10_000, true); 16]);
        assert_eq!(fill_pass(&dials, 0).await, (2, 800));
    }

    /// P6-X107 7b: a small pool (one regtest node; eight fixed peers) runs
    /// the old rule, untouched.
    #[tokio::test(start_paused = true)]
    async fn fill_pass_leaves_a_small_pool_alone() {
        assert_eq!(fill_pass(&[(5, true)], 0).await, (1, 5));
        assert_eq!(fill_pass(&[(4_000, false)], 0).await, (0, 4_000));
        // One dead among eight: the grace of the old rule.
        let mut dials = vec![(5, true); 7];
        dials.push((10_000, false));
        assert_eq!(fill_pass(&dials, 0).await, (7, 2_005));
    }

    // ----------------------------------------------------------------
    // P6-X107 — a running scan session changes its peers
    // ----------------------------------------------------------------

    use crate::scan::speed::Probe;

    /// How a scripted node answers as a scan peer: one message per `gap_ms`
    /// of the test's clock, `answers` in all (then it says nothing).
    #[derive(Clone, Copy)]
    struct Pace {
        gap_ms: u64,
        answers: usize,
    }

    impl Pace {
        /// What it shows in a speed check.
        fn shows(&self) -> Probe {
            let ms = (200 * self.gap_ms).clamp(100, 2000);
            let blocks = self
                .answers
                .min((ms / self.gap_ms.max(1)).min(200) as usize) as u64;
            Probe::Served { blocks, ms }
        }
    }

    /// 50 blocks/s: one per poll of two peers, 10 ms each.
    const QUICK: Pace = Pace {
        gap_ms: 0,
        answers: usize::MAX,
    };
    /// 2.5 blocks/s: 500 blocks take 200 s.
    const SLOW: Pace = Pace {
        gap_ms: 400,
        answers: usize::MAX,
    };

    /// An [`FpPeer`] at a [`Pace`]. Every poll moves the test's clock on by
    /// 10 ms. One with nothing to say (but not a mute one) says so once (the
    /// scanner asks for missing txs then), and sends an empty `inv` after
    /// that, which the scanner ignores, so no step sleeps.
    struct PacedPeer {
        host: String,
        inner: FpPeer,
        pace: Pace,
        clock_ms: Arc<AtomicU64>,
        time: Rc<RigTime>,
        asked: std::collections::VecDeque<u64>,
        due_ms: u64,
        dry: bool,
        gone: bool,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for PacedPeer {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    impl ScanPeer for PacedPeer {
        fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
            self.inner.load_filter(filter)
        }
        fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            for h in heights {
                self.asked.push_back(*h);
                self.inner.request_filtered_blocks(&[*h])?;
                let txs: Vec<RawTx> = self.inner.blocks[(*h - 1) as usize]
                    .ids
                    .iter()
                    .filter(|id| !self.time.kept.borrow().contains(id))
                    .filter_map(|id| self.inner.by_txid.get(id))
                    .filter(|tx| self.inner.matches(tx))
                    .cloned()
                    .collect();
                self.inner
                    .pending
                    .extend(txs.into_iter().map(ScanMessage::Tx));
            }
            Ok(())
        }
        fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
            let kept = self.time.kept.borrow();
            let given: Vec<Hash256> = txids
                .iter()
                .filter(|id| !kept.contains(id))
                .copied()
                .collect();
            self.inner.request_txs(&given)
        }
        fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
            self.inner.add_elements(items)
        }
        fn next_message(&mut self) -> Option<ScanMessage> {
            let poll = self.time.poll_ms.get();
            let now = self.clock_ms.fetch_add(poll, Ordering::Relaxed);
            if self.gone || self.pace.answers == 0 {
                return None;
            }
            if self.time.inv.borrow_mut().remove(&self.host) {
                return Some(ScanMessage::Inv(Vec::new()));
            }
            // A block's txs come right behind it; only blocks take time.
            let block = matches!(
                self.inner.pending.front(),
                Some(ScanMessage::MerkleBlock(_))
            );
            let wait = now < self.due_ms && block;
            let msg = if wait {
                None
            } else {
                self.inner.next_message()
            };
            let Some(msg) = msg else {
                let was_dry = std::mem::replace(&mut self.dry, true);
                return was_dry.then(|| ScanMessage::Inv(Vec::new()));
            };
            self.dry = false;
            if matches!(msg, ScanMessage::MerkleBlock(_)) {
                self.pace.answers -= 1;
                let next = self.asked.pop_front().unwrap() + 1;
                let dense = self
                    .time
                    .dense
                    .get()
                    .is_some_and(|(a, b)| (a..b).contains(&next));
                let factor = if dense { 6 } else { 1 };
                // P6-X167: the block it serves next (asked again after a
                // re-partition, it need not be the one after this).
                let upcoming = self.asked.front().copied().unwrap_or(next);
                let heavy = self.time.heavy_ms(&self.host, upcoming);
                self.due_ms = now + heavy.unwrap_or(factor * self.pace.gap_ms);
            }
            Some(msg)
        }
        fn exhausted(&self) -> bool {
            self.gone
        }
        fn disconnect(&mut self) {
            self.gone = true;
        }
    }

    /// What all peers of a rig have in common: the time, mostly.
    struct RigTime {
        /// A poll takes this long.
        poll_ms: std::cell::Cell<u64>,
        /// A stretch of the chain that takes six times as long.
        dense: std::cell::Cell<Option<(u64, u64)>>,
        /// Txs that no peer delivers.
        kept: std::cell::RefCell<BTreeSet<Hash256>>,
        /// The next message of these is an `inv`.
        inv: std::cell::RefCell<BTreeSet<String>>,
        /// P6-X167: see [`HeavyStretch`].
        heavy: std::cell::RefCell<Option<HeavyStretch>>,
    }

    /// P6-X167: a stretch of heavy blocks `[from, to)`, and how long one of
    /// them takes each host named (the others serve it at their pace).
    type HeavyStretch = (u64, u64, BTreeMap<String, u64>);

    impl RigTime {
        /// P6-X167: how long block `h` takes `host`, if it is heavy for it.
        fn heavy_ms(&self, host: &str, h: u64) -> Option<u64> {
            let heavy = self.heavy.borrow();
            let (from, to, ms) = heavy.as_ref()?;
            (*from..*to).contains(&h).then(|| ms.get(host).copied())?
        }
    }

    /// The peers dialed so far: host, and whether it was dropped.
    type ScriptedPeers = Rc<std::cell::RefCell<Vec<(String, Arc<AtomicBool>)>>>;

    /// A chain in a store, a [`LiveNet`] over `hosts`, and their scripted
    /// dials. Every 200th block pays the wallet.
    struct SwitchRig {
        net: LiveNet,
        blocks: u64,
        dir: PathBuf,
        watch: WatchSet,
        paces: Rc<std::cell::RefCell<BTreeMap<String, Pace>>>,
        clock_ms: Arc<AtomicU64>,
        time: Rc<RigTime>,
        peers: ScriptedPeers,
        paid: BTreeSet<Hash256>,
        seen: BTreeSet<Hash256>,
        /// P6-X157-f1: every tx the batches handed, in order (txid, height).
        handed: Vec<(Hash256, u64)>,
        withheld: Vec<(Hash256, u64)>,
        next: u64,
    }

    /// The tx that pays the wallet of a [`SwitchRig`] in block `h`.
    fn pays_at(h: u64) -> RawTx {
        repro_receive_tx(10_000_000 + h as u32, Hash160::from_stored([11u8; 20]))
    }

    const SWITCH_BLOCKS: u64 = 4600;

    impl SwitchRig {
        fn new(tag: &str, hosts: &[(&str, Option<Pace>)]) -> Self {
            Self::over(tag, hosts, SWITCH_BLOCKS)
        }

        fn over(tag: &str, hosts: &[(&str, Option<Pace>)], nblocks: u64) -> Self {
            Self::keyed(tag, hosts, nblocks, None)
        }

        /// P6-X157-f1: with `key`, the wallet's key is that pubkey (the
        /// payments go to its hash160, the watch holds both) and every 200th
        /// block from 100 holds a spend by it.
        fn keyed(
            tag: &str,
            hosts: &[(&str, Option<Pace>)],
            nblocks: u64,
            key: Option<&[u8]>,
        ) -> Self {
            let dir = repro_temp_dir(tag);
            let mine = key.map_or(Hash160::from_stored([11u8; 20]), |k| {
                Hash160::from_stored(rl_primitives::hash::hash160(k))
            });
            let mut extras = vec![Vec::new(); nblocks as usize];
            let mut paid = BTreeSet::new();
            for h in (200..=nblocks).step_by(200) {
                let tx = repro_receive_tx(10_000_000 + h as u32, mine);
                paid.insert(tx.txid());
                extras[(h - 1) as usize].push(tx);
            }
            for h in (100..=nblocks).step_by(200) {
                let Some(k) = key else { break };
                let prev = OutPoint {
                    txid: Hash256::from_stored([7u8; 32]),
                    vout: h as u32,
                };
                let tx = x157_spend(prev, k, h as u32);
                paid.insert(tx.txid());
                extras[(h - 1) as usize].push(tx);
            }
            let (blocks, by_txid) = repro_chain_extras(nblocks, 1, &extras);
            let mut store = Store::open_cold(&dir, 1).unwrap();
            for b in &blocks {
                store.append(&b.header).unwrap();
            }
            store.dat.flush().unwrap();
            drop(store);
            let net = LiveNet::new(
                Chain::Regtest,
                &dir,
                hosts.iter().map(|(h, _)| (h.to_string(), 22)).collect(),
                None,
            )
            .unwrap();
            let paces: BTreeMap<String, Pace> = hosts
                .iter()
                .filter_map(|(h, p)| p.map(|p| (h.to_string(), p)))
                .collect();
            let paces = Rc::new(std::cell::RefCell::new(paces));
            let clock_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
            let time = Rc::new(RigTime {
                poll_ms: std::cell::Cell::new(10),
                dense: std::cell::Cell::new(None),
                kept: std::cell::RefCell::default(),
                inv: std::cell::RefCell::default(),
                heavy: std::cell::RefCell::default(),
            });
            let peers = Rc::new(std::cell::RefCell::new(Vec::new()));
            let dial = {
                let (paces, clock_ms, peers) =
                    (Rc::clone(&paces), Arc::clone(&clock_ms), Rc::clone(&peers));
                let time = Rc::clone(&time);
                move |ep: &Endpoint| {
                    let pace = paces.borrow().get(&ep.host).copied()?;
                    let dropped = Arc::new(AtomicBool::new(false));
                    peers
                        .borrow_mut()
                        .push((ep.host.clone(), Arc::clone(&dropped)));
                    let zero = Arc::new(AtomicUsize::new(0));
                    Some(Box::new(PacedPeer {
                        host: ep.host.clone(),
                        inner: FpPeer::new(
                            blocks.clone(),
                            by_txid.clone(),
                            Arc::clone(&zero),
                            zero,
                            Arc::new(std::sync::Mutex::new(None)),
                        ),
                        pace,
                        clock_ms: Arc::clone(&clock_ms),
                        time: Rc::clone(&time),
                        asked: std::collections::VecDeque::new(),
                        due_ms: 0,
                        dry: false,
                        gone: false,
                        dropped,
                    }) as Box<dyn ScanPeer>)
                }
            };
            let speed = {
                let paces = Rc::clone(&paces);
                move |ep: &Endpoint| match paces.borrow().get(&ep.host) {
                    Some(p) => p.shows(),
                    None => Probe::Dead("scripted: dead".to_owned()),
                }
            };
            let hello = {
                let paces = Rc::clone(&paces);
                move |ep: &Endpoint| {
                    let up = paces.borrow().contains_key(&ep.host);
                    up.then_some(Duration::from_millis(10))
                }
            };
            SCRIPTED_DIALS.set(Some(ScriptedDials {
                dial: Box::new(dial),
                up: Vec::new(),
                speed: Box::new(speed),
                hello: Box::new(hello),
                real: None,
                log: Vec::new(),
                clock_ms: Arc::clone(&clock_ms),
            }));
            SwitchRig {
                net,
                blocks: nblocks,
                dir,
                watch: WatchSet {
                    hash160s: vec![mine],
                    outpoints: Vec::new(),
                    keyed: Default::default(),
                    pubkeys: key.map(|k| vec![k.to_vec()]).unwrap_or_default(),
                },
                paces,
                clock_ms,
                time,
                peers,
                paid,
                seen: BTreeSet::new(),
                handed: Vec::new(),
                withheld: Vec::new(),
                next: 1,
            }
        }

        /// Seconds since the rig was built.
        fn secs(&self) -> u32 {
            (self.clock_ms.load(Ordering::Relaxed) / 1000 - 1_700_000_000) as u32
        }

        /// The next batch; `true` when the scan is done. The frontier never
        /// goes back.
        fn batch(&mut self) -> bool {
            let b = self.net.scan_batch(&self.watch, self.next).unwrap();
            assert!(b.scanned + 1 >= self.next, "the frontier went back");
            self.next = b.scanned + 1;
            self.withheld.extend(b.withheld);
            for ev in b.events {
                if let ScanEvent::Tx { tx, height, .. } = ev {
                    self.seen.insert(tx.txid());
                    self.handed.push((tx.txid(), height));
                }
            }
            b.done
        }

        fn finish(&mut self) {
            while !self.batch() {}
            assert_eq!(self.next, self.blocks + 1);
            assert!(
                self.paid.is_subset(&self.seen),
                "a payment was missed: {} of {}",
                self.paid.intersection(&self.seen).count(),
                self.paid.len()
            );
        }

        /// `host` answers again; the dial memory knows it (a header pass
        /// reached it).
        fn revive(&self, host: &str, pace: Pace) {
            self.paces.borrow_mut().insert(host.to_string(), pace);
            self.forget_failure(host);
        }

        fn forget_failure(&self, host: &str) {
            self.net
                .record_dial(&Endpoint::new(host.to_string(), 22), true);
        }

        /// `host` does not answer the next dial, and is up when a speed check
        /// asks, which needs no batch boundary.
        fn revive_when_asked(&self, host: &'static str, pace: Pace) {
            self.paces.borrow_mut().remove(host);
            self.net
                .record_dial(&Endpoint::new(host.to_string(), 22), false);
            SCRIPTED_DIALS.with_borrow_mut(|d| {
                let paces = Rc::clone(&self.paces);
                d.as_mut().unwrap().speed = Box::new(move |_| {
                    paces.borrow_mut().insert(host.to_string(), pace);
                    pace.shows()
                });
            });
        }

        /// Everything dialed so far: (second, host).
        fn dials(&self) -> Vec<(u32, String)> {
            SCRIPTED_DIALS.with_borrow(|d| {
                d.as_ref()
                    .unwrap()
                    .log
                    .iter()
                    .map(|(t, h)| (t - 1_700_000_000, h.clone()))
                    .collect()
            })
        }

        /// The hosts of the scan's peers right now.
        fn connected(&self) -> Vec<String> {
            let mut up: Vec<String> = self
                .peers
                .borrow()
                .iter()
                .filter(|(_, dropped)| !dropped.load(Ordering::Relaxed))
                .map(|(h, _)| h.clone())
                .collect();
            up.sort();
            up
        }

        /// The hosts of the scan's peers, by slot.
        fn slots(&self) -> Vec<String> {
            SCAN_SESSION.with(|slot| {
                let sess = slot.take().unwrap();
                let hosts = sess.peer_eps.iter().map(|ep| ep.host.clone()).collect();
                slot.set(Some(sess));
                hosts
            })
        }

        fn slow_marks(&self) -> Vec<String> {
            self.net.slow_peers().until.keys().cloned().collect()
        }

        /// What was dialed, without the times.
        fn dialed(&self) -> Vec<String> {
            self.dials().into_iter().map(|(_, what)| what).collect()
        }
    }

    impl Drop for SwitchRig {
        fn drop(&mut self) {
            SCAN_SESSION.with(|slot| drop(slot.take()));
            SCRIPTED_DIALS.set(None);
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    const A: &str = "10.1.0.1";
    const B: &str = "10.2.0.1";
    const C: &str = "10.3.0.1";
    const D: &str = "10.4.0.1";

    /// P6-X107 7c: two scan peers, one of them slow, and a third one that
    /// comes up later: at the first batch boundary after the slow one has
    /// held the scan up for LAG_SECS the session is replaced, from its
    /// frontier, and nothing is lost.
    #[test]
    fn a_slow_peer_at_the_floor_is_replaced() {
        let mut rig = SwitchRig::new("x107-slow", &[(A, Some(QUICK)), (B, Some(SLOW)), (C, None)]);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, B]);
        // The quick one is through its window at 40 s; batch 0 is complete
        // at 200 s. The third peer is up by then.
        assert!((195..215).contains(&rig.secs()), "{}", rig.secs());
        rig.revive(C, QUICK);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, C], "{:?}", rig.dials());
        // Batch 1 came from the new pair: 500 blocks at 50 blocks/s.
        assert!(rig.secs() < 240, "{}", rig.secs());
        assert_eq!(rig.slow_marks(), [format!("{B}:22")]);
        rig.finish();
        assert!(rig.dials().iter().all(|(t, _)| *t < 240));
    }

    /// P6-X107 7c: with no third candidate both peers stay and nobody is
    /// dialed again.
    #[test]
    fn without_a_third_candidate_the_slow_peer_stays() {
        let mut rig = SwitchRig::new("x107-pair", &[(A, Some(QUICK)), (B, Some(SLOW))]);
        while rig.next <= 2000 {
            assert!(!rig.batch());
            assert_eq!(rig.connected(), [A, B]);
        }
        assert_eq!(rig.dials().len(), 2, "{:?}", rig.dials());
        assert!(rig.slow_marks().is_empty());
        // The rest at full speed.
        rig.paces.borrow_mut().clear();
    }

    /// P6-X107 7c: the third candidate is dead every time: the old session
    /// goes on, nobody is marked, and the tries are 60 s apart.
    #[test]
    fn a_dial_that_finds_nothing_keeps_the_session() {
        // A slow peer at 10 blocks/s: a boundary every 50 s.
        let slow = Pace {
            gap_ms: 100,
            answers: usize::MAX,
        };
        let mut rig = SwitchRig::new("x107-dead", &[(A, Some(QUICK)), (B, Some(slow)), (C, None)]);
        while rig.next <= 2000 {
            assert!(!rig.batch());
            assert_eq!(rig.connected(), [A, B]);
            rig.forget_failure(C);
        }
        let (tries, what): (Vec<u32>, Vec<String>) = rig.dials().into_iter().skip(3).unzip();
        assert!(!tries.is_empty(), "{:?}", rig.dials());
        // Nobody is dialed: the check finds the third one dead.
        assert!(what.iter().all(|w| w == "speed check of 2"), "{what:?}");
        assert!(
            tries.windows(2).all(|w| w[1] - w[0] >= 60),
            "tries at {tries:?}"
        );
        assert!(rig.slow_marks().is_empty());
    }

    /// P6-X107 7c: the replacement is slow too (at the floor the best there
    /// is will do) and a fourth peer comes up: the next replacement waits for
    /// 60 s, and the slow ones are not dialed next to two good ones.
    #[test]
    fn replacements_are_sixty_seconds_apart() {
        let slow = Pace {
            gap_ms: 100,
            answers: usize::MAX,
        };
        let mut rig = SwitchRig::new(
            "x107-again",
            &[(A, Some(QUICK)), (B, Some(slow)), (C, None), (D, None)],
        );
        let mut changes = Vec::new();
        let mut pair = vec![A.to_string(), B.to_string()];
        while rig.next <= 2500 {
            assert!(!rig.batch());
            if rig.connected() != pair {
                pair = rig.connected();
                changes.push((rig.secs(), pair.clone()));
            }
            match changes.len() {
                0 => rig.revive(C, slow),
                _ => rig.revive(D, QUICK),
            }
        }
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[0].1, [A, C]);
        assert_eq!(changes[1].1, [A, D], "{:?}", rig.dials());
        assert!(changes[1].0 - changes[0].0 >= 60, "{changes:?}");
        assert_eq!(rig.slow_marks(), [format!("{B}:22"), format!("{C}:22")]);
        rig.finish();
    }

    /// P6-X107: a scan peer that goes mute lets no batch complete, so it is
    /// replaced inside the batch, STALL_SECS after it fell silent.
    #[test]
    fn a_mute_peer_at_the_floor_is_replaced_inside_the_batch() {
        let mute = Pace {
            gap_ms: 0,
            answers: 120,
        };
        let mut rig = SwitchRig::new(
            "x107-mute",
            &[(A, Some(QUICK)), (B, Some(mute)), (C, Some(QUICK))],
        );
        // Only A and B at first.
        rig.revive_when_asked(C, QUICK);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, C], "{:?}", rig.dials());
        // Mute from 2.4 s on, replaced 10 s later (the quick one had its
        // window confirmed by 40 s: until then both owe, and only B is
        // silent).
        assert!(rig.secs() < 40, "{}", rig.secs());
        assert_eq!(rig.slow_marks(), [format!("{B}:22")]);
        rig.finish();
    }

    /// P6-X107-f1: nobody delivers the payment in block 200, and then one of
    /// the two peers goes mute. The replaced scanner is the only one that saw
    /// the payment missing: the batch hands it out all the same, once.
    #[test]
    fn a_switch_inside_the_batch_keeps_its_withheld_payment() {
        // Both have nothing to say between two blocks, so the missing payment
        // is asked for again at once.
        let mute = Pace {
            gap_ms: 45,
            answers: 300,
        };
        let mut rig = SwitchRig::new(
            "x107-withheld",
            &[(A, Some(pace(45))), (B, Some(mute)), (C, None)],
        );
        rig.revive_when_asked(C, pace(45));
        let missing = (pays_at(200).txid(), 200);
        rig.time.kept.borrow_mut().insert(missing.0);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, C], "{:?}", rig.dials());
        assert_eq!(rig.withheld, [missing], "found at or below block 300");
        assert!(!rig.batch());
        assert!(!rig.batch());
        assert_eq!(rig.withheld, [missing], "once");
        assert!(!rig.seen.contains(&missing.0));
    }

    /// P6-X107 7d: a session of two is refilled once when a third and a
    /// fourth candidate are up; it stays at three then (one is dead), with
    /// no more dials. Two equally slow peers are not "held up" by each
    /// other.
    #[test]
    fn a_short_session_is_refilled_once() {
        let pace = Pace {
            gap_ms: 45,
            answers: usize::MAX,
        };
        let mut rig = SwitchRig::new(
            "x107-refill",
            &[(A, Some(pace)), (B, Some(pace)), (C, None), (D, None)],
        );
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, B]);
        let first = rig.dials().len();
        rig.revive(C, pace);
        rig.forget_failure(D);
        while rig.next <= 2000 {
            assert!(!rig.batch());
            rig.forget_failure(D);
        }
        assert_eq!(rig.connected(), [A, B, C], "{:?}", rig.dials());
        let later: Vec<(u32, String)> = rig.dials().split_off(first);
        assert!(later[0].0 >= 60, "not right after the start: {later:?}");
        let later: Vec<String> = later.into_iter().map(|(_, what)| what).collect();
        assert_eq!(later[0], "speed check of 4", "one refill: {later:?}");
        assert_eq!(later.len(), 4, "and three dials: {later:?}");
        assert!(rig.slow_marks().is_empty());
        rig.finish();
    }

    /// P6-X107 7d: a refill that finds nobody new leaves the session alone,
    /// and is not tried again.
    #[test]
    fn a_refill_that_finds_nobody_is_not_repeated() {
        let pace = Pace {
            gap_ms: 45,
            answers: usize::MAX,
        };
        let mut rig = SwitchRig::new(
            "x107-norefill",
            &[(A, Some(pace)), (B, Some(pace)), (C, None)],
        );
        while rig.next <= 2000 {
            assert!(!rig.batch());
            rig.forget_failure(C);
            assert_eq!(rig.connected(), [A, B]);
        }
        assert_eq!(rig.dialed().split_off(3), ["speed check of 3"]);
    }

    /// P6-X107: a refill takes nobody who serves less than half as fast as
    /// the second-fastest peer of the session, and nobody unmeasured: every
    /// peer scans every height.
    #[test]
    fn a_refill_takes_no_peer_that_slows_the_scan() {
        let pace = |gap_ms| Pace {
            gap_ms,
            answers: usize::MAX,
        };
        let mut rig = SwitchRig::new(
            "x107-refill-slow",
            &[
                (A, Some(pace(45))),
                (B, Some(pace(45))),
                (C, None),
                (D, None),
            ],
        );
        assert!(!rig.batch());
        let first = rig.dials().len();
        // C would do 19 blocks/s against 22; D says nothing in time.
        rig.revive(C, pace(105));
        rig.forget_failure(D);
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            d.as_mut().unwrap().speed = Box::new(move |ep| match ep.host.as_str() {
                D => Probe::NoAnswer,
                C => pace(105).shows(),
                _ => pace(45).shows(),
            });
        });
        while rig.next <= 2000 {
            assert!(!rig.batch());
            assert_eq!(rig.connected(), [A, B]);
        }
        assert_eq!(rig.dialed().split_off(first), ["speed check of 4"]);
        assert!(rig.slow_marks().is_empty(), "not a fifth of the median");
    }

    /// P6-X107 item 4: the measured peers are dialed first; the missing ones
    /// come from ONE handshake pass over the rest, not from dialing dead
    /// ones one by one. A peer marked slow only fills up to two.
    #[test]
    fn the_scan_dial_fills_up_from_one_handshake_pass() {
        let hosts: Vec<String> = (1..=12u8).map(|i| format!("10.{i}.0.1")).collect();
        let list: Vec<(&str, Option<Pace>)> = hosts
            .iter()
            .enumerate()
            .map(|(i, h)| (h.as_str(), [0, 1, 6, 9].contains(&i).then_some(QUICK)))
            .collect();
        let mut rig = SwitchRig::new("x107-pass", &list);
        let ep = |i: usize| Endpoint::new(hosts[i].clone(), 22);
        // Two measured ones (the second faster), and a measured one that is
        // marked slow.
        *rig.net.last_handshake_ms.lock().unwrap() = vec![(ep(0), 80), (ep(1), 20), (ep(9), 5)];
        rig.net.slow_peers().mark(&ep(9), now_unix() as u64);
        SCRIPTED_DIALS.with_borrow_mut(|d| d.as_mut().unwrap().up = vec![ep(6)]);
        assert!(!rig.batch());
        assert_eq!(
            rig.dialed(),
            ["10.2.0.1", "10.1.0.1", "pass of 9", "10.7.0.1"]
        );
        drop(rig);
        let mut rig = SwitchRig::new(
            "x107-pass-two",
            &[(A, Some(QUICK)), (B, Some(QUICK)), (C, Some(QUICK))],
        );
        for host in [B, C] {
            let ep = Endpoint::new(host.to_string(), 22);
            rig.net.slow_peers().mark(&ep, now_unix() as u64);
        }
        assert!(!rig.batch());
        assert_eq!(rig.dials().len(), 2, "{:?}", rig.dials());
        assert_eq!(rig.dials()[0].1, A);
    }

    /// The scan rig for a speed check: candidates from 10.1.0.1 on, each
    /// serving a number of blocks in two seconds. `None`: it is dead.
    fn speed_rig(tag: &str, serves: &[Option<u64>]) -> (SwitchRig, Vec<Endpoint>) {
        let hosts: Vec<String> = (1..=serves.len()).map(|i| format!("10.{i}.0.1")).collect();
        let list: Vec<(&str, Option<Pace>)> = hosts
            .iter()
            .zip(serves)
            .map(|(h, n)| (h.as_str(), n.map(|_| QUICK)))
            .collect();
        let rig = SwitchRig::over(tag, &list, 5200);
        let eps: Vec<Endpoint> = hosts.iter().map(|h| Endpoint::new(h.clone(), 22)).collect();
        // The handshake round measured them in this order.
        *rig.net.last_handshake_ms.lock().unwrap() = eps.iter().cloned().zip(1..).collect();
        let shows: BTreeMap<String, Probe> = hosts
            .iter()
            .zip(serves)
            .map(|(h, n)| {
                let probe = match n {
                    Some(blocks) => Probe::Served {
                        blocks: *blocks,
                        ms: 2000,
                    },
                    None => Probe::Dead("scripted: dead".to_owned()),
                };
                (h.clone(), probe)
            })
            .collect();
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            d.as_mut().unwrap().speed = Box::new(move |ep| shows[&ep.host].clone());
        });
        (rig, eps)
    }

    /// P6-X107 8: a long scan asks 12 candidates how fast they serve and
    /// takes the four fastest, fastest first. Who serves less than a fifth
    /// of the median is marked, a quick one loses its mark, and the dead one
    /// is left alone for a while. The screens hear of it, also when the dial
    /// fails.
    #[test]
    fn a_long_scan_takes_the_four_fastest_peers() {
        // The one that is far ahead of the others makes nobody slow.
        let serves: [u64; 14] = [
            120, 900, 20, 800, 0, 500, 700, 600, 550, 450, 400, 350, 10_000, 300,
        ];
        let mut serves: Vec<Option<u64>> = serves.map(Some).to_vec();
        serves[10] = None;
        let (mut rig, eps) = speed_rig("x107-speed", &serves);
        rig.net.slow_peers().mark(&eps[3], now_unix() as u64);
        let me = std::thread::current().id();
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        set_peer_search_observer(Some(Arc::new({
            let told = Arc::clone(&told);
            move |on| {
                if std::thread::current().id() == me {
                    told.lock().unwrap().push(on);
                }
            }
        })));
        assert!(!rig.batch());
        // The marked one was the last of the list, so it was not asked, and
        // the fourteenth neither.
        assert_eq!(
            rig.dialed(),
            [
                "speed check of 12",
                "10.13.0.1",
                "10.2.0.1",
                "10.7.0.1",
                "10.8.0.1"
            ]
        );
        let marks = |rig: &SwitchRig| rig.slow_marks();
        assert_eq!(marks(&rig), ["10.3.0.1:22", "10.4.0.1:22", "10.5.0.1:22"]);
        assert!(!rig.net.dialable(&eps[10..11], 0).contains(&eps[10]));
        assert_eq!(*told.lock().unwrap(), [true, false]);
        told.lock().unwrap().clear();

        // The next session: the marked ones are asked last. Two quick ones
        // are not found among the first twelve, so the others are asked too,
        // and the quick one loses its mark. With two quick ones the others
        // are not needed.
        let shows = |ep: &Endpoint| match ep.host.as_str() {
            "10.5.0.1" | "10.1.0.1" => QUICK.shows(),
            _ => SLOW.shows(),
        };
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            let d = d.as_mut().unwrap();
            d.log.clear();
            d.speed = Box::new(shows);
        });
        SCAN_SESSION.with(|slot| drop(slot.take()));
        rig.next = 1;
        assert!(!rig.batch());
        let dialed = rig.dialed();
        assert_eq!(dialed[..2], ["speed check of 12", "speed check of 1"]);
        assert_eq!(dialed[2..], ["10.1.0.1", "10.5.0.1"]);
        assert_eq!(marks(&rig), ["10.3.0.1:22", "10.4.0.1:22"]);

        // One quick peer: one of the slow ones fills up, not more. And when
        // the dial fails the screens are told that too.
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            let d = d.as_mut().unwrap();
            d.log.clear();
            d.speed = Box::new(|ep| match ep.host.as_str() {
                "10.6.0.1" => QUICK.shows(),
                _ => SLOW.shows(),
            });
        });
        SCAN_SESSION.with(|slot| drop(slot.take()));
        rig.next = 1;
        assert!(!rig.batch());
        let dialed = rig.dialed();
        assert_eq!(dialed[2], "10.6.0.1", "{dialed:?}");
        assert_eq!(dialed.len(), 4, "{dialed:?}");
        told.lock().unwrap().clear();
        rig.paces.borrow_mut().clear();
        SCAN_SESSION.with(|slot| drop(slot.take()));
        assert!(rig.net.scan_batch(&rig.watch, 1).is_err(), "nobody is up");
        assert_eq!(*told.lock().unwrap(), [true, false]);
        set_peer_search_observer(None);
    }

    /// P6-X107 8: nobody served anything in time (a slow way to the
    /// network): nobody is marked, and the dial goes as without a check.
    #[test]
    fn a_group_that_serves_nothing_is_dialed_as_before() {
        let (mut rig, _) = speed_rig("x107-speed-none", &[Some(0); 6]);
        assert!(!rig.batch());
        assert_eq!(
            rig.dialed(),
            [
                "speed check of 6",
                "10.1.0.1",
                "10.2.0.1",
                "10.3.0.1",
                "10.4.0.1"
            ]
        );
        assert!(rig.slow_marks().is_empty());
        // Everyone equally slow: the same.
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            let d = d.as_mut().unwrap();
            d.log.clear();
            d.speed = Box::new(|_| SLOW.shows());
        });
        SCAN_SESSION.with(|slot| drop(slot.take()));
        rig.next = 1;
        assert!(!rig.batch());
        assert_eq!(rig.dials().len(), 5, "{:?}", rig.dials());
        assert!(rig.slow_marks().is_empty());
    }

    /// Five candidates for a long scan, A to E, with what each shows in the
    /// speed check (blocks in two seconds) and how D and E, and the others,
    /// serve. The first four are the session, E is on the bench. A poll takes
    /// 1 ms.
    fn bench_rig(tag: &str, others: Pace, d: Pace, e: Option<Pace>) -> SwitchRig {
        let hosts = [
            (A, Some(others)),
            (B, Some(others)),
            (C, Some(others)),
            (D, Some(d)),
            (E, e),
        ];
        let rig = SwitchRig::over(tag, &hosts, 6000);
        rig.time.poll_ms.set(1);
        SCRIPTED_DIALS.with_borrow_mut(|dials| {
            dials.as_mut().unwrap().speed = Box::new(|ep| Probe::Served {
                blocks: match ep.host.as_str() {
                    D => 200,
                    A => 199,
                    B => 198,
                    C => 197,
                    _ => 196,
                },
                ms: 500,
            });
        });
        rig
    }

    fn pace(gap_ms: u64) -> Pace {
        Pace {
            gap_ms,
            answers: usize::MAX,
        }
    }

    const E: &str = "10.5.0.1";
    const BENCH_START: [&str; 5] = ["speed check of 5", D, A, B, C];
    /// A third of what QUICK serves next to three others (250 blocks/s).
    const THIRD: Pace = Pace {
        gap_ms: 9,
        answers: usize::MAX,
    };

    /// P6-X107 5b: the quickest one in the speed check serves a third as fast
    /// as the others. The peer from the bench is dialed first, then the rest
    /// again, and it takes the slow one's place at the first batch boundary
    /// after 30 s tell; nobody is asked for a speed check and the slow one is
    /// not marked. No payment is lost.
    #[test]
    fn a_peer_that_serves_slowly_makes_place_for_the_bench() {
        let mut rig = bench_rig("x107-bench", QUICK, THIRD, Some(QUICK));
        while rig.secs() < 30 {
            assert!(!rig.batch());
            assert_eq!(rig.dialed(), BENCH_START);
        }
        // At 83 blocks/s. The others have their window since 8 s and only
        // wait from then on.
        assert_eq!(rig.next, 3001);
        assert_eq!(rig.connected(), [A, B, C, D]);
        assert!(!rig.batch());
        assert_eq!(
            rig.dialed()[5..],
            [
                "hello 10.5.0.1",
                "hello 10.1.0.1",
                "hello 10.2.0.1",
                "hello 10.3.0.1",
                E,
                A,
                B,
                C
            ]
        );
        assert_eq!(rig.connected(), [A, B, C, E]);
        assert!(rig.slow_marks().is_empty(), "more than a fifth");
        rig.finish();
        assert_eq!(rig.dials().len(), 13, "{:?}", rig.dials());
    }

    /// P6-X107 5b: the bench peer does not answer: nobody else is dialed, the
    /// session goes on, and the bench peer is not tried again. The scanner's
    /// own rule drops the slow one then.
    #[test]
    fn a_bench_peer_that_does_not_answer_changes_nothing() {
        let mut rig = bench_rig("x107-bench-dead", QUICK, THIRD, None);
        while rig.next <= 3000 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.dialed(), BENCH_START);
        assert!(!rig.batch());
        assert_eq!(rig.dialed()[5..], ["hello 10.5.0.1"]);
        while rig.next <= 5000 {
            assert!(!rig.batch());
        }
        assert!(rig.secs() < 55, "60 s with the slow one: {}", rig.secs());
        rig.finish();
        assert_eq!(rig.dials().len(), 6, "{:?}", rig.dials());
        assert!(rig.slow_marks().is_empty());
    }

    /// P6-X107-f1: a bench peer that takes the connection and never says
    /// anything (a real socket): the dial ends in time, nobody else is dialed,
    /// and a stop or a pause ends it at once.
    #[test]
    fn a_bench_peer_that_never_says_hello_holds_nobody_up() {
        let mut rig = bench_rig("x107-bench-mute", QUICK, QUICK, Some(QUICK));
        assert!(!rig.batch());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mute = Endpoint::new(
            "127.0.0.1".to_string(),
            listener.local_addr().unwrap().port(),
        );
        SCRIPTED_DIALS.with_borrow_mut(|d| d.as_mut().unwrap().real = Some(mute.clone()));
        let mut sess = SCAN_SESSION.with(|slot| slot.take().unwrap());
        let plan = sess.switch.plan.clone().unwrap();
        let control = sess.scanner.control();
        let mut dial = |cut: Option<&Arc<AtomicBool>>| {
            sess.switch.bench = vec![(mute.clone(), 400_000)];
            let cutter = cut.cloned().map(|cut| {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    cut.store(true, Ordering::SeqCst);
                })
            });
            let t0 = Instant::now();
            // D (slot 0) is said to serve next to nothing.
            let dialed = rig.net.dial_bench(&mut sess, &plan, &[(0, 1)], &control);
            let took = t0.elapsed();
            assert!(dialed.is_none());
            assert!(sess.switch.bench.is_empty());
            if let Some(cutter) = cutter {
                cutter.join().unwrap();
            }
            took
        };
        for flag in [&control.stop, &control.pause] {
            let took = dial(Some(flag));
            flag.store(false, Ordering::SeqCst);
            assert!(took < Duration::from_secs(3), "{took:?}");
            let up = rig.net.dialable(std::slice::from_ref(&mute), 0);
            assert!(!up.is_empty(), "a cut dial says nothing about it");
        }
        let took = dial(None);
        assert!(took < RUNNING_DIAL_TIME, "{took:?}");
        assert!(rig.net.dialable(&[mute], 0).is_empty());
        assert_eq!(rig.dialed()[..5], BENCH_START);
        assert_eq!(rig.dialed()[5..], ["hello 127.0.0.1"; 3]);
        SCAN_SESSION.with(|slot| slot.set(Some(sess)));
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, B, C, D]);
        assert!(rig.slow_marks().is_empty());
        // The stop that cut a dial ends the scan at the next batch.
        control.stop.store(true, Ordering::SeqCst);
        let end = rig.net.scan_batch(&rig.watch, rig.next);
        assert!(matches!(end, Err(LiveError::Cancelled)));
    }

    /// P6-X107-f1: A, which stays, does not answer another handshake, or
    /// takes as long as the whole dial may: it is not connected, and neither
    /// is anybody behind it. Nothing is held against it.
    #[test]
    fn nobody_is_connected_behind_one_that_does_not_answer_in_time() {
        let mut rig = bench_rig("x107-bench-stay", QUICK, QUICK, Some(QUICK));
        assert!(!rig.batch());
        let mut sess = SCAN_SESSION.with(|slot| slot.take().unwrap());
        let plan = sess.switch.plan.clone().unwrap();
        let control = sess.scanner.control();
        let hellos = [E, A, B, C].map(|host| format!("hello {host}"));
        for (a, dialed) in [(None, None), (Some(RUNNING_DIAL_TIME), Some(E))] {
            SCRIPTED_DIALS.with_borrow_mut(|d| {
                let d = d.as_mut().unwrap();
                d.log.clear();
                let quick = Some(Duration::from_millis(10));
                d.hello = Box::new(move |ep| if ep.host == A { a } else { quick });
            });
            sess.switch.bench = vec![(Endpoint::new(E.to_string(), 22), 400_000)];
            // D (slot 0) is said to serve next to nothing.
            let none = rig.net.dial_bench(&mut sess, &plan, &[(0, 1)], &control);
            assert!(none.is_none());
            let log = rig.dialed();
            assert_eq!(log[..4], hellos);
            assert_eq!(log.get(4).map(String::as_str), dialed);
            assert!(log.len() <= 5, "{log:?}");
            let a = Endpoint::new(A.to_string(), 22);
            assert!(!rig.net.dialable(&[a], 0).is_empty());
        }
    }

    /// P6-X107-f1: a dial that found nobody took 12 s, in which the scan read
    /// nothing. Two peers have only an `inv` to say after it: neither is
    /// retired, or marked, for a silence that was the scan's own.
    #[test]
    fn the_time_of_a_dial_is_no_stall() {
        let mut rig = bench_rig("x107-bench-stall", QUICK, THIRD, None);
        let (clock_ms, time) = (Arc::clone(&rig.clock_ms), Rc::clone(&rig.time));
        SCRIPTED_DIALS.with_borrow_mut(|d| {
            d.as_mut().unwrap().hello = Box::new(move |_| {
                clock_ms.fetch_add(12_000, Ordering::Relaxed);
                *time.inv.borrow_mut() = BTreeSet::from([A.to_string(), B.to_string()]);
                None
            });
        });
        while rig.next <= 3000 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.dialed(), BENCH_START);
        let before = rig.secs();
        assert!(!rig.batch());
        assert_eq!(rig.dialed()[5..], ["hello 10.5.0.1"]);
        assert!(rig.secs() >= before + 12);
        assert!(rig.time.inv.borrow().is_empty(), "both were said");
        assert!(rig.slow_marks().is_empty(), "{:?}", rig.slow_marks());
        // (D may go by the lag rule.)
        let up: Vec<String> = rig.connected().into_iter().filter(|h| h != D).collect();
        assert_eq!(up, [A, B, C]);
        let live = SCAN_SESSION.with(|slot| {
            let sess = slot.take().unwrap();
            let live = sess.scanner.live_peers();
            slot.set(Some(sess));
            live
        });
        assert!([1, 2, 3].iter().all(|i| live.contains(i)), "{live:?}");
    }

    /// P6-X107-f1: B (slot 2) makes place: the peer from the bench is dialed
    /// into its slot, the others stay in theirs.
    #[test]
    fn a_bench_peer_takes_the_slot_of_the_one_it_replaces() {
        let mut rig = bench_rig("x107-bench-slot", QUICK, QUICK, Some(QUICK));
        rig.paces.borrow_mut().insert(B.to_string(), THIRD);
        while rig.secs() < 30 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.slots(), [D, A, B, C]);
        assert!(!rig.batch());
        assert_eq!(rig.slots(), [D, A, E, C]);
        // Dialed in this order, so each tags its messages with its slot.
        assert_eq!(rig.dialed()[9..], [D, A, E, C]);
        rig.finish();
    }

    /// P6-X107 5b: the same with an empty bench: the lag rule alone.
    #[test]
    fn without_a_bench_the_lag_rule_drops_the_slow_peer() {
        let mut rig = bench_rig("x107-bench-none", QUICK, THIRD, None);
        rig.net
            .record_dial(&Endpoint::new(E.to_string(), 22), false);
        while rig.next <= 5000 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.dialed(), ["speed check of 4", D, A, B, C]);
        assert!(rig.secs() < 55, "60 s with the slow one: {}", rig.secs());
        assert!(rig.slow_marks().is_empty());
    }

    /// P6-X107 5b: a far slower one lets no boundary come by: the scanner
    /// drops it and it is marked. The refill takes the one from the bench.
    #[test]
    fn a_far_slower_peer_is_dropped_before_the_boundary() {
        let mut rig = bench_rig("x107-bench-far", QUICK, pace(400), Some(QUICK));
        assert!(!rig.batch());
        // The others were three quarters ahead at 6 s; 60 s later, and the
        // open batch again. (A refill needs 60 s.)
        assert!((64..75).contains(&rig.secs()), "{}", rig.secs());
        assert_eq!(rig.slow_marks(), [format!("{D}:22")]);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, B, C, E], "{:?}", rig.dials());
    }

    /// P6-X107 5b: D serves one block in `gap_ms`, the others one in 12 ms,
    /// and the bench looks faster: nobody is replaced up to block `until`,
    /// which is past the first boundary where the rule judges.
    fn the_session_stays(tag: &str, gap_ms: u64, dense: Option<(u64, u64)>, until: u64) {
        let mut rig = bench_rig(tag, pace(12), pace(gap_ms), Some(QUICK));
        rig.time.dense.set(dense);
        while rig.next <= until {
            assert!(!rig.batch());
            assert_eq!(rig.dialed(), BENCH_START, "{tag}");
            assert_eq!(rig.connected(), [A, B, C, D], "{tag}");
        }
        assert!(rig.secs() > 33, "{tag}: {}", rig.secs());
        assert!(rig.slow_marks().is_empty(), "{tag}");
    }

    /// P6-X107 5b: peers that are all slow (a slow line) are not replaced by
    /// a bench that looked faster.
    #[test]
    fn equally_slow_peers_stay() {
        the_session_stays("x107-bench-even", 12, None, 4000);
    }

    /// P6-X107 5b: nor is one at 60 % of the others. (The lag rule knows no
    /// speed: it would drop that one in the end.)
    #[test]
    fn a_peer_at_sixty_percent_stays() {
        the_session_stays("x107-bench-sixty", 20, None, 3000);
    }

    /// P6-X107 5b: and blocks that take six times as long do not make it a
    /// slower one: it is in them, and out of them, later than the others.
    #[test]
    fn a_peer_at_sixty_percent_stays_in_dense_blocks() {
        the_session_stays("x107-bench-dense", 20, Some((1500, 2200)), 2001);
    }

    /// P6-X107-f1: the wallet's addresses grow at the very boundary where the
    /// session changes: the new scanner watches the new one from its first
    /// block on.
    #[test]
    fn a_switch_at_the_boundary_where_the_watch_grows_takes_it_along() {
        let mut rig = bench_rig("x107-bench-grow", QUICK, THIRD, Some(QUICK));
        let mine = std::mem::take(&mut rig.watch.hash160s);
        rig.watch.hash160s.push(Hash160::from_stored([12u8; 20]));
        while rig.secs() < 30 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.next, 3001);
        // (Only what matched by chance.)
        rig.seen.clear();
        rig.watch.hash160s.extend(mine);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, B, C, E]);
        for h in [3200, 3400] {
            assert!(rig.seen.contains(&pays_at(h).txid()), "{h}");
        }
        // (The blocks below are the growth re-check's, rl-core's.)
        rig.paid = (3200..=6000)
            .step_by(200)
            .map(|h| pays_at(h).txid())
            .collect();
        assert_eq!(rig.paid.len(), 15);
        rig.finish();
    }

    /// P6-X107-f1: the bench peer was banned (by another part of the app)
    /// after it was measured: it is not dialed.
    #[test]
    fn a_bench_peer_that_was_banned_is_not_dialed() {
        let mut rig = bench_rig("x107-bench-banned", QUICK, THIRD, Some(QUICK));
        while rig.secs() < 30 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.next, 3001);
        let banned = (Endpoint::new(E.to_string(), 22), BadData::InvalidPmt);
        drain_session_bans(&rig.dir, vec![banned], &mut BTreeSet::new());
        assert!(!rig.batch());
        assert_eq!(rig.dialed(), BENCH_START);
        assert!(!rig.connected().contains(&E.to_string()));
    }

    /// P6-X107 5b: who served slowly in this scan is the last one to dial in
    /// it, whatever it shows in a speed check.
    #[test]
    fn a_slow_peer_goes_to_the_back_for_the_rest_of_the_scan() {
        let mut rig = bench_rig("x107-bench-back", QUICK, THIRD, Some(QUICK));
        while rig.next <= 3001 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.connected(), [A, B, C, E]);
        let sess = SCAN_SESSION.with(|slot| slot.take().unwrap());
        let plan = sess.switch.plan.clone().unwrap();
        let back = sess.switch.back.clone();
        assert_eq!(back, BTreeSet::from([format!("{D}:22")]));
        // A is gone: another dial asks D too.
        let dial = |back: &BTreeSet<String>, refill| {
            let eps: Vec<Endpoint> = sess
                .peer_eps
                .iter()
                .filter(|e| e.host != A)
                .cloned()
                .collect();
            let avoid = BTreeSet::from([format!("{A}:22")]);
            let running = Running {
                eps: &eps,
                avoid: &avoid,
                back,
                refill,
            };
            let control = ScanControl::default();
            let dialed = rig
                .net
                .dial_scan_peers(&plan, 3501, Some(&running), &control);
            dialed.map(|d| d.eps.into_iter().map(|ep| ep.host).collect::<Vec<_>>())
        };
        assert_eq!(dial(&back, Some(3)), None);
        assert_eq!(dial(&back, None).unwrap(), [B, C, E]);
        assert_eq!(dial(&BTreeSet::new(), None).unwrap(), [D, B, C, E]);
    }

    /// P6-X107 9: the slow marks are there again after a restart, for seven
    /// days; the oldest goes first when there are too many; and an address
    /// book without any is as good as one from before.
    #[test]
    fn slow_marks_survive_a_restart() {
        let rig = SwitchRig::new("x107-marks", &[(A, Some(QUICK)), (B, Some(QUICK))]);
        let ep = |host: &str| Endpoint::new(host.to_string(), 22);
        let again = || {
            let seeds = vec![(A.to_string(), 22)];
            LiveNet::new(Chain::Regtest, &rig.dir, seeds, None).unwrap()
        };
        assert!(again().slow_peers().until.is_empty());
        let now = now_unix() as u64;
        {
            let mut slow = rig.net.slow_peers();
            slow.mark(&ep(A), now);
            slow.mark(&ep("2001:db8::1"), now + 5);
            slow.save(&rig.dir);
        }
        let net = again();
        let split = |at: u64| net.slow_peers().split(vec![ep(A), ep(B)], at);
        assert_eq!(split(now), (vec![ep(B)], vec![ep(A)]));
        assert_eq!(split(now + SLOW_PEER_SECS - 1).1, [ep(A)]);
        assert_eq!(split(now + SLOW_PEER_SECS), (vec![ep(A), ep(B)], vec![]));
        // A clear is saved too; what has run out goes with the next mark.
        {
            let mut slow = net.slow_peers();
            slow.clear(&ep(A));
            slow.save(&rig.dir);
        }
        assert_eq!(again().slow_peers().until.len(), 1);
        let mut slow = net.slow_peers();
        for i in 0..MAX_SLOW_PEERS as u64 + 3 {
            slow.mark(&ep(&format!("host{i}")), now + SLOW_PEER_SECS + i);
        }
        assert_eq!(slow.until.len(), MAX_SLOW_PEERS);
        assert!(!slow.until.contains_key("host2:22") && slow.until.contains_key("host3:22"));
        // The book's own records are untouched by it.
        slow.save(&rig.dir);
        let book = SqliteAddressStore::open(&rig.dir.join("chain.sqlite")).unwrap();
        assert!(book.load().is_empty());
    }

    /// P4F-14 (finding 024): a session error must not lose its bans.
    /// `drain_session_bans` is the single persistence point every exit
    /// path funnels through — each batch boundary AND `ScanSession::drop`
    /// for the rest (slot rebuild, process exit, panic). This test drives
    /// exactly that contract: the first drain (a batch boundary) persists
    /// the ban to the address book; the second drain (the session-error
    /// / drop path) re-runs against the session's dedupe set and must not
    /// double-ban, while the ban stays readable from a fresh handle.
    #[test]
    fn session_error_keeps_its_bans() {
        let dir = std::env::temp_dir().join(format!(
            "p4f14-ban-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ep = Endpoint::new("203.0.113.66", 10226);
        std::fs::create_dir_all(&dir).unwrap();

        // Batch-boundary drain (the first exit-path caller).
        let mut already: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        drain_session_bans(&dir, vec![(ep.clone(), BadData::InvalidPmt)], &mut already);

        // The ban is visible from a FRESH address-book handle — it survives
        // this session (and any future session that reads the book).
        {
            let addr = SqliteAddressStore::open(&dir.join("chain.sqlite")).unwrap();
            let mgr = PeerManager::new(addr);
            assert!(
                mgr.is_banned(&ep, now_unix()),
                "the batch-boundary drain persisted the ban to the address book"
            );
        }

        // The session error: the drop path re-drains with the same `already`
        // set — idempotent persistence, no double-ban, ban still present.
        drain_session_bans(&dir, vec![(ep.clone(), BadData::InvalidPmt)], &mut already);
        assert_eq!(already.len(), 1, "the dedupe set blocks the second write");
        {
            let addr = SqliteAddressStore::open(&dir.join("chain.sqlite")).unwrap();
            let mgr = PeerManager::new(addr);
            assert!(
                mgr.is_banned(&ep, now_unix()),
                "the ban survives the session error"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    // ----------------------------------------------------------------
    // P6-X167 — the stall limit grows on a stretch of heavy blocks
    // ----------------------------------------------------------------

    /// P6-X167: a scan peer that keeps its session alive (an empty `inv` on
    /// every poll) and answers nothing.
    struct MutePeer {
        gone: Rc<std::cell::Cell<bool>>,
    }

    impl ScanPeer for MutePeer {
        fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
            Ok(())
        }
        fn request_filtered_blocks(&mut self, _heights: &[u64]) -> Result<(), PeerError> {
            Ok(())
        }
        fn request_txs(&mut self, _txids: &[Hash256]) -> Result<(), PeerError> {
            Ok(())
        }
        fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
            Ok(())
        }
        fn next_message(&mut self) -> Option<ScanMessage> {
            (!self.gone.get()).then(|| ScanMessage::Inv(Vec::new()))
        }
        fn exhausted(&self) -> bool {
            self.gone.get()
        }
        fn disconnect(&mut self) {
            self.gone.set(true);
        }
    }

    /// P6-X167: two peers that answer at once and a mute one, over 50 blocks,
    /// on a clock that moves one second per step, with the scanner's stall
    /// limit set to `stall_secs` (or left alone). The second at which the
    /// mute one loses its range (`None`: not within 40 s), and the heights of
    /// the stall rounds the scanner reported.
    fn mute_retired_at(stall_secs: Option<u32>) -> (Option<u32>, Vec<u64>) {
        let dir = repro_temp_dir("x167-mute");
        let blocks = repro_build_chain(50);
        let mut store = Store::open_cold(&dir, 1).unwrap();
        for b in &blocks {
            store.append(&b.header).unwrap();
        }
        let gone = Rc::new(std::cell::Cell::new(false));
        let peers: Vec<Box<dyn ScanPeer>> = vec![
            Box::new(AutoPeer::new(blocks.clone())),
            Box::new(AutoPeer::new(blocks.clone())),
            Box::new(MutePeer {
                gone: Rc::clone(&gone),
            }),
        ];
        let t0 = 1_700_000_000u32;
        let now = Rc::new(std::cell::Cell::new(t0));
        let clock = Rc::clone(&now);
        let mut scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            WatchSet {
                hash160s: vec![Hash160::from_stored([9u8; 20])],
                outpoints: Vec::new(),
                keyed: Default::default(),
                pubkeys: Vec::new(),
            },
            [9u8; 32],
            StdRng::seed_from_u64(1),
            Box::new(move || clock.get()),
            1,
            ScanControl::default(),
        )
        .unwrap();
        if let Some(secs) = stall_secs {
            scanner.set_stall_secs(secs);
        }
        let mut sink = crate::scan::scanner::VecSink(Vec::new());
        let (mut retired, mut stalls) = (None, Vec::new());
        for s in 0..=40 {
            now.set(t0 + s);
            scanner.step(&mut sink).unwrap();
            stalls.extend(scanner.take_stalls());
            if gone.get() {
                retired = Some(s);
                break;
            }
        }
        drop(scanner);
        std::fs::remove_dir_all(&dir).ok();
        (retired, stalls)
    }

    /// P6-X167: with a stall limit of 30 s a peer silent for 20 s keeps its
    /// range, and at 30 s it loses it, in one stall round. Left alone the
    /// limit is still STALL_SECS.
    #[test]
    fn the_scanner_waits_its_own_stall_limit() {
        let (at, stalls) = mute_retired_at(Some(30));
        assert_eq!(at, Some(30), "kept at 20 s, retired at 30 s");
        assert_eq!(stalls.len(), 1, "{stalls:?}");
        let (at, stalls) = mute_retired_at(None);
        assert_eq!(at, Some(policy::STALL_SECS));
        assert_eq!(stalls.len(), 1, "{stalls:?}");
    }

    /// P6-X167: two stall rounds on one stretch (rc3l: 921,706, then 921,710)
    /// give 20 s, then 40 s; a third gives 60 s, and it stays there. One 600
    /// blocks on starts over at 20 s, and a frontier past it + 500 is back at
    /// 10 s.
    #[test]
    fn the_stall_limit_doubles_on_one_stretch() {
        let mut stall = StallBackoff::default();
        assert_eq!(stall.secs, policy::STALL_SECS);
        assert!(stall.stalled(921_706));
        assert_eq!((stall.at, stall.secs), (921_706, 20));
        assert!(stall.stalled(921_710));
        assert_eq!(stall.secs, 40);
        assert!(stall.stalled(921_712));
        assert_eq!(stall.secs, 60);
        assert!(!stall.stalled(921_715), "no growth past the top");
        assert_eq!((stall.at, stall.secs), (921_706, 60));
        stall.passed(922_206);
        assert_eq!(stall.secs, 60, "at + 500 is not past it");
        assert!(!stall.stalled(922_306), "600 blocks on");
        assert_eq!((stall.at, stall.secs), (922_306, 20));
        stall.passed(922_807);
        assert_eq!(stall.secs, policy::STALL_SECS);
        // A first stall low in the chain (regtest) is not "near" the
        // default anchor: it anchors the stretch itself.
        let mut stall = StallBackoff::default();
        assert!(stall.stalled(30));
        assert_eq!((stall.at, stall.secs), (30, 20));
    }

    const F: &str = "10.6.0.1";

    /// P6-X167: `f` on the scan session in the slot.
    fn with_session<T>(f: impl FnOnce(&mut ScanSession) -> T) -> T {
        SCAN_SESSION.with(|slot| {
            let mut sess = slot.take().unwrap();
            let t = f(&mut sess);
            slot.set(Some(sess));
            t
        })
    }

    /// P6-X167: the rc3l stretch in small. A session of A to D (E and F are
    /// up for a refill) scans three batches; then ten blocks around the next
    /// batch boundary are heavy (seven up to it, three after): A and B serve
    /// one of them in 8 s, every other peer in 15 s. The rig, and the first
    /// heavy block.
    fn heavy_rig(tag: &str) -> (SwitchRig, u64) {
        let hosts = [A, B, C, D, E, F].map(|h| (h, Some(QUICK)));
        let mut rig = SwitchRig::new(tag, &hosts);
        let first = [A, B, C, D].map(|h| Endpoint::new(h.to_string(), 22));
        SCRIPTED_DIALS.with_borrow_mut(|d| d.as_mut().unwrap().up = first.to_vec());
        for _ in 0..3 {
            assert!(!rig.batch());
        }
        assert_eq!(rig.slots(), [A, B, C, D]);
        let from = rig.next + SCAN_PERSIST_BLOCKS - 1 - 6;
        let ms = [A, B, C, D, E, F].map(|h| {
            let light = h == A || h == B;
            (h.to_string(), if light { 8_000 } else { 15_000 })
        });
        *rig.time.heavy.borrow_mut() = Some((from, from + 10, BTreeMap::from(ms)));
        (rig, from)
    }

    /// P6-X167: the stall round at the first heavy block raises the session's
    /// limit to 20 s, and the refill at the boundary inside the stretch builds
    /// its new scanner with it (that one used to start at the same blocks
    /// with 10 s).
    #[test]
    fn a_swap_after_a_stall_starts_at_the_grown_limit() {
        let (mut rig, from) = heavy_rig("x167-swap");
        assert!(!rig.batch());
        assert_eq!(rig.next, from + 7, "the boundary inside the stretch");
        let before = rig.slots();
        let (stall, secs) = with_session(|sess| {
            let stall = sess.switch.stall;
            rig.net.switch_peers(sess, true);
            (stall, sess.scanner.stall_secs())
        });
        assert_eq!(stall, StallBackoff { at: from, secs: 20 });
        assert_ne!(rig.slots(), before, "{:?}", rig.dials());
        assert_eq!(secs, 20);
    }

    /// P6-X167: the rc3l counts in small. With 10 s for every scanner (the
    /// old rule) the 15 s peers C and D are retired at the first heavy block,
    /// the refill at the boundary inside the stretch brings E and F, and they
    /// are retired two blocks on: two stall rounds, four peers marked slow,
    /// and the scan goes on with two. Now the first round raises the limit to
    /// 20 s: E and F get through and stay, and past the stretch the limit is
    /// 10 s again. (When C and D fall a step apart, the second is kept at
    /// 20 s and the lag rule takes it: one stall round all the same.)
    #[test]
    fn heavy_blocks_cost_one_stall_round() {
        let (mut rig, from) = heavy_rig("x167-heavy");
        let (mut slow, mut limits) = (BTreeSet::new(), Vec::new());
        while rig.next <= from + 1500 {
            assert!(!rig.batch());
            let next = rig.next;
            with_session(|sess| {
                slow.extend(sess.switch.marked.iter().cloned());
                limits.push((next, sess.switch.stall.secs));
            });
        }
        let c_d = BTreeSet::from([C, D].map(|h| format!("{h}:22")));
        assert!(!slow.is_empty() && slow.is_subset(&c_d), "{slow:?}");
        let mut live: Vec<String> = with_session(|sess| {
            let live = sess.scanner.live_peers().into_iter();
            live.map(|i| sess.peer_eps[i].host.clone()).collect()
        });
        live.sort();
        assert_eq!(live, [A, B, E, F], "{:?}", rig.dials());
        assert_eq!(limits[0], (from + 7, 20), "{limits:?}");
        assert!(
            limits[1..].iter().all(|l| l.1 == policy::STALL_SECS),
            "{limits:?}"
        );
        // The rest of the scan, nothing lost. The audit pass may ask the
        // stretch again, and it keeps STALL_SECS (as before this card): a
        // peer it retires there leaves its heights open until every other
        // audit peer's session ends (a real one's read timeout, 60 s; never,
        // for this rig's peers). So the stretch is light by then.
        *rig.time.heavy.borrow_mut() = None;
        rig.finish();
    }

    // P5-FX-RESTORE-R (F1/F2): the pass's driver starts where the store
    // is anchored. The real mainnet table (1_430_000 and 1_460_000 are
    // checkpoints, newest 1_480_000 since P7-S4), no network.

    fn mainnet_rows() -> Vec<Checkpoint> {
        LiveNet::mainnet_rows()
            .expect("embedded mainnet table")
            .to_vec()
    }

    #[test]
    fn pass_driver_fresh_store_cover_zero_starts_at_genesis() {
        let rows = mainnet_rows();
        // Fresh full-history restore: the store cold-opens at 0.
        let (mode, resume) =
            LiveNet::pass_driver(&rows, Some(0), 0, None, 0, SyncMode::Base(0)).expect("seam");
        assert_eq!(mode, SyncMode::Base(0));
        assert_eq!(resume, None, "no tip yet — cold start at genesis");
    }

    #[test]
    fn pass_driver_fresh_store_cover_1430000_resumes_at_the_base() {
        let rows = mainnet_rows();
        // The review's fresh-dir shape: cover 2026-10 → base 1_430_000.
        // A fresh store is empty first…
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_430_000),
            1_430_000,
            None,
            1_430_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(1_430_000));
        assert_eq!(resume, None);
        // …and once the base record exists, a resume AT the base is
        // accepted (the driver's ResumeBelowBase guard fires only BELOW
        // it — the old birthday base ~1_460_000 rejected it forever).
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_430_000),
            1_430_000,
            Some(1_430_000),
            1_430_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(1_430_000));
        assert_eq!(resume, Some(1_430_000));
    }

    #[test]
    fn pass_driver_extended_store_drives_from_the_new_lower_base() {
        let rows = mainnet_rows();
        // An existing store extended down this pass: new base 1_430_000,
        // tip just below the old base.
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_430_000),
            1_430_000,
            Some(1_459_999),
            1_430_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(1_430_000));
        assert_eq!(resume, Some(1_459_999), "continue from the stored tip");
    }

    #[test]
    fn pass_driver_failed_extension_keeps_the_store_own_base() {
        let rows = mainnet_rows();
        // The extension to 1_430_000 failed (or didn't run): the store
        // keeps its own base 1_460_000 — the driver must start THERE,
        // so rl-core's coverage gate keeps the scan refused until the
        // extension lands instead of a BrokenLink below it.
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_430_000),
            1_460_000,
            Some(1_470_000),
            1_430_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(1_460_000));
        assert_eq!(resume, Some(1_470_000));
    }

    #[test]
    fn pass_driver_store_below_cover_needs_no_extension() {
        let rows = mainnet_rows();
        // A full-history store (base 0) with a later restore floor:
        // nothing to extend — the driver keeps driving from genesis
        // with the stored tip as resume.
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_430_000),
            0,
            Some(900_000),
            1_430_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(0));
        assert_eq!(resume, Some(900_000));
    }

    #[test]
    fn pass_driver_warm_window_layout_anchors_at_the_newest_checkpoint() {
        let rows = mainnet_rows();
        // The pre-window layout: based 60 records below the newest
        // checkpoint (1_459_940), seeded up to 1_459_999. Its anchor is
        // the newest checkpoint — the legacy warm-window cold start.
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            Some(1_460_000),
            1_459_940,
            Some(1_459_999),
            1_460_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Base(1_460_000));
        assert_eq!(resume, None, "the pre-header tip sits below the anchor");
    }

    #[test]
    fn pass_driver_no_cover_keeps_the_chain_mode() {
        let rows = mainnet_rows();
        // No cover-from: the fallback (what resolve_base resolves for
        // this chain — mainnet's birthday mode) is used as-is, with the
        // resume filter at its base (1_460_000 here).
        let (mode, resume) = LiveNet::pass_driver(
            &rows,
            None,
            1_459_940,
            Some(1_500_000),
            1_460_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(mode, SyncMode::Birthday(1_800_000_000));
        assert_eq!(resume, Some(1_500_000));
        // A tip below the base keeps the ResumeBelowBase guard (a
        // foreign dat layout the driver must not write into).
        let (_, resume) = LiveNet::pass_driver(
            &rows,
            None,
            1_459_940,
            Some(1_400_000),
            1_460_000,
            SyncMode::Birthday(1_800_000_000),
        )
        .expect("seam");
        assert_eq!(resume, None);
    }

    /// P7-S4: the app brought a newer table than the store's own anchor and
    /// no wallet has said what it needs. The store goes on from its own tip;
    /// a store this table seeded keeps the chain mode.
    #[test]
    fn pass_driver_no_cover_resumes_a_store_older_than_the_table() {
        let rows = mainnet_rows();
        let newest = rows.last().expect("rows").height;
        assert!(newest > 1_460_000, "the case this test is about");
        let birthday = SyncMode::Birthday(1_800_000_000);
        let drive = |store_base, tip| {
            LiveNet::pass_driver(&rows, None, store_base, tip, newest, birthday).expect("seam")
        };
        let own = SyncMode::Base(1_460_000);
        let tip = Some(1_465_000);
        assert_eq!(drive(1_459_940, tip), (own, tip));
        let below = Some(newest - 1);
        assert_eq!(drive(1_459_940, below), (own, below));
        // Only the old window is there: its own row is fetched next.
        assert_eq!(drive(1_459_940, Some(1_459_999)), (own, None));
        // A full-history download that was cut off.
        let cut = Some(900_000);
        assert_eq!(drive(0, cut), (SyncMode::Base(0), cut));
        // At the newest row: as before.
        assert_eq!(drive(1_459_940, Some(newest)), (birthday, Some(newest)));
        // A store this table seeds: as before.
        assert_eq!(drive(newest - 60, None), (birthday, None));
        assert_eq!(drive(newest - 60, below), (birthday, None));
        assert_eq!(drive(newest - 60, Some(newest)), (birthday, Some(newest)));
    }

    #[test]
    fn pass_driver_regtest_keeps_base_zero() {
        // Regtest: no checkpoint table and no cover-from — the pass
        // must keep the chain's own mode (Base(0)) untouched. Keying
        // the choice on the cover alone handed the driver a birthday
        // mode here, which resolves against the store's embedded
        // MAINNET table (open_cold persists the core rows on every
        // chain) to a base the regtest chain never reaches —
        // live_regtest went red on "no peer served the base header".
        let (mode, resume) =
            LiveNet::pass_driver(&[], None, 0, Some(5), 0, SyncMode::Base(0)).expect("seam");
        assert_eq!(mode, SyncMode::Base(0));
        assert_eq!(resume, Some(5), "regtest resumes from its stored tip");
        // A regtest store with (im)possibly a cover set keeps its own
        // base too — there is no table to anchor at.
        let (mode, resume) =
            LiveNet::pass_driver(&[], Some(10), 0, Some(5), 0, SyncMode::Base(0)).expect("seam");
        assert_eq!(mode, SyncMode::Base(0));
        assert_eq!(resume, Some(5));
    }

    // P5-FX-016g: the scan dial list — the fastest measured peers first
    // (the probe's "fastest peers scan" rule, P4-G-F4 parity), the P4F-14
    // canonical rank as tie-break and the unmeasured fallback tier.

    fn ep(host: &str) -> Endpoint {
        Endpoint::new(host.to_owned(), 10226)
    }

    #[test]
    fn scan_dial_list_empty_measured_keeps_canonical_order() {
        let key = [7u8; 32];
        let all = vec![ep("192.0.2.1"), ep("198.51.100.2"), ep("203.0.113.3")];
        assert_eq!(scan_dial_list(&key, &all, &[]), canonical_peers(&key, &all));
    }

    #[test]
    fn scan_dial_list_fastest_first_then_canonical_tail() {
        let key = [7u8; 32];
        let all = vec![
            ep("192.0.2.1"),
            ep("198.51.100.2"),
            ep("203.0.113.3"),
            ep("198.51.100.4"),
        ];
        let measured = vec![
            (ep("203.0.113.3"), 400u64),
            (ep("192.0.2.1"), 20),
            (ep("198.51.100.2"), 40),
        ];
        let list = scan_dial_list(&key, &all, &measured);
        assert_eq!(list.len(), 4);
        assert_eq!(
            &list[0..3],
            [ep("192.0.2.1"), ep("198.51.100.2"), ep("203.0.113.3")].as_slice()
        );
        // The unmeasured peer rides the P4F-14 canonical tail (the dial
        // loop's fallback when a fast peer is down).
        assert_eq!(list[3], ep("198.51.100.4"));
        // No duplicates.
        assert_eq!(list.iter().filter(|e| **e == list[0]).count(), 1);
    }

    #[test]
    fn scan_dial_list_ties_break_by_canonical_rank() {
        let key = [9u8; 32];
        let all = vec![
            ep("192.0.2.10"),
            ep("198.51.100.4"),
            ep("203.0.113.7"),
            ep("192.0.2.99"),
        ];
        let measured: Vec<(Endpoint, u64)> = all.iter().map(|e| (e.clone(), 50u64)).collect();
        // One latency across the pool → exactly the P4F-14 canonical
        // order (a deterministic permutation, never the input order).
        assert_eq!(
            scan_dial_list(&key, &all, &measured),
            canonical_peers(&key, &all)
        );
    }

    #[test]
    fn scan_dial_list_drops_measured_not_in_pool() {
        let key = [7u8; 32];
        let all = vec![ep("192.0.2.1"), ep("198.51.100.2")];
        // A stale measurement (an endpoint no longer in the pool) must
        // not enter the dial list.
        let measured = vec![(ep("203.0.113.99"), 10u64)];
        assert_eq!(
            scan_dial_list(&key, &all, &measured),
            canonical_peers(&key, &all)
        );
    }

    // -----------------------------------------------------------------
    // P6-A2e: per-phase freshness decisions (finding 023).

    fn clsig_at(height: i32, hash_byte: u8) -> Clsig {
        let mut bh = [0u8; 32];
        bh[0] = hash_byte;
        Clsig {
            height,
            block_hash: Hash256::from_stored(bh),
            signature: [0u8; 96],
        }
    }

    /// A gap at or inside the window is Live territory — the guard runs
    /// (`is_live` would report Live, so skipping would be wrong).
    #[test]
    fn cl_keep_not_live_fresh_within_window_verifies() {
        let c = clsig_at(100, 1);
        let last_best = (100, c.block_hash);
        assert!(!cl_keep_not_live(110, 24, 100, Some(&last_best), &c));
        assert!(!cl_keep_not_live(124, 24, 100, Some(&last_best), &c));
    }

    /// The first process (no persisted announcement) — and a process
    /// without an accepted CL yet — always verifies.
    #[test]
    fn cl_keep_not_live_first_process_always_verifies() {
        let c = clsig_at(100, 1);
        let last_best = (100, c.block_hash);
        assert!(!cl_keep_not_live(200, 24, 100, None, &c));
        assert!(!cl_keep_not_live(200, 24, 0, Some(&last_best), &c));
    }

    /// Stale (gap > window) with the UNCHANGED best clsig announcement:
    /// keep the "not live" report — the verification cannot change it.
    #[test]
    fn cl_keep_not_live_stale_unchanged_announcement_keeps() {
        let c = clsig_at(100, 1);
        let last_best = (100, c.block_hash);
        // One past the window (the boundary: 25 > 24).
        assert!(cl_keep_not_live(125, 24, 100, Some(&last_best), &c));
        assert!(cl_keep_not_live(200, 24, 100, Some(&last_best), &c));
    }

    /// A CHANGED announcement (new block hash or height) re-runs the
    /// guard — the new CL may advance `last_accepted` back into the
    /// window.
    #[test]
    fn cl_keep_not_live_changed_announcement_verifies() {
        let c = clsig_at(100, 1);
        let last_best = (100, c.block_hash);
        let other_block = clsig_at(100, 2);
        assert!(!cl_keep_not_live(
            200,
            24,
            100,
            Some(&last_best),
            &other_block
        ));
        let higher = clsig_at(101, 1);
        assert!(!cl_keep_not_live(200, 24, 100, Some(&last_best), &higher));
    }

    #[test]
    fn spork_refresh_due_decisions() {
        let now = 1_700_000_000u64;
        assert!(spork_refresh_due(None, now)); // unknown → refresh
        assert!(!spork_refresh_due(Some(now - 3599), now)); // fresh
        assert!(spork_refresh_due(Some(now - SPORK_FRESH_SECS), now)); // exactly the TTL
        assert!(spork_refresh_due(Some(now - SPORK_FRESH_SECS - 1), now));
        // A clock that went backwards never refreshes on this cycle
        // (saturating age stays under the TTL).
        assert!(!spork_refresh_due(Some(now + 100), now));
    }

    /// The `meta` persistence behind both freshness decisions round-trips
    /// (absent reads, upsert, a newer process overwriting the
    /// announcement).
    #[test]
    fn phase_freshness_meta_roundtrip() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rl-spv-live-p6a2e-meta-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut store = Store::open_cold(&dir, MAINNET.newest_checkpoint_height).unwrap();
        let db = store.db();
        assert_eq!(meta_get_u64(db, META_SPORKS_REFRESHED_AT), None);
        assert_eq!(read_clsig_announcement(db), None);
        meta_set_u64(db, META_SPORKS_REFRESHED_AT, 1_700_000_000);
        assert_eq!(
            meta_get_u64(db, META_SPORKS_REFRESHED_AT),
            Some(1_700_000_000)
        );
        let c = clsig_at(1234, 7);
        write_clsig_announcement(db, &c);
        assert_eq!(read_clsig_announcement(db), Some((1234, c.block_hash)));
        let c2 = clsig_at(1235, 8);
        write_clsig_announcement(db, &c2);
        assert_eq!(read_clsig_announcement(db), Some((1235, c2.block_hash)));
        store.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── P6-A2r: the scripted dial-failure memory (card item 4) ────────
    // No network: the rounds are scripted sequences of marks, keeps and
    // clears over a fixed pool; `now` is an explicit unix-second input.
    // (`ep` is the module's existing host→:10226 helper.)

    /// A dead endpoint is dialed once, then skipped by every later round
    /// inside the window (the floor is not hit: enough live peers remain).
    #[test]
    fn a_dead_endpoint_is_dialed_once_and_skipped_by_later_rounds() {
        let a = ep("1.1.1.1");
        let b = ep("2.2.2.2");
        let c = ep("3.3.3.3");
        let d = ep("4.4.4.4");
        let pool = vec![a.clone(), b, c, d];
        let mut mem = DialMemory::default();
        // Round 1: nothing marked — the dead endpoint is dialed.
        assert_eq!(mem.keep(&pool, MIN_TIP_PEERS, 1_000), pool);
        // Its handshake times out; the round records the failure.
        mem.mark_failed(&a, 1_001);
        // Every later round within the window skips it (need 3 of 4).
        for now in [1_002_u64, 1_300, 1_599] {
            let r = mem.keep(&pool, MIN_TIP_PEERS, now);
            assert!(!r.contains(&a), "round at {now} redialed the dead endpoint");
            assert_eq!(r.len(), 3);
        }
    }

    /// At the window's edge the mark is expired: the endpoint is tried
    /// again; inside it, it is still skipped.
    #[test]
    fn a_failed_endpoint_is_tried_again_after_the_window() {
        let a = ep("1.1.1.1");
        let b = ep("2.2.2.2");
        let pool = vec![a.clone(), b.clone()];
        let mut mem = DialMemory::default();
        mem.mark_failed(&a, 1_000);
        assert_eq!(
            mem.keep(&pool, 1, 1_000 + DIAL_FAIL_SKIP_SECS - 1),
            vec![b.clone()]
        );
        assert_eq!(
            mem.keep(&pool, 1, 1_000 + DIAL_FAIL_SKIP_SECS),
            vec![a.clone(), b.clone()]
        );
    }

    /// A successful handshake clears the mark — the endpoint is dialable
    /// again immediately, not only at the window's edge.
    #[test]
    fn a_successful_handshake_clears_the_mark() {
        let a = ep("1.1.1.1");
        let b = ep("2.2.2.2");
        let pool = vec![a.clone(), b];
        let mut mem = DialMemory::default();
        mem.mark_failed(&a, 1_000);
        assert!(!mem.keep(&pool, 1, 1_001).contains(&a));
        mem.clear(&a);
        assert_eq!(mem.keep(&pool, 2, 1_002), pool);
        // Long past where the old window would have ended — gone for good.
        assert_eq!(mem.keep(&pool, 2, 1_000 + DIAL_FAIL_SKIP_SECS + 60), pool);
    }

    /// A pool of mostly dead endpoints still dials enough: the floor
    /// takes back the least recently failed ones, healthy peers first.
    #[test]
    fn a_mostly_dead_pool_still_dials_enough() {
        let pool: Vec<Endpoint> = (0..8u16).map(|i| ep(&format!("{i}.0.0.1"))).collect();
        let mut mem = DialMemory::default();
        // Seven of eight fail, at distinct times within the window
        // (pool[0] oldest … pool[6] newest).
        for (i, e) in pool.iter().enumerate().take(7) {
            mem.mark_failed(e, 900 + i as u64);
        }
        // The pass round needs its outbound slots (8): everything comes
        // back, oldest-failure first behind the one healthy peer.
        let r = mem.keep(&pool, ManagerConfig::default().outbound_slots, 1_000);
        assert_eq!(r.len(), 8);
        assert_eq!(r[0], pool[7]); // the only healthy peer, first
        assert_eq!(r[1], pool[0]); // oldest failure pulled back second
        assert_eq!(r[7], pool[6]); // newest failure last
        // The probe needs tip agreement (3): healthy + the two oldest.
        assert_eq!(
            mem.keep(&pool, MIN_TIP_PEERS, 1_000),
            vec![pool[7].clone(), pool[0].clone(), pool[1].clone()]
        );
        // The scan needs MIN_SCAN_PEERS (2).
        assert_eq!(
            mem.keep(&pool, MIN_SCAN_PEERS, 1_000),
            vec![pool[7].clone(), pool[0].clone()]
        );
    }

    /// Same-second failure ties pull back in input order.
    #[test]
    fn tied_failures_pull_back_in_input_order() {
        let pool: Vec<Endpoint> = (0..4u16).map(|i| ep(&format!("{i}.0.0.1"))).collect();
        let mut mem = DialMemory::default();
        mem.mark_failed(&pool[0], 900);
        mem.mark_failed(&pool[1], 900); // same second as pool[0]
        mem.mark_failed(&pool[2], 850); // oldest of all
        // need 3: pool[3] (healthy) + pool[2] (oldest) + pool[0] (the tie
        // breaks by input order, before pool[1]).
        assert_eq!(
            mem.keep(&pool, 3, 1_000),
            vec![pool[3].clone(), pool[2].clone(), pool[0].clone()]
        );
    }

    /// A failure at the window's edge (the endpoint was tried again and
    /// failed again) restarts the skip window.
    #[test]
    fn repeated_failures_restart_the_skip_window() {
        let a = ep("1.1.1.1");
        let b = ep("2.2.2.2");
        let pool = vec![a.clone(), b];
        let mut mem = DialMemory::default();
        mem.mark_failed(&a, 1_000);
        // The floor pulls it back at the window's edge…
        assert!(mem.keep(&pool, 2, 1_000 + DIAL_FAIL_SKIP_SECS).contains(&a));
        // …it fails again there — the window restarts…
        mem.mark_failed(&a, 1_000 + DIAL_FAIL_SKIP_SECS);
        // …so it is skipped again, while the original mark alone would
        // long since have expired.
        assert!(
            !mem.keep(&pool, 1, 1_000 + 2 * DIAL_FAIL_SKIP_SECS - 1)
                .contains(&a)
        );
    }

    /// P6-G17 (finding 055(2)): repairing a corrupt `bloom_partition_key`
    /// row re-stamps `updated_at`. `strftime('%Z', 'now')` is not a SQLite
    /// format — it yields NULL, and `settings.updated_at` is NOT NULL, so
    /// the repair failed. The stamp must match rl-store's own format
    /// (`db.rs` / the schema default: `%Y-%m-%dT%H:%M:%SZ`).
    #[test]
    fn partition_key_repair_stamps_updated_at() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rl-spv-live-pkey-repair-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            // The `settings` table exactly as rl-store's v1_initial.rs.
            conn.execute_batch(
                "CREATE TABLE settings (\n\
                 key        TEXT PRIMARY KEY,\n\
                 value      TEXT NOT NULL,\n\
                 updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))\n\
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
                params!["bloom_partition_key", "zz", "2000-01-01T00:00:00Z"],
            )
            .unwrap();
        }
        let mut rng = StdRng::seed_from_u64(1);
        let k = LiveNet::wallet_partition_key(&path, &mut rng)
            .expect("a corrupt stored value is regenerated and stored");
        let (stored_value, stored_at): (String, String) = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT value, updated_at FROM settings WHERE key = ?1",
                params![LiveNet::PARTITION_KEY_SETTING],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            stored_value,
            LiveNet::hex_encode(&k),
            "the stored value is the fresh key in hex"
        );
        assert_eq!(stored_at.len(), 20, "a full RFC 3339 second-stamp");
        assert!(stored_at.ends_with('Z'), "the stamp ends in Z");
        assert_ne!(
            stored_at, "2000-01-01T00:00:00Z",
            "the old stamp is replaced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X34 (a4 Gemini p2 F3): the followed-fork note waits for another
    /// writer of the wallet db. A second connection holds the write lock
    /// (`BEGIN IMMEDIATE`) for ~150 ms; the note must land once it lets go
    /// (a write that failed at once with "database is locked" would abandon
    /// the fork follow).
    #[test]
    fn x34_fork_note_waits_for_a_busy_wallet_db() {
        let dir = headers_store("x34-note-busy", 5);
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let db = dir.join("wallets").join("w.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (\n\
             key        TEXT PRIMARY KEY,\n\
             value      TEXT NOT NULL,\n\
             updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))\n\
             );",
        )
        .unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let db = db.clone();
            std::thread::spawn(move || {
                let other = Connection::open(&db).unwrap();
                other.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(150));
                other.execute_batch("COMMIT").unwrap();
            })
        };
        locked_rx.recv().expect("the other writer holds the lock");
        LiveNet::record_fork_followed(&dir, 40).expect("the note waits for the other writer");
        holder.join().unwrap();
        let note: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![FORK_FOLLOWED_SETTING],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "40");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X27 (a4F F5, a4G F2): the followed-fork note keeps the lowest
    /// pending fork, replaces a cleared one, and is skipped without a
    /// wallet db. A note that cannot be written stops the truncation: the
    /// store keeps every header (the note always comes first).
    #[test]
    fn x27_fork_note_keeps_the_lowest_and_comes_before_the_truncation() {
        let dir = headers_store("x27-note", 5);
        LiveNet::record_fork_followed(&dir, 7).expect("no wallet db: nothing to note");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        let conn = Connection::open(dir.join("wallets").join("w.sqlite")).unwrap();
        // The `settings` table exactly as rl-store's v1_initial.rs.
        conn.execute_batch(
            "CREATE TABLE settings (\n\
             key        TEXT PRIMARY KEY,\n\
             value      TEXT NOT NULL,\n\
             updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))\n\
             );",
        )
        .unwrap();
        let note = || -> String {
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![FORK_FOLLOWED_SETTING],
                |r| r.get(0),
            )
            .unwrap()
        };
        LiveNet::record_fork_followed(&dir, 40).unwrap();
        assert_eq!(note(), "40");
        LiveNet::record_fork_followed(&dir, 43).unwrap();
        assert_eq!(note(), "40", "a higher fork keeps the pending lower one");
        LiveNet::record_fork_followed(&dir, 38).unwrap();
        assert_eq!(note(), "38", "a lower fork lowers the note");
        conn.execute(
            "UPDATE settings SET value = '' WHERE key = ?1",
            params![FORK_FOLLOWED_SETTING],
        )
        .unwrap();
        LiveNet::record_fork_followed(&dir, 45).unwrap();
        assert_eq!(note(), "45", "a cleared note is replaced");

        conn.execute_batch(
            "CREATE TRIGGER nonote BEFORE INSERT ON settings
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        let net =
            LiveNet::new(Chain::Mainnet, &dir, vec![("10.9.0.1".into(), 10226)], None).unwrap();
        let mut store = Store::open(&dir).unwrap();
        let base = MAINNET.newest_checkpoint_height;
        assert!(
            net.truncate_follow(&mut store, base + 4, base + 1, "test")
                .is_err(),
            "an unwritable note fails the follow"
        );
        assert_eq!(store.dat.len(), 5, "no header was dropped");
        assert_eq!(note(), "45");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ----------------------------------------------------------------
    // P6-X157-f1 — a spend is handed after its coin; held-back txs
    // ----------------------------------------------------------------

    /// P6-X157-f1: a spend of `prev` by the key `pubkey` (a P2PKH scriptSig:
    /// a dummy signature, then the key), paying a script nobody watches.
    fn x157_spend(prev: OutPoint, pubkey: &[u8], seed: u32) -> RawTx {
        let mut script_sig = vec![71u8];
        script_sig.extend_from_slice(&[0x30; 71]);
        script_sig.push(pubkey.len() as u8);
        script_sig.extend_from_slice(pubkey);
        RawTx {
            version: 3,
            tx_type: 0,
            inputs: vec![rl_primitives::tx::TxIn {
                prev_out: prev,
                script_sig,
                sequence: 0xffff_ffff,
            }],
            outputs: vec![TxOut {
                value: 1_000,
                script: vec![0x51],
            }],
            nlocktime: seed,
            extra_payload: Vec::new(),
        }
    }

    /// P6-X157-f1: a test key (33 bytes) and its hash160.
    fn x157_key(tag: u8) -> (Vec<u8>, Hash160) {
        let mut key = vec![0x02];
        key.extend_from_slice(&[tag; 32]);
        let h = Hash160::from_stored(rl_primitives::hash::hash160(&key));
        (key, h)
    }

    /// P6-X157-f1: every `filteradd` element, with the peer it went to.
    type PeerAdds = Arc<Mutex<Vec<(usize, Vec<u8>)>>>;

    /// P6-X157-f1: what the peers of one test share.
    #[derive(Clone, Default)]
    struct OrderLog {
        /// The txs served by any peer, in order.
        served: Arc<Mutex<Vec<Hash256>>>,
        adds: PeerAdds,
    }

    /// P6-X157-f1: a scan peer that matches like Core (an output's P2PKH
    /// hash160, an input's outpoint or any scriptSig push in its filter),
    /// plus the `always` txs, which every peer lists. A block's matched txs
    /// come right behind it. While its filter lacks `fast_if` it sends a
    /// block only every `lag` polls; with it, at once. `hold` waits until the
    /// peer has nothing else to send. A `blind` peer ignores scriptSig pushes
    /// until it has been asked for the tip (it keeps such a match from the
    /// main pass, and shows it to a later one).
    struct OrderPeer {
        id: usize,
        blocks: Vec<ReproBlock>,
        by_txid: HashMap<Hash256, RawTx>,
        always: Arc<HashSet<Hash256>>,
        filter: Option<BloomFilter>,
        fast_if: Vec<u8>,
        lag: usize,
        polls: usize,
        due: usize,
        hold: Option<u64>,
        held: Option<bool>,
        /// P6-X157-f2: when not 0, `hold` waits instead until the peer is
        /// asked for a height at or above this one, and comes behind it.
        hold_until: u64,
        blind: bool,
        pending: std::collections::VecDeque<ScanMessage>,
        log: OrderLog,
    }

    impl OrderPeer {
        fn new(
            id: usize,
            blocks: &[ReproBlock],
            by_txid: &HashMap<Hash256, RawTx>,
            fast_if: &[u8],
            log: &OrderLog,
        ) -> Self {
            Self {
                id,
                blocks: blocks.to_vec(),
                by_txid: by_txid.clone(),
                always: Arc::default(),
                filter: None,
                fast_if: fast_if.to_vec(),
                lag: 1,
                polls: 0,
                due: 0,
                hold: None,
                held: None,
                hold_until: 0,
                blind: false,
                pending: std::collections::VecDeque::new(),
                log: log.clone(),
            }
        }

        fn matches(&self, tx: &RawTx, pushes: bool) -> bool {
            if self.always.contains(&tx.txid()) {
                return true;
            }
            let Some(f) = self.filter.as_ref() else {
                return false;
            };
            tx.outputs
                .iter()
                .any(|o| p2pkh_hash160(&o.script).is_some_and(|h| f.contains(h.as_bytes())))
                || tx.inputs.iter().any(|i| {
                    f.contains(&policy::outpoint_bytes(&i.prev_out))
                        || (pushes && script_pushes(&i.script_sig).any(|d| f.contains(d)))
                })
        }

        /// Queue block `h` and its matched txs.
        fn queue(&mut self, h: u64, pushes: bool) {
            let b = &self.blocks[(h - 1) as usize];
            let txs: Vec<RawTx> = b
                .ids
                .iter()
                .filter_map(|id| self.by_txid.get(id))
                .filter(|t| self.matches(t, pushes))
                .cloned()
                .collect();
            let mask: Vec<bool> = b
                .ids
                .iter()
                .map(|id| txs.iter().any(|t| t.txid() == *id))
                .collect();
            let pmt = PartialMerkleTree::build(&b.ids, &mask);
            let mut e = Encoder::new();
            pmt.encode(&mut e).unwrap();
            let raw = e.finish();
            let mut d = Decoder::new(&raw);
            self.pending
                .push_back(ScanMessage::MerkleBlock(MerkleBlock {
                    header: repro_header_bytes(&b.header),
                    mtree: WirePmt::decode(&mut d).unwrap(),
                }));
            self.pending.extend(txs.into_iter().map(ScanMessage::Tx));
        }

        fn fast(&self) -> bool {
            self.filter
                .as_ref()
                .is_some_and(|f| f.contains(&self.fast_if))
        }
    }

    impl ScanPeer for OrderPeer {
        fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
            self.filter = Some(filter.clone());
            Ok(())
        }

        fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
            let tip = self.blocks.len() as u64;
            let pushes = !self.blind;
            for &h in heights {
                if self.hold == Some(h) && self.held.is_none() {
                    self.held = Some(pushes);
                    continue;
                }
                self.queue(h, pushes);
            }
            if self.hold_until > 0
                && heights.iter().any(|&h| h >= self.hold_until)
                && let Some(h) = self.hold.take()
                && let Some(pushes) = self.held.take()
            {
                self.queue(h, pushes);
            }
            if heights.contains(&tip) {
                self.blind = false;
            }
            Ok(())
        }

        fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
            for id in txids {
                if let Some(t) = self.by_txid.get(id) {
                    self.pending.push_back(ScanMessage::Tx(t.clone()));
                }
            }
            Ok(())
        }

        fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
            let mut adds = self.log.adds.lock().unwrap();
            for item in items {
                adds.push((self.id, item.clone()));
                if let Some(f) = self.filter.as_mut() {
                    f.insert(item);
                }
            }
            Ok(())
        }

        fn next_message(&mut self) -> Option<ScanMessage> {
            self.polls += 1;
            if self.pending.is_empty()
                && self.hold_until == 0
                && let Some(h) = self.hold.take()
                && let Some(pushes) = self.held.take()
            {
                self.queue(h, pushes);
            }
            let block = matches!(self.pending.front(), Some(ScanMessage::MerkleBlock(_)));
            if block && !self.fast() && self.polls < self.due {
                return Some(ScanMessage::Inv(Vec::new()));
            }
            let msg = self.pending.pop_front()?;
            match &msg {
                ScanMessage::MerkleBlock(_) => self.due = self.polls + self.lag,
                ScanMessage::Tx(t) => self.log.served.lock().unwrap().push(t.txid()),
                _ => {}
            }
            Some(msg)
        }

        fn exhausted(&self) -> bool {
            false
        }
    }

    /// P6-X157-f1: a session over `blocks` (a fresh store in `dir`) with
    /// `peers`, the partition key fixed.
    fn x157_session(
        dir: &Path,
        blocks: &[ReproBlock],
        peers: Vec<Box<dyn ScanPeer>>,
        watch: &WatchSet,
    ) -> (LiveNet, ScanSession) {
        let mut store = Store::open_cold(dir, 1).unwrap();
        for b in blocks {
            store.append(&b.header).unwrap();
        }
        let scanner = Scanner::new(
            StoreHeaders {
                store: Rc::new(store),
            },
            peers,
            watch.clone(),
            [9u8; 32],
            StdRng::seed_from_u64(1),
            Box::new(|| 1_700_000_000),
            1,
            ScanControl::default(),
        )
        .unwrap();
        let net = LiveNet::new(
            Chain::Regtest,
            dir,
            vec![("127.0.0.1".to_string(), 22)],
            None,
        )
        .unwrap();
        let sess = ScanSession {
            store_dir: dir.to_path_buf(),
            endpoints: Vec::new(),
            next_start: 1,
            watch: watch.clone(),
            batch_base: 1,
            frontier: 0,
            events: Vec::new(),
            handed: HashSet::new(),
            peer_eps: Vec::new(),
            scanner,
            bans_persisted: BTreeSet::new(),
            switch: SwitchState::default(),
            forks: ForkWatch::now(),
        };
        (net, sess)
    }

    /// P6-X157-f1: the txids of a batch's `Tx` events, in order.
    fn x157_txids(events: &[ScanEvent]) -> Vec<Hash256> {
        events
            .iter()
            .filter_map(|ev| match ev {
                ScanEvent::Tx { tx, .. } => Some(tx.txid()),
                _ => None,
            })
            .collect()
    }

    fn x157_pos(list: &[Hash256], id: Hash256) -> usize {
        list.iter()
            .position(|t| *t == id)
            .unwrap_or_else(|| panic!("{} is not in the list", id.to_display_hex()))
    }

    /// P6-X157-f1 (F4): two peers, the coin at 10 on the hash160's peer, its
    /// spend at 13 on the pubkey's peer, which serves first. The batch hands
    /// the coin before the spend (the close's order, not just the pure
    /// `delivery_order`). A key that joins mid-scan sends its pubkey to one
    /// peer, never the one that gets its hash160.
    #[test]
    fn x157_f1_two_peers_hand_the_coin_before_its_spend() {
        let dir = repro_temp_dir("x157f1-order");
        let (key, h) = x157_key(21);
        let coin = repro_receive_tx(30_000_000, h);
        let spend = x157_spend(
            OutPoint {
                txid: coin.txid(),
                vout: 0,
            },
            &key,
            1,
        );
        let mut extras = vec![Vec::new(); 1200];
        extras[9].push(coin.clone());
        extras[12].push(spend.clone());
        let (blocks, by_txid) = repro_chain_extras(1200, 1, &extras);
        let watch = WatchSet {
            hash160s: vec![h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone()],
        };
        let log = OrderLog::default();
        let peers = (0..2)
            .map(|i| {
                let mut p = OrderPeer::new(i, &blocks, &by_txid, &key, &log);
                p.lag = 4;
                Box::new(p) as Box<dyn ScanPeer>
            })
            .collect();
        let (net, mut sess) = x157_session(&dir, &blocks, peers, &watch);
        let b = net.drive_batch(&mut sess).unwrap();
        let served = log.served.lock().unwrap().clone();
        assert!(
            x157_pos(&served, spend.txid()) < x157_pos(&served, coin.txid()),
            "the pubkey's peer serves the spend first"
        );
        let handed = x157_txids(&b.events);
        assert!(
            x157_pos(&handed, coin.txid()) < x157_pos(&handed, spend.txid()),
            "the batch hands the coin before its spend"
        );

        let (key2, h2) = x157_key(22);
        let grown = WatchSet {
            hash160s: vec![h, h2],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone(), key2.clone()],
        };
        log.adds.lock().unwrap().clear();
        sess.scanner.extend_watch(&grown).unwrap();
        let adds = log.adds.lock().unwrap().clone();
        let to = |e: &[u8]| -> Vec<usize> {
            adds.iter()
                .filter(|(_, a)| a.as_slice() == e)
                .map(|(p, _)| *p)
                .collect()
        };
        let (to_key, to_hash) = (to(&key2), to(h2.as_bytes()));
        assert_eq!(to_key.len(), 1, "the new pubkey goes to one peer: {adds:?}");
        assert_eq!(to_hash.len(), 1, "its hash160 goes to one peer: {adds:?}");
        assert_ne!(to_key, to_hash, "never the same one");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X157-f1 (F4): a spend matched only by its pubkey (its coin is in no
    /// filter) that the main pass never got is a real catch for the defence:
    /// it touches the watch. The peers keep it from the main pass and list it
    /// when the defence asks again.
    #[test]
    fn x157_f1_the_defence_judges_a_spend_by_its_pubkey() {
        const N: u64 = 2100;
        let dir = repro_temp_dir("x157f1-defence");
        let (key, h) = x157_key(23);
        let spend = x157_spend(
            OutPoint {
                txid: Hash256::from_stored([5u8; 32]),
                vout: 0,
            },
            &key,
            2,
        );
        let mut extras = vec![Vec::new(); N as usize];
        extras[2049].push(spend.clone());
        let (blocks, by_txid) = repro_chain_extras(N, 1, &extras);
        let watch = WatchSet {
            hash160s: vec![h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone()],
        };
        let log = OrderLog::default();
        let peers = (0..2)
            .map(|i| {
                let mut p = OrderPeer::new(i, &blocks, &by_txid, &key, &log);
                p.blind = true;
                Box::new(p) as Box<dyn ScanPeer>
            })
            .collect();
        let (net, mut sess) = x157_session(&dir, &blocks, peers, &watch);
        let mut events = Vec::new();
        for _ in 0..100 {
            let b = net.drive_batch(&mut sess).unwrap();
            events.extend(b.events);
            if b.done {
                break;
            }
        }
        assert!(
            x157_txids(&events).contains(&spend.txid()),
            "the defence delivers the spend"
        );
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                ScanEvent::Warning { message } if message.contains("touches watched material")
            )),
            "the defence judges it a catch, not a false positive"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X157-f1 (F1): the event cap closes a batch while the coin at 420
    /// is still out (its block comes last) and the spend at 421 is already
    /// in. The capped close holds the spend back; the batch with the coin
    /// hands both, the coin first. What it held back does not fill the next
    /// batch.
    #[test]
    fn x157_f1_a_capped_close_holds_the_spend_back() {
        const N: u64 = 2000;
        const COIN_AT: u64 = 420;
        let dir = repro_temp_dir("x157f1-cap");
        let (key, h) = x157_key(24);
        let coin = repro_receive_tx(31_000_000, h);
        let spend = x157_spend(
            OutPoint {
                txid: coin.txid(),
                vout: 0,
            },
            &key,
            3,
        );
        let mut extras = vec![Vec::new(); N as usize];
        let mut always = HashSet::new();
        for at in 1..COIN_AT {
            for i in 0..14u32 {
                let t = repro_make_tx(40_000_000 + (at as u32) * 100 + i);
                always.insert(t.txid());
                extras[(at - 1) as usize].push(t);
            }
        }
        extras[(COIN_AT - 1) as usize].push(coin.clone());
        extras[COIN_AT as usize].push(spend.clone());
        let (blocks, by_txid) = repro_chain_extras(N, 1, &extras);
        let always = Arc::new(always);
        let watch = WatchSet {
            hash160s: vec![h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone()],
        };
        let log = OrderLog::default();
        let peers = (0..2)
            .map(|i| {
                let mut p = OrderPeer::new(i, &blocks, &by_txid, &key, &log);
                p.lag = 40;
                p.always = Arc::clone(&always);
                p.hold = Some(COIN_AT);
                Box::new(p) as Box<dyn ScanPeer>
            })
            .collect();
        let (net, mut sess) = x157_session(&dir, &blocks, peers, &watch);
        let first = net.drive_batch(&mut sess).unwrap();
        assert!(
            !first.done && first.scanned < COIN_AT - 1,
            "the cap closes the first batch below the coin (at {})",
            first.scanned
        );
        assert!(
            !x157_txids(&first.events).contains(&spend.txid())
                && x157_txids(&sess.events).contains(&spend.txid()),
            "the spend is in, and held back"
        );
        assert!(
            !HeldCount::default().capped(&sess.events, sess.frontier),
            "what the close held back does not fill the next batch"
        );
        let mut handed = x157_txids(&first.events);
        for _ in 0..20 {
            let b = net.drive_batch(&mut sess).unwrap();
            handed.extend(x157_txids(&b.events));
            if b.done || handed.contains(&spend.txid()) {
                break;
            }
        }
        assert!(
            x157_pos(&handed, coin.txid()) < x157_pos(&handed, spend.txid()),
            "the coin is handed before its spend"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X157-f1 (F2): the quick peer's matches above the frontier wait at
    /// the first boundary; the session changes its peers there, and the new
    /// scanner delivers those heights again. No tx is handed twice. The key's
    /// hash160 and pubkey sit on different peers, so the quick one holds a
    /// match every 200 blocks whatever the split.
    #[test]
    fn x157_f1_a_peer_switch_hands_no_held_tx_twice() {
        let (key, _) = x157_key(25);
        let mut rig = SwitchRig::keyed(
            "x157f1-switch",
            &[(A, Some(QUICK)), (B, Some(SLOW)), (C, None)],
            SWITCH_BLOCKS,
            Some(&key),
        );
        assert!(!rig.batch());
        let held = SCAN_SESSION.with(|slot| {
            let sess = slot.take().unwrap();
            let n = held_back(&sess.events, sess.frontier);
            slot.set(Some(sess));
            n
        });
        assert!(held > 0, "the boundary holds txs back");
        rig.revive(C, QUICK);
        assert!(!rig.batch());
        assert_eq!(rig.connected(), [A, C], "{:?}", rig.dials());
        let mut once = BTreeSet::new();
        let twice: Vec<&(Hash256, u64)> = rig.handed.iter().filter(|t| !once.insert(**t)).collect();
        assert!(twice.is_empty(), "handed twice: {twice:?}");
    }

    /// P6-X157-f1 (F3): a fork the headers followed reaches a session only
    /// where it has asked for blocks. A tip fork above its reach keeps it
    /// (and another store's fork is none of its business) until the reach
    /// passes the fork; a fork between its frontier and its reach ends it.
    #[test]
    fn x157_f1_a_fork_inside_the_reach_ends_the_session() {
        const N: u64 = 6000;
        let (key, h) = x157_key(26);
        let (blocks, by_txid) = repro_chain_extras(N, 1, &vec![Vec::new(); N as usize]);
        let watch = WatchSet {
            hash160s: vec![h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone()],
        };
        let session = |dir: &Path| {
            let log = OrderLog::default();
            let peers = (0..2)
                .map(|i| {
                    Box::new(OrderPeer::new(i, &blocks, &by_txid, &key, &log)) as Box<dyn ScanPeer>
                })
                .collect();
            x157_session(dir, &blocks, peers, &watch)
        };

        let dir = repro_temp_dir("x157f1-tipfork");
        let (net, mut sess) = session(&dir);
        let b = net.drive_batch(&mut sess).unwrap();
        let reach = sess.scanner.reach();
        assert!(reach > b.scanned && reach + 1000 < N, "reach {reach}");
        assert_eq!(LiveNet::forked_under(&mut sess), None);
        note_followed_fork(&dir, N - 2);
        note_followed_fork(Path::new("/elsewhere"), 1);
        assert_eq!(
            LiveNet::forked_under(&mut sess),
            None,
            "a tip fork above the reach keeps the session"
        );
        while sess.scanner.reach() < N - 2 {
            assert!(!net.drive_batch(&mut sess).unwrap().done);
        }
        assert_eq!(
            LiveNet::forked_under(&mut sess),
            Some(N - 2),
            "the session ends once its reach has passed the fork"
        );
        std::fs::remove_dir_all(&dir).ok();

        let dir = repro_temp_dir("x157f1-fork");
        let (net, mut sess) = session(&dir);
        net.drive_batch(&mut sess).unwrap();
        assert!(sess.scanner.reach() > sess.frontier + 5);
        note_followed_fork(&dir, sess.frontier + 5);
        assert_eq!(
            LiveNet::forked_under(&mut sess),
            Some(sess.frontier + 5),
            "a fork inside the reach ends the session"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X157-f2 (case b of the review): the first batch is closed by the
    /// event cap inside the scanner's first block range, so its boundary
    /// keeps a fork just above the reach. In the next drive the front range
    /// completes without closing the batch, the window moves on and the
    /// reach passes the fork, while a hole at 600 (served only behind the
    /// first request above the fork) holds the frontier; then the frontier
    /// bursts past the fork. The close would hand the txs of the replaced
    /// blocks and report a height above the fork; the drive hands nothing
    /// above it, reports nothing above it, and the session is not handed on.
    #[test]
    fn x157_f2_a_drive_that_passes_a_fork_hands_nothing_above_it() {
        const N: u64 = 6000;
        const HOLE: u64 = 600;
        let dir = repro_temp_dir("x157f2-drive");
        let (key, h) = x157_key(27);
        let mut extras = vec![Vec::new(); N as usize];
        let mut always = HashSet::new();
        for at in 1..=300u64 {
            for i in 0..20u32 {
                let t = repro_make_tx(50_000_000 + (at as u32) * 100 + i);
                always.insert(t.txid());
                extras[(at - 1) as usize].push(t);
            }
        }
        for at in (10..=N).step_by(10) {
            extras[(at - 1) as usize].push(repro_receive_tx(32_000_000 + at as u32, h));
        }
        let (blocks, by_txid) = repro_chain_extras(N, 1, &extras);
        let always = Arc::new(always);
        let watch = WatchSet {
            hash160s: vec![h],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: vec![key.clone()],
        };
        // The first window: MAX_INFLIGHT_BATCHES ranges of BATCH_SIZE.
        let fork = 4 * crate::scan::scanner::BATCH_SIZE + 1;
        let log = OrderLog::default();
        let peers = (0..2)
            .map(|i| {
                let mut p = OrderPeer::new(i, &blocks, &by_txid, &key, &log);
                p.always = Arc::clone(&always);
                p.hold = Some(HOLE);
                p.hold_until = fork;
                Box::new(p) as Box<dyn ScanPeer>
            })
            .collect();
        let (net, mut sess) = x157_session(&dir, &blocks, peers, &watch);
        let first = net.drive_batch(&mut sess).unwrap();
        assert!(
            !first.done
                && (HOLE - SCAN_PERSIST_BLOCKS..crate::scan::scanner::BATCH_SIZE)
                    .contains(&first.scanned),
            "the cap closes the first batch inside the first range, less than a batch \
             below the hole (at {})",
            first.scanned
        );
        assert_eq!(
            sess.scanner.reach() + 1,
            fork,
            "the fork lies just above the reach"
        );
        note_followed_fork(&dir, fork);
        assert_eq!(
            LiveNet::forked_under(&mut sess),
            None,
            "the fork lies ahead of the reach"
        );
        let b = net.drive_batch(&mut sess).unwrap();
        assert!(
            sess.scanner.reach() >= fork && sess.frontier > fork,
            "the drive passes the fork (reach {}, frontier {})",
            sess.scanner.reach(),
            sess.frontier
        );
        let above: Vec<u64> = b
            .events
            .iter()
            .filter_map(|ev| match ev {
                ScanEvent::Tx { height, .. } if *height > fork => Some(*height),
                _ => None,
            })
            .collect();
        assert!(
            above.is_empty(),
            "txs of the replaced blocks were handed: {above:?}"
        );
        assert!(
            !b.done && b.scanned <= fork,
            "scanned {} is above the fork {fork}",
            b.scanned
        );
        assert!(
            sess.forks.reached(sess.scanner.reach()).is_some(),
            "the session is not handed on"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X157-f2: the same through `scan_batch`. A fork inside the reach of
    /// the session in the slot ends it at the next boundary: a new session
    /// (new dials) scans on from the same point. A fork just above the new
    /// session's reach keeps it until a drive passes the fork: that batch
    /// hands nothing, reports no progress and leaves no session behind.
    /// Nothing is missed in the end.
    #[test]
    fn x157_f2_scan_batch_drops_a_session_the_fork_reached() {
        let mut rig = SwitchRig::new("x157f2-batch", &[(A, Some(QUICK)), (B, Some(QUICK))]);
        let peek = || {
            SCAN_SESSION.with(|slot| {
                let sess = slot.take();
                let seen = sess
                    .as_ref()
                    .map(|s| (s.frontier, s.scanner.reach(), s.store_dir.clone()));
                slot.set(sess);
                seen
            })
        };
        assert!(!rig.batch());
        let (frontier, reach, dir) = peek().expect("a session in the slot");
        assert!(reach > frontier + 5, "reach {reach}, frontier {frontier}");
        let dials = rig.dials().len();
        note_followed_fork(&dir, frontier + 5);
        let start = rig.next;
        assert!(!rig.batch());
        assert!(
            rig.dials().len() > dials,
            "a new session dials its peers: {:?}",
            rig.dials()
        );
        assert!(
            rig.next > start,
            "and scans on from {start} (next {})",
            rig.next
        );

        let (_, reach, _) = peek().expect("the new session in the slot");
        note_followed_fork(&dir, reach + 1);
        let mut ended = false;
        for _ in 0..20 {
            let (start, handed) = (rig.next, rig.handed.len());
            if rig.batch() {
                break;
            }
            if peek().is_none() {
                assert_eq!(
                    rig.next, start,
                    "the batch the fork ended shows no progress"
                );
                assert!(
                    rig.handed[handed..].is_empty(),
                    "it handed {:?}",
                    &rig.handed[handed..]
                );
                ended = true;
                break;
            }
        }
        assert!(ended, "a drive past the fork ends the session");
        rig.finish();
    }
}
