//! TCP scan peers over rl-p2p's transport (P3-A4-4; PLAN §5.8).
//!
//! [`TcpScanPeer`] is the live-network implementation of
//! [`super::peer::ScanPeer`]: one dedicated OS thread runs a
//! single-threaded tokio runtime that connects ([`rl_p2p::peer::transport::connect`]),
//! completes the `version`/`verack` handshake, and then pumps frames both
//! directions — outbound commands (`filterload`, `getdata`, `filteradd`)
//! and inbound `merkleblock` / `tx` / `notfound` payloads. Inbound
//! messages land in a bounded queue that the synchronous scanner core
//! drains through [`ScanPeer::next_message`].
//!
//! Only peers advertising [`NODE_BLOOM`] are accepted: Core disconnects
//! (and never answers `filterload` for) any peer without it, and the
//! card's network rule forbids sending `filterload` to such peers.
//!
//! A peer that advertises NODE_BLOOM but later drops the connection
//! reports its death through the request methods (`PeerError`) —
//! including the last reported error text — and the scanner retires
//! it (re-partitioning its unfinished range across the live peers)
//! instead of stalling on it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use rl_p2p::cmd::{Command, names};
use rl_p2p::discovery::MAX_SCRIPT_ELEMENT_SIZE;
use rl_p2p::discovery::{FilterAdd, GetHeaders, Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::rate::{Clock, RateLimit, UnsolicitedGuard};
use rl_p2p::peer::transport::{Endpoint, FrameReader, Proxy, Transport, connect};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::{Decodable, Encodable};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::error::TrySendError;

use super::headers::HeaderProvider;
use super::peer::{MempoolPeer, PeerError, ScanMessage, ScanPeer};

/// The `NODE_BLOOM` service bit (Core `CSERVICE_FLAGS`): the peer accepts
/// BIP37 `filterload`. Only peers advertising it may be scan peers.
pub const NODE_BLOOM: u64 = 1 << 2;

/// Connect timeout for a scan peer (PLAN §5.8 liveness budget).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Session read timeout: the gap after the last inbound byte, beyond
/// which the worker ends the session with a `read timeout` error.
/// Outbound pings do not count as inbound bytes, so a peer that stops
/// sending is dropped.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Liveness ping interval while the session is idle.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// How long `connect` waits for the handshake result.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(15);
/// How long `send_frame` retries a full command channel before
/// declaring the session dead: a full queue means the worker is busy,
/// not gone — but one that stays this far behind cannot keep up with
/// the scan.
const SEND_FULL_TIMEOUT: Duration = Duration::from_secs(5);
/// Sleep between full-queue retries in `send_frame`.
const SEND_FULL_RETRY: Duration = Duration::from_millis(1);

/// One message the worker thread reports to the owning peer.
enum Inbound {
    /// Handshake complete; the peer's advertised service bits.
    Ready(u64),
    /// A scanner-relevant payload.
    Msg(ScanMessage),
    /// The session is over with this reason.
    Error(String),
}

/// One command the owning peer sends to the worker thread.
enum OutCmd {
    /// Write this frame to the peer.
    Frame(Frame),
    /// Close the session after the command is handled.
    Close,
}

/// Bound for the session's shared inbound channel (P6-F013, finding 013
/// item 4): a few thousand messages, so a peer cannot queue without
/// limit while the scanner is busy elsewhere — a full channel blocks
/// the worker's send, and TCP pushes back on the socket instead.
pub const INBOUND_BOUND: usize = 4096;

/// One message on the session's shared inbound channel: the sending
/// peer's index (its slot in the scanner's peer list) and the payload.
pub type SharedInbound = (usize, ScanMessage);

/// Lock a `Mutex`, recovering the guard from a poisoned lock. A lock is
/// poisoned only if a thread panicked while holding it; the queue's
/// memory stays intact, so the guard is usable (same recovery as
/// [`crate::pow::pool`]).
fn inbox_lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The shared bounded inbound channel of ONE scan session (P6-F013,
/// finding 013 items 2 and 4). Every peer of the session pushes its
/// `merkleblock` / `tx` / `notfound` payloads into it — tagged with its
/// index — instead of an UNBOUNDED per-peer channel that could grow
/// without limit while the scanner was busy elsewhere. The scanner
/// ([`super::scanner::Scanner::attach_inbound`]) drains it at the start
/// of every round and BLOCKS on it for one beat in a quiet round
/// instead of sleeping and re-polling — the 10 ms walk-and-poll cycle
/// that kept a core busy through a full-history pass (finding 013).
///
/// A `send` on a full queue parks the sending worker until the scanner
/// drains some, so the worker stops reading its socket and TCP pushes
/// back on the peer — the bound is enforced by the queue, not by a
/// drop. Build one per session with [`session_inbound`] and hand the
/// same `Arc` to every peer's [`TcpScanPeer::connect_with_inbound`].
///
/// A worker parked on a full queue gives up when its peer is dropped:
/// the drop sets that worker's stop flag and calls
/// [`Self::wake_senders`], so [`Self::send_unless`] returns `false` and
/// the drop's join cannot hang (P6-F013 review fix).
#[derive(Debug)]
pub struct BoundedInbox {
    queue: Mutex<VecDeque<SharedInbound>>,
    not_empty: Condvar,
    not_full: Condvar,
    cap: usize,
}

impl BoundedInbox {
    /// A queue holding at most `cap` tagged messages (clamped to ≥1).
    pub fn new(cap: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            cap: cap.max(1),
        }
    }

    /// Number of messages currently queued.
    pub fn len(&self) -> usize {
        inbox_lock(&self.queue).len()
    }

    /// Whether the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Push a tagged message. If the queue already holds `cap`
    /// messages this BLOCKS until the scanner pops some — the sending
    /// worker thread parks here, so it stops reading its socket and
    /// TCP applies back-pressure to the peer (the finding's bound).
    /// It never gives up; a peer's worker uses [`Self::send_unless`].
    pub fn send(&self, msg: SharedInbound) {
        let never = AtomicBool::new(false);
        let _ = self.send_unless(msg, &never);
    }

    /// [`Self::send`] that gives up once `stop` is set: it returns
    /// `false` without queueing, at once if `stop` is already set, or
    /// when [`Self::wake_senders`] wakes it while it is parked on a full
    /// queue (P6-F013 review fix: the peer's drop sets the flag, wakes
    /// the senders, then joins the worker). `true` = queued.
    pub fn send_unless(&self, msg: SharedInbound, stop: &AtomicBool) -> bool {
        let mut guard = inbox_lock(&self.queue);
        loop {
            if stop.load(Ordering::Acquire) {
                // Pass on a pop's single wake-up this sender may have
                // taken, so a live sender parked beside it is not left
                // waiting on room that is already free.
                self.not_full.notify_one();
                return false;
            }
            if guard.len() < self.cap {
                break;
            }
            guard = self
                .not_full
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        guard.push_back(msg);
        self.not_empty.notify_one();
        true
    }

    /// Wake every sender parked on a full queue so each re-checks its
    /// stop flag (set the flag first). Taking the lock orders this after
    /// a sender's check-then-wait, so no wake-up is lost.
    pub fn wake_senders(&self) {
        let _guard = inbox_lock(&self.queue);
        self.not_full.notify_all();
    }

    /// The most messages the queue holds at once. The scanner bounds
    /// its per-peer staging by the same number.
    #[must_use]
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Pop one queued message WITHOUT blocking (`None` if the queue is
    /// empty) — the scanner's per-round drain.
    pub fn try_pop(&self) -> Option<SharedInbound> {
        let mut guard = inbox_lock(&self.queue);
        let msg = guard.pop_front();
        if msg.is_some() {
            self.not_full.notify_one();
        }
        msg
    }

    /// Block for up to `timeout` waiting for one tagged message
    /// ([`None`] on timeout) — the scanner's quiet-round wake: it
    /// sleeps on the channel instead of a fixed 10 ms `thread::sleep`,
    /// and returns as soon as ANY peer delivers.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<SharedInbound> {
        let mut guard = inbox_lock(&self.queue);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(msg) = guard.pop_front() {
                self.not_full.notify_one();
                return Some(msg);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (g, _status) = self
                .not_empty
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            guard = g;
            // A spurious wake re-enters the loop; an empty queue at the
            // deadline returns `None` on the next check.
        }
    }
}

/// The shared bounded inbound channel of ONE scan session, ready to be
/// shared between the session's peers (they `send` into it) and the
/// scanner (`attach_inbound` the receiver side). See [`BoundedInbox`].
pub fn session_inbound() -> Arc<BoundedInbox> {
    Arc::new(BoundedInbox::new(INBOUND_BOUND))
}

/// P6-V40c (finding 043b): the private inbox bound of a mempool-pool peer,
/// a session the pool holds between rounds (`live::LiveNet`). Between two
/// rounds an honest Core peer sends a few announcements (a trickled tx
/// `inv` every ~5 s, one block and one `clsig` `inv` per block); during a
/// round the watcher drains every poll (100 ms). 1,024 messages is hours
/// of honest announcements.
pub const POOL_INBOX_MESSAGES: usize = 1024;
/// The pool inbox's byte bound (the wire bytes of the queued frames): two
/// maximum-size (4 MiB) frames, so one honest maximum-size reply always fits.
pub const POOL_INBOX_BYTES: usize = 8 << 20;
/// How long a pool peer's worker waits on a full inbox before it ends the
/// session: a round drains every 100 ms, so an inbox still full after this
/// is not being read, and the pool drops the peer.
pub const POOL_INBOX_FULL_GRACE: Duration = Duration::from_secs(2);

/// What a peer's private inbox does when it is full (P6-V40c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnFull {
    /// Park the worker until the owner drains: no message is lost, the
    /// worker stops reading its socket and TCP pushes back (scan peers, the
    /// same rule as [`BoundedInbox`]).
    Wait,
    /// Park the worker at most this long; an inbox that stays full ends the
    /// session with the reason, and the owner drops the peer (the mempool
    /// pool).
    DropAfter(Duration),
}

/// The bound of a peer's PRIVATE inbox (P6-V40c, finding 043b): before, a
/// peer opened without the shared [`BoundedInbox`] reported into an
/// unbounded channel, so a held mempool session queued every frame until
/// the next round. `Ready` and the final death report are outside the
/// bound (one each per session), so a death reason always arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboxBound {
    /// The most scan messages queued at once.
    pub messages: usize,
    /// The most wire bytes queued at once (a single message always fits
    /// an empty inbox).
    pub bytes: usize,
    /// What a full inbox does.
    pub on_full: OnFull,
}

impl InboxBound {
    /// A standalone scan peer: the shared inbox's count bound
    /// ([`INBOUND_BOUND`]) with back-pressure, so the scan loses nothing.
    pub const SCAN: Self = Self {
        messages: INBOUND_BOUND,
        bytes: usize::MAX,
        on_full: OnFull::Wait,
    };
    /// A mempool-pool peer: [`POOL_INBOX_MESSAGES`] / [`POOL_INBOX_BYTES`],
    /// dropped once its inbox stays full for [`POOL_INBOX_FULL_GRACE`].
    pub const POOL: Self = Self {
        messages: POOL_INBOX_MESSAGES,
        bytes: POOL_INBOX_BYTES,
        on_full: OnFull::DropAfter(POOL_INBOX_FULL_GRACE),
    };
}

/// The per-session limits of a [`TcpScanPeer`]'s worker (P6-V40c): its
/// private inbox bound and the unsolicited-traffic rule
/// ([`rl_p2p::peer::rate`]) with the clock that rule reads.
#[derive(Debug, Clone)]
pub struct SessionLimits {
    /// The private inbox bound.
    pub inbox: InboxBound,
    /// N frames / M bytes per second of commands the wallet did not ask for.
    pub rate: RateLimit,
    /// The clock of the rate rule (a manual one in tests).
    pub clock: Clock,
}

impl SessionLimits {
    /// A scan peer: [`InboxBound::SCAN`], the default rate, system clock.
    #[must_use]
    pub fn scan() -> Self {
        Self {
            inbox: InboxBound::SCAN,
            rate: RateLimit::DEFAULT,
            clock: Clock::System,
        }
    }

    /// A mempool-pool peer: [`InboxBound::POOL`], the default rate, system
    /// clock.
    #[must_use]
    pub fn pool() -> Self {
        Self {
            inbox: InboxBound::POOL,
            ..Self::scan()
        }
    }
}

/// What a peer's private inbox holds now, and the most it held at once
/// (scan messages and their wire bytes; control reports not counted).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InboxStats {
    /// Messages queued now.
    pub messages: usize,
    /// Wire bytes queued now.
    pub bytes: usize,
    /// The most messages queued at once.
    pub peak_messages: usize,
    /// The most wire bytes queued at once.
    pub peak_bytes: usize,
}

struct InboxState {
    queue: VecDeque<(Inbound, usize)>,
    stats: InboxStats,
    /// The worker's end was dropped (it exited): an empty queue is then
    /// "disconnected", like a dropped `mpsc::Sender`.
    worker_gone: bool,
    /// The owner dropped the peer: pushes are moot and return at once.
    owner_gone: bool,
}

/// A peer's private inbox (P6-V40c): the [`BoundedInbox`] pattern for the
/// worker → owner channel, with a byte bound and an [`OnFull`] rule.
struct PeerInbox {
    state: Mutex<InboxState>,
    not_empty: Condvar,
    not_full: Condvar,
    bound: InboxBound,
}

/// Why a scan message was not queued.
enum PushError {
    /// The owner dropped the peer: the message is moot.
    OwnerGone,
    /// The inbox stayed full past the grace: the session must end.
    StayedFull(InboxStats),
}

/// The worker's end of a [`PeerInbox`]; dropping it (the worker exits)
/// marks the inbox disconnected.
struct InboxTx(Arc<PeerInbox>);

/// The owner's end of a [`PeerInbox`].
struct InboxRx(Arc<PeerInbox>);

impl std::fmt::Debug for InboxRx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxRx")
            .field("bound", &self.0.bound)
            .field("stats", &inbox_lock(&self.0.state).stats)
            .finish()
    }
}

/// A private inbox with this bound: (worker end, owner end).
fn peer_inbox(bound: InboxBound) -> (InboxTx, InboxRx) {
    let inbox = Arc::new(PeerInbox {
        state: Mutex::new(InboxState {
            queue: VecDeque::new(),
            stats: InboxStats::default(),
            worker_gone: false,
            owner_gone: false,
        }),
        not_empty: Condvar::new(),
        not_full: Condvar::new(),
        bound: InboxBound {
            messages: bound.messages.max(1),
            ..bound
        },
    });
    (InboxTx(Arc::clone(&inbox)), InboxRx(inbox))
}

impl InboxTx {
    /// Queue a control report (`Ready`, the final `Error`): outside the
    /// bound and never blocking, so the death reason always arrives.
    fn send_control(&self, msg: Inbound) {
        debug_assert!(!matches!(msg, Inbound::Msg(_)));
        let mut g = inbox_lock(&self.0.state);
        g.queue.push_back((msg, 0));
        self.0.not_empty.notify_one();
    }

    /// Queue one scan message of `bytes` wire bytes under the bound. A
    /// full inbox parks the worker ([`OnFull::Wait`]: until the owner
    /// drains; [`OnFull::DropAfter`]: at most the grace, then
    /// `StayedFull`).
    fn send_msg(&self, msg: ScanMessage, bytes: usize) -> Result<(), PushError> {
        let inbox = &*self.0;
        let deadline = match inbox.bound.on_full {
            OnFull::Wait => None,
            OnFull::DropAfter(grace) => Some(Instant::now() + grace),
        };
        let mut g = inbox_lock(&inbox.state);
        loop {
            if g.owner_gone {
                return Err(PushError::OwnerGone);
            }
            let s = g.stats;
            if s.messages == 0
                || (s.messages < inbox.bound.messages
                    && s.bytes.saturating_add(bytes) <= inbox.bound.bytes)
            {
                break;
            }
            match deadline {
                None => {
                    g = inbox
                        .not_full
                        .wait(g)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(PushError::StayedFull(s));
                    }
                    g = inbox
                        .not_full
                        .wait_timeout(g, deadline - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }
        g.queue.push_back((Inbound::Msg(msg), bytes));
        let s = &mut g.stats;
        s.messages += 1;
        s.bytes = s.bytes.saturating_add(bytes);
        s.peak_messages = s.peak_messages.max(s.messages);
        s.peak_bytes = s.peak_bytes.max(s.bytes);
        inbox.not_empty.notify_one();
        Ok(())
    }
}

impl Drop for InboxTx {
    fn drop(&mut self) {
        let mut g = inbox_lock(&self.0.state);
        g.worker_gone = true;
        self.0.not_empty.notify_all();
    }
}

impl InboxRx {
    /// Pop the front item, keeping the counts.
    fn pop(&self, g: &mut InboxState) -> Option<Inbound> {
        let (msg, bytes) = g.queue.pop_front()?;
        if matches!(msg, Inbound::Msg(_)) {
            g.stats.messages = g.stats.messages.saturating_sub(1);
            g.stats.bytes = g.stats.bytes.saturating_sub(bytes);
            self.0.not_full.notify_one();
        }
        Some(msg)
    }

    /// `mpsc::Receiver::try_recv`'s contract: `Empty`, or `Disconnected`
    /// once the worker is gone and the queue is drained.
    fn try_recv(&self) -> Result<Inbound, TryRecvError> {
        let mut g = inbox_lock(&self.0.state);
        match self.pop(&mut g) {
            Some(msg) => Ok(msg),
            None if g.worker_gone => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }

    /// Wait up to `timeout` for one item (`None` on timeout, or once the
    /// worker is gone with nothing queued).
    fn recv_timeout(&self, timeout: Duration) -> Option<Inbound> {
        let deadline = Instant::now() + timeout;
        let mut g = inbox_lock(&self.0.state);
        loop {
            if let Some(msg) = self.pop(&mut g) {
                return Some(msg);
            }
            let now = Instant::now();
            if g.worker_gone || now >= deadline {
                return None;
            }
            g = self
                .0
                .not_empty
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The owner is dropping the peer: wake a worker parked on a full
    /// inbox so it returns instead of hanging the drop's join.
    fn close(&self) {
        let mut g = inbox_lock(&self.0.state);
        g.owner_gone = true;
        self.0.not_full.notify_all();
    }

    fn stats(&self) -> InboxStats {
        inbox_lock(&self.0.state).stats
    }

    /// The worker has exited (its end was dropped).
    fn worker_gone(&self) -> bool {
        inbox_lock(&self.0.state).worker_gone
    }
}

/// P4F-15 (finding 030): the height → block-hash index shared by every
/// scan peer of one session. Before, each [`TcpScanPeer`] built its own
/// `BTreeMap<u64, Hash256>` over the WHOLE scan range at connect — four
/// decodes of every header and four copies of ~1.47 M entries for a
/// full-history restore. Now one pass builds one `Vec<Hash256>` indexed
/// by `height − base` (32 B/entry) behind an `Arc`; every peer holds a
/// clone of the same allocation, and the mempool phase keeps ONE index
/// per `LiveNet`, extended on new tips instead of rebuilt per round.
#[derive(Debug)]
pub struct HeightIndex {
    inner: Arc<RwLock<HeightIndexInner>>,
}

#[derive(Debug)]
struct HeightIndexInner {
    /// Height of entry 0.
    base: u64,
    /// Entry `i` = the stored hash at `base + i`.
    hashes: Vec<Hash256>,
}

impl Clone for HeightIndex {
    /// Shares the same allocation (that is the point of the `Arc`).
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl HeightIndex {
    /// An empty index (base 0, no entries) — test helper.
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HeightIndexInner {
                base: 0,
                hashes: Vec::new(),
            })),
        }
    }

    /// Build the index over `[start ..= headers.tip()]` — ONE decode
    /// pass over the range (the per-peer connects used to do this once
    /// per peer). `start` above the stored tip is an error, as is a
    /// store with no headers or a gap inside the range.
    pub fn build(headers: &dyn HeaderProvider, start: u64) -> Result<Self, PeerError> {
        let Some(tip) = headers.tip() else {
            return Err(PeerError::Failed("no stored headers to index".into()));
        };
        if start > tip {
            return Err(PeerError::Failed(format!(
                "start {start} above stored tip {tip}"
            )));
        }
        let mut hashes = Vec::with_capacity((tip - start + 1) as usize);
        for h in start..=tip {
            let Some(hdr) = headers.header_at(h) else {
                return Err(PeerError::Failed(format!(
                    "header store missing height {h}"
                )));
            };
            hashes.push(hdr.hash());
        }
        Ok(Self {
            inner: Arc::new(RwLock::new(HeightIndexInner {
                base: start,
                hashes,
            })),
        })
    }

    /// The height of entry 0 (the index's start).
    #[must_use]
    pub fn base(&self) -> u64 {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        guard.base
    }

    /// The stored hash at `height` (`None` outside the built range).
    #[must_use]
    pub fn hash_at(&self, height: u64) -> Option<Hash256> {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        height
            .checked_sub(guard.base)
            .and_then(|i| guard.hashes.get(i as usize).copied())
    }

    /// The highest indexed height (`None` when empty).
    #[must_use]
    pub fn tip(&self) -> Option<u64> {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        (!guard.hashes.is_empty()).then(|| guard.base + (guard.hashes.len() - 1) as u64)
    }

    /// Grow the index to `new_tip`, decoding the new headers (a no-op
    /// when the index already reaches it). Idempotent: several peers
    /// extending the same shared index race to the same tip.
    pub fn extend_to(&self, headers: &dyn HeaderProvider, new_tip: u64) -> Result<(), PeerError> {
        let mut guard = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let current_len = guard.hashes.len();
        for h in (guard.base + current_len as u64)..=new_tip {
            let Some(hdr) = headers.header_at(h) else {
                return Err(PeerError::Failed(format!(
                    "header store missing height {h}"
                )));
            };
            guard.hashes.push(hdr.hash());
        }
        Ok(())
    }
}

/// A live BIP37 scan peer: an rl-p2p TCP session running on its own OS
/// thread, driven through the synchronous [`ScanPeer`] trait.
#[derive(Debug)]
pub struct TcpScanPeer {
    /// Where the peer lives (endpoint string, for errors).
    name: String,
    /// The network message magic (outbound frames).
    magic: [u8; 4],
    /// The session's shared height → block-hash index (finding 030):
    /// one copy per session, cloned across the peers, extended in
    /// place when the tip grows — turned `getdata` height batches into
    /// wire invs (`request_filtered_blocks`) without a per-peer map.
    index: HeightIndex,
    /// Commands for the worker thread.
    out: Option<tokio::sync::mpsc::Sender<OutCmd>>,
    /// Messages from the worker thread: the private inbox, bounded
    /// (P6-V40c, finding 043b).
    inbound: InboxRx,
    /// The worker thread (joined on drop; `None` once reaped).
    worker: Option<std::thread::JoinHandle<()>>,
    /// The session's shared inbox and this worker's stop flag, when the
    /// peer reports into one: the drop sets the flag and wakes the
    /// inbox's senders before it joins (P6-F013 review fix).
    inbox_stop: Option<(Arc<BoundedInbox>, Arc<AtomicBool>)>,
    /// Set once the session is known dead.
    dead: bool,
    /// The worker's last error text (`Inbound::Error`) — surfaced through
    /// [`ScanPeer::failure_reason`] so a stalled scan names the cause.
    last_error: Option<String>,
}

impl Drop for TcpScanPeer {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

impl TcpScanPeer {
    /// Stop the worker thread and reap it. First the shared-inbox stop
    /// flag (P6-F013 review fix): a worker parked on a full session
    /// inbox never reaches its `select!`, so without the flag the join
    /// below would hang. Then the close: `out` is taken, so even when
    /// the close cannot be queued (a full command channel) the dropped
    /// sender ends the worker's `recv`. A worker already gone just
    /// joins.
    fn stop_worker(&mut self) {
        // P6-V40c: a worker parked on a full PRIVATE inbox returns too.
        self.inbound.close();
        if let Some((inbox, stop)) = self.inbox_stop.as_ref() {
            stop.store(true, Ordering::Release);
            inbox.wake_senders();
        }
        if let Some(out) = self.out.take() {
            let _ = out.try_send(OutCmd::Close);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl TcpScanPeer {
    /// Connect to `endpoint`, run the handshake, and accept the peer only
    /// if it advertises [`NODE_BLOOM`]. `index` is the session's shared
    /// height → block-hash index (finding 030), built once over the scan
    /// range starting at its base — the peer holds a clone of it, not a
    /// copy of it.
    ///
    /// Direct connection with the default session read timeout
    /// (`READ_TIMEOUT`): a peer that stops sending for longer than that
    /// is dropped with a `read timeout` error.
    pub fn connect(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
    ) -> Result<Self, PeerError> {
        Self::connect_proxied(magic, endpoint, index, Proxy::None)
    }

    /// [`connect`] routed through `proxy` (PLAN §5.3, P4F-12):
    /// `Proxy::None` connects direct; `Proxy::Socks5` routes the
    /// connection through the proxy — a proxy failure is a `PeerError`,
    /// never a fallback to a direct connect (decision 2, fail closed).
    /// Default session read timeout.
    pub fn connect_proxied(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        proxy: Proxy,
    ) -> Result<Self, PeerError> {
        Self::connect_with(magic, endpoint, index, READ_TIMEOUT, proxy)
    }

    /// [`Self::connect_proxied`] reporting the scan payloads into the
    /// session's SHARED bounded inbound channel (P6-F013, finding 013
    /// items 2 and 4) — the production shape: both the live scan
    /// session (`live::LiveNet::start_session`) and the probe build ONE
    /// channel with [`session_inbound`], hand every peer's worker the
    /// same `Arc` tagged with the peer's slot in the scanner's list, and
    /// attach the receiver to the scanner via
    /// [`super::scanner::Scanner::attach_inbound`]. Same handshake /
    /// death-report routing as [`Self::connect_with_inbound`]; default
    /// session read timeout.
    pub fn connect_proxied_inbound(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        proxy: Proxy,
        inbound: Arc<BoundedInbox>,
        peer_index: usize,
    ) -> Result<Self, PeerError> {
        Self::connect_with_inbound(
            magic,
            endpoint,
            index,
            READ_TIMEOUT,
            proxy,
            inbound,
            peer_index,
        )
    }

    /// [`TcpScanPeer::connect_proxied`] with an explicit session read timeout.
    ///
    /// The session is live while inbound bytes keep arriving: it ends
    /// with a `read timeout` error once the gap since the last inbound
    /// byte passes `read_timeout` (outbound pings do not count). Tests
    /// set a short value so a silent peer dies in seconds, like
    /// `TcpSegmentFetcher::with_read_timeout`.
    pub fn connect_with(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        read_timeout: Duration,
        proxy: Proxy,
    ) -> Result<Self, PeerError> {
        Self::connect_with_limits(
            magic,
            endpoint,
            index,
            read_timeout,
            proxy,
            SessionLimits::scan(),
        )
    }

    /// A mempool-pool peer (P6-V40c, finding 043b): [`Self::connect_proxied`]
    /// with [`SessionLimits::pool`] — a bounded private inbox, and a
    /// session that ends (the pool drops the peer, naming the reason) once
    /// that inbox stays full for [`POOL_INBOX_FULL_GRACE`]. The pool holds
    /// its sessions between rounds, when nothing drains them.
    pub fn connect_pooled(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        proxy: Proxy,
    ) -> Result<Self, PeerError> {
        Self::connect_with_limits(
            magic,
            endpoint,
            index,
            READ_TIMEOUT,
            proxy,
            SessionLimits::pool(),
        )
    }

    /// [`Self::connect_with`] with explicit [`SessionLimits`] (P6-V40c):
    /// the private inbox bound, the unsolicited-traffic rate and its clock
    /// (tests pass a manual clock).
    pub fn connect_with_limits(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        read_timeout: Duration,
        proxy: Proxy,
        limits: SessionLimits,
    ) -> Result<Self, PeerError> {
        Self::connect_inner(magic, endpoint, index, read_timeout, proxy, None, limits)
    }

    /// What the private inbox holds now and the most it held at once
    /// (P6-V40c): scan messages and their wire bytes.
    #[must_use]
    pub fn inbox_stats(&self) -> InboxStats {
        self.inbound.stats()
    }

    /// Whether the session is over, noticed WITHOUT a round draining the
    /// inbox (P6-V40c): a held pool session whose worker ended between
    /// rounds (its inbox stayed full, the rate rule, a closed socket) is
    /// marked dead here with the worker's reported reason, so the pool
    /// drops it before the next round instead of driving a dead session.
    pub fn poll_closed(&mut self) -> bool {
        if !self.dead && self.inbound.worker_gone() {
            self.dead = true;
            self.drain_last_error("session ended without a reported error");
        }
        self.dead
    }

    /// [`Self::connect_with`] reporting the scan payloads into the
    /// session's SHARED bounded inbound channel (P6-F013, finding 013 items 2 and
    /// 4): build the channel with [`session_inbound`] and attach its
    /// receiver to the scanner via
    /// [`super::scanner::Scanner::attach_inbound`]. The handshake
    /// (`Ready`) and the worker's final death report still travel on
    /// this peer's private channel — the scanner's per-peer
    /// [`ScanPeer::next_message`] surfaces them — while
    /// `merkleblock` / `tx` / `notfound` payloads ride the shared
    /// channel tagged with `peer_index`, the peer's slot in the
    /// scanner's peer list. A full channel blocks the worker's send, so
    /// the worker stops reading its socket and TCP pushes back instead
    /// of the peer queueing without limit.
    pub fn connect_with_inbound(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        read_timeout: Duration,
        proxy: Proxy,
        inbound: Arc<BoundedInbox>,
        peer_index: usize,
    ) -> Result<Self, PeerError> {
        Self::connect_inner(
            magic,
            endpoint,
            index,
            read_timeout,
            proxy,
            Some((inbound, peer_index)),
            SessionLimits::scan(),
        )
    }

    fn connect_inner(
        magic: [u8; 4],
        endpoint: Endpoint,
        index: HeightIndex,
        read_timeout: Duration,
        proxy: Proxy,
        session_inbound: Option<(Arc<BoundedInbox>, usize)>,
        limits: SessionLimits,
    ) -> Result<Self, PeerError> {
        let name = format!("{endpoint}");
        let Some(tip) = index.tip() else {
            return Err(PeerError::Failed(format!(
                "{name}: no stored headers to index"
            )));
        };
        if index.base() > tip {
            return Err(PeerError::Failed(format!(
                "{name}: start {} above stored tip {tip}",
                index.base()
            )));
        }

        // P6-F013 review fix: the worker's stop flag for the shared
        // inbox. The drop sets it, so a worker parked on a full inbox
        // returns instead of hanging the join.
        let (worker_inbound, inbox_stop) = match session_inbound {
            Some((inbox, slot)) => {
                let stop = Arc::new(AtomicBool::new(false));
                (
                    Some((Arc::clone(&inbox), slot, Arc::clone(&stop))),
                    Some((inbox, stop)),
                )
            }
            None => (None, None),
        };
        let (out, out_rx) = tokio::sync::mpsc::channel::<OutCmd>(64);
        // P6-V40c (finding 043b): the private channel is bounded too.
        let (in_tx, inbound) = peer_inbox(limits.inbox);
        let worker = std::thread::Builder::new()
            .name(format!("scan-peer-{name}"))
            .spawn(move || {
                run_worker(
                    magic,
                    endpoint,
                    out_rx,
                    in_tx,
                    read_timeout,
                    proxy,
                    worker_inbound,
                    limits,
                )
            })
            .map_err(|e| PeerError::Failed(format!("{name}: spawn worker: {e}")))?;

        let mut peer = Self {
            name,
            magic,
            index,
            out: Some(out),
            inbound,
            worker: Some(worker),
            dead: false,
            last_error: None,
            inbox_stop,
        };
        // Wait for the handshake result (or a failure reason).
        match peer.inbound.recv_timeout(HANDSHAKE_WAIT) {
            Some(Inbound::Ready(services)) => {
                if services & NODE_BLOOM == 0 {
                    peer.stop_worker();
                    return Err(PeerError::Failed(format!(
                        "{}: services 0x{services:016x} do not advertise NODE_BLOOM",
                        peer.name
                    )));
                }
                Ok(peer)
            }
            Some(Inbound::Error(reason)) => {
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!("{}: {reason}", peer.name)))
            }
            Some(Inbound::Msg(_)) => {
                // Unreachable: the worker reports Ready before any message.
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!(
                    "{}: protocol order violated",
                    peer.name
                )))
            }
            None => {
                if let Some(worker) = peer.worker.take() {
                    let _ = worker.join();
                }
                Err(PeerError::Failed(format!(
                    "{}: no handshake within {HANDSHAKE_WAIT:?}",
                    peer.name
                )))
            }
        }
    }
}

/// Run the session on the worker thread: connect, handshake, then pump
/// frames until the peer goes away.
// The worker's whole configuration, moved in once from `connect_inner`.
#[allow(clippy::too_many_arguments)]
fn run_worker(
    magic: [u8; 4],
    endpoint: Endpoint,
    mut out_rx: tokio::sync::mpsc::Receiver<OutCmd>,
    in_tx: InboxTx,
    read_timeout: Duration,
    proxy: Proxy,
    session_inbound: Option<(Arc<BoundedInbox>, usize, Arc<AtomicBool>)>,
    limits: SessionLimits,
) {
    let report = |in_tx: &InboxTx, msg: Inbound| {
        in_tx.send_control(msg);
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            report(&in_tx, Inbound::Error(format!("tokio runtime: {e}")));
            return;
        }
    };
    runtime.block_on(async move {
        let name = format!("{endpoint}");
        // P6-F013 (finding 013, items 2 and 4): scan payloads ride the
        // session's shared BOUNDED channel tagged with the peer's index
        // — a full channel blocks this send, so the worker stops reading
        // its socket and TCP pushes back instead of the peer queueing
        // without limit. Without one (a standalone peer) they fall back
        // to the private channel, as before. `Ready` and the final
        // death report always travel the private channel.
        // P6-V40c (finding 043b): the private channel is a bounded
        // [`PeerInbox`]; `Err` carries the reason when it stayed full past
        // its grace (a pool peer) and the session must end.
        let report_msg = |msg: ScanMessage, bytes: usize| -> Result<(), String> {
            if let Some((inbox, peer_index, stop)) = &session_inbound {
                // `false` = the peer is being dropped: the message is
                // moot and the loop's next `select!` sees the close.
                let _ = inbox.send_unless((*peer_index, msg), stop);
                return Ok(());
            }
            match in_tx.send_msg(msg, bytes) {
                Ok(()) | Err(PushError::OwnerGone) => Ok(()),
                Err(PushError::StayedFull(s)) => Err(format!(
                    "inbound queue stayed full ({} messages / {} bytes queued, bound {} / {}) — peer dropped",
                    s.messages, s.bytes, limits.inbox.messages, limits.inbox.bytes
                )),
            }
        };
        // P6-V40c: N frames / M bytes per second of commands the wallet
        // did not ask for end the session; replies are never counted.
        let mut guard = UnsolicitedGuard::new(limits.rate, limits.clock.clone());
        let t =
            match tokio::time::timeout(CONNECT_TIMEOUT, connect(&endpoint, proxy, CONNECT_TIMEOUT))
                .await
            {
                Ok(Ok(t)) => t,
                Ok(Err(e)) => return report(&in_tx, Inbound::Error(format!("connect: {e}"))),
                Err(_) => return report(&in_tx, Inbound::Error("connect timeout".to_string())),
            };
        let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
        let info = match hs.start(read_timeout).await {
            Ok(info) => info,
            Err(e) => return report(&in_tx, Inbound::Error(format!("handshake: {e}"))),
        };
        report(&in_tx, Inbound::Ready(info.services));
        let mut t = hs.into_inner();
        // The silence clock starts when the last handshake byte arrived.
        // It is ABSOLUTE (last arrival + read_timeout), never rebuilt per
        // loop pass: rebuilding `timeout` each pass let the 10 s ping
        // tick win first and reset the countdown forever, so a peer that
        // stops sending was never timed out.
        let mut last_bytes = Instant::now();

        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await; // first tick completes immediately
        let mut ping_nonce = 0u64;

        // Inbound bytes accumulate in this caller-owned buffer. A
        // `read_buf` into it is cancel-safe (tokio keeps whatever bytes
        // it already filled when the read is cancelled inside the
        // select! below), and `take_frame` reassembles a frame split
        // across reads — the pre-fix worker read with a non-cancel-safe
        // `read_frame` (two `read_exact` calls), so a read cancelled by
        // a winning outbound/ping branch lost its half-frame and the
        // next decode failed mid-burst. `read_buf` only fills up to the
        // buffer's spare capacity (it does not extend an empty Vec);
        // `FrameReader::read_target` guarantees that room, and frames
        // leave through a cursor (P6-G18, finding 043a: no quadratic
        // copying behind a large frame).
        let mut reader = FrameReader::new(magic);

        loop {
            // Drain every complete frame already buffered before
            // touching the network again, so a burst queued behind a
            // busy outbound branch is still processed this round. An
            // oversize length declaration or a foreign magic ends the
            // session.
            loop {
                match reader.take_frame() {
                    Ok(Some(raw)) => {
                        let frame = match Frame::decode(&raw) {
                            Ok(frame) => frame,
                            Err(e) => return report(&in_tx, Inbound::Error(format!("frame: {e}"))),
                        };
                        // P6-V40c (finding 043b): count what the wallet
                        // did not ask for; over the rate ends the session.
                        let wire = raw.len();
                        if let Err(e) =
                            guard.on_received(frame.command.as_str(), &frame.payload, wire)
                        {
                            let reason = format!("{e} — peer dropped");
                            eprintln!("scan peer {name}: {reason}");
                            return report(&in_tx, Inbound::Error(reason));
                        }
                        // A scan peer must not die on a frame it does not
                        // consume. Core broadcasts every lock under
                        // `islock` (including deterministic locks) and
                        // other LLMQ traffic on the same session: check
                        // the command first and decode ONLY the commands
                        // we consume — merkleblock, tx, notfound and
                        // ping for the scan, plus inv / islock / isdlock
                        // for the mempool watcher (PLAN §5.9). A failure
                        // on those stays fatal; every other frame is
                        // skipped whole.
                        let decoded = if matches!(
                            frame.command.as_str(),
                            names::MERKLEBLOCK
                                | names::TX
                                | names::NOTFOUND
                                | names::PING
                                | names::INV
                                | names::ISLOCK
                                | names::ISDLOCK
                        ) {
                            match Payload::decode(&frame.command, &frame.payload) {
                                Ok(payload) => payload,
                                Err(e) => {
                                    return report(&in_tx, Inbound::Error(format!("payload: {e}")));
                                }
                            }
                        } else {
                            continue; // not ours — keep draining
                        };
                        let queued = match decoded {
                            Payload::MerkleBlock(mb) => {
                                report_msg(ScanMessage::MerkleBlock(mb), wire)
                            }
                            Payload::Tx(tx) => {
                                // P6-X162: hash the frame's exact payload bytes
                                // ONCE here, where they arrive. The decoder
                                // consumed every one of them (a trailing byte
                                // is a decode error) and every length prefix
                                // is canonical, so this equals `tx.txid()`
                                // without re-serialising the transaction.
                                let txid = Hash256::of(&frame.payload);
                                report_msg(ScanMessage::TxWithId { tx, txid }, wire)
                            }
                            Payload::Notfound(invs) => {
                                // One message per entry: share the frame's
                                // bytes between them.
                                let each = wire.div_ceil(invs.len().max(1));
                                invs.into_iter().try_for_each(|inv| {
                                    report_msg(ScanMessage::NotFound(inv.hash), each)
                                })
                            }
                            Payload::Inv(invs) => report_msg(ScanMessage::Inv(invs), wire),
                            Payload::IsLock(lock) => report_msg(ScanMessage::IsLock(lock), wire),
                            Payload::Ping(nonce) => {
                                let mut enc = Encoder::new();
                                if Payload::Pong(nonce).encode(&mut enc).is_err() {
                                    continue; // malformed — ignore
                                }
                                let Some(frame) = build_frame(magic, "pong", enc.finish()) else {
                                    continue;
                                };
                                if !write_or_die(&mut t, frame, &in_tx, "pong").await {
                                    return;
                                }
                                Ok(())
                            }
                            // addr / spork / whatever: not consumed here.
                            _ => Ok(()),
                        };
                        if let Err(reason) = queued {
                            eprintln!("scan peer {name}: {reason}");
                            return report(&in_tx, Inbound::Error(reason));
                        }
                    }
                    Ok(None) => break, // no more complete frames — fall to select!
                    Err(e) => return report(&in_tx, Inbound::Error(format!("frame: {e}"))),
                }
            }

            // True when a partial frame already waits in the reader: if
            // the peer closes before completing it, that frame is
            // truncated. (`read_target` below guarantees read headroom: a
            // full Vec would make read_buf report a false EOF.)
            let had_partial = reader.pending() > 0;

            // Once the gap since the last inbound byte passed
            // `read_timeout`, end the session. The pre-check (not just
            // the `timeout` below) makes this deterministic even when a
            // ping tick wins the select on the pass the deadline falls
            // due.
            let now = Instant::now();
            if now >= last_bytes + read_timeout {
                return report(&in_tx, Inbound::Error("read timeout".to_string()));
            }
            let remaining = (last_bytes + read_timeout) - now;

            tokio::select! {
                cmd = out_rx.recv() => match cmd {
                    Some(OutCmd::Frame(frame)) => {
                        // P6-V40c: what we ask for, its answers do not count.
                        guard.on_sent(frame.command.as_str(), &frame.payload);
                        if t.write_frame(&frame).await.is_err() {
                            return report(&in_tx, Inbound::Error("write failed".to_string()));
                        }
                    }
                    Some(OutCmd::Close) | None => {
                        // Name this exit: it is a silent path (no
                        // Inbound::Error), so without it the receiver
                        // would only see a bare channel disconnect.
                        report(
                            &in_tx,
                            Inbound::Error(
                                "outbound channel closed (close requested or peer dropped)"
                                    .to_string(),
                            ),
                        );
                        break
                    }
                },
                read = tokio::time::timeout(remaining, t.read_buf(reader.read_target())) => {
                    match read {
                        Err(_) => {
                            return report(&in_tx, Inbound::Error("read timeout".to_string()))
                        }
                        Ok(Err(e)) => {
                            // A read I/O error ends the session. Report
                            // it like any other session death so the
                            // scanner sees the reason and retires the
                            // peer instead of a silently vanishing
                            // worker.
                            let msg = if e.kind() == std::io::ErrorKind::UnexpectedEof {
                                "peer closed connection (I/O error)".to_string()
                            } else {
                                format!("read: {e}")
                            };
                            return report(&in_tx, Inbound::Error(msg));
                        }
                        Ok(Ok(0)) => {
                            // EOF. The drain above left no complete
                            // frame in `buf`; if a partial frame was
                            // waiting, the peer closed before finishing
                            // it.
                            let msg = if had_partial {
                                "peer closed connection mid-frame (truncated)"
                                    .to_string()
                            } else {
                                "peer closed connection (clean EOF)".to_string()
                            };
                            return report(&in_tx, Inbound::Error(msg));
                        }
                        Ok(Ok(n)) => {
                            // Inbound bytes arrived — reset the silence
                            // clock; loop and drain.
                            debug_assert!(n > 0);
                            last_bytes = Instant::now();
                        }
                    }
                }
                _ = ping.tick() => {
                    ping_nonce += 1;
                    let mut enc = Encoder::new();
                    enc.u64(ping_nonce);
                    let Some(frame) = build_frame(magic, "ping", enc.finish()) else {
                        continue;
                    };
                    guard.on_sent(frame.command.as_str(), &frame.payload);
                    if !write_or_die(&mut t, frame, &in_tx, "ping").await {
                        return;
                    }
                }
            }
        }
        // Clean close: nothing to report (the closed channel says it).
        let _ = name;
    });
}

/// Build one outbound frame, `None` when the command name is unknown.
pub(super) fn build_frame(magic: [u8; 4], command: &str, payload: Vec<u8>) -> Option<Frame> {
    let cmd = Command::new(command).ok()?;
    Frame::new(magic, cmd, payload).ok()
}

/// Write one frame to the peer. On a write failure the reason is reported
/// to the owner and `false` is returned (the session must end).
async fn write_or_die(t: &mut Transport, frame: Frame, in_tx: &InboxTx, what: &str) -> bool {
    match t.write_frame(&frame).await {
        Ok(()) => true,
        Err(_) => {
            in_tx.send_control(Inbound::Error(format!("{what} write failed")));
            false
        }
    }
}

/// Queue `frame` on the worker command channel. A full queue is NOT
/// death — the worker is busy, not gone — so the send is retried with
/// `SEND_FULL_RETRY` sleeps until `full_timeout` elapses; a closed
/// channel (the worker's sender dropped) is returned at once.
fn try_send_with_retry(
    out: &tokio::sync::mpsc::Sender<OutCmd>,
    frame: Frame,
    full_timeout: Duration,
) -> Result<(), TrySendError<OutCmd>> {
    let deadline = std::time::Instant::now() + full_timeout;
    let mut cmd = OutCmd::Frame(frame);
    loop {
        match out.try_send(cmd) {
            Ok(()) => return Ok(()),
            Err(e @ TrySendError::Closed(_)) => return Err(e),
            Err(TrySendError::Full(f)) => {
                if std::time::Instant::now() >= deadline {
                    return Err(TrySendError::Full(f));
                }
                cmd = f;
                std::thread::sleep(SEND_FULL_RETRY);
            }
        }
    }
}

impl ScanPeer for TcpScanPeer {
    fn load_filter(&mut self, filter: &crate::bloom::BloomFilter) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        // `rl_p2p::FilterLoad` is byte-exact with Core's `CBloomFilter`
        // serialization (cs-bytes vData | nHashFuncs u32 LE | nTweak u32
        // LE | nFlags u8, src/bloom.h @458a069) since P3-A4-4F added the
        // trailing `nFlags` byte — send it through the payload codec.
        let load = filter.to_filter_load();
        let mut enc = Encoder::new();
        load.encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{}: filterload encode: {e}", self.name)))?;
        self.send_frame("filterload", enc.finish())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let mut invs = Vec::with_capacity(heights.len());
        for &h in heights {
            // The shared session index (finding 030): one copy for every
            // peer of the session, built once over the range.
            let Some(hash) = self.index.hash_at(h) else {
                return Err(PeerError::Failed(format!(
                    "{}: no block hash for requested height {h}",
                    self.name
                )));
            };
            invs.push(Inv {
                inv_type: InvType::FilteredBlock,
                hash,
            });
        }
        self.send_getdata(&invs)
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let invs: Vec<Inv> = txids
            .iter()
            .map(|&hash| Inv {
                inv_type: InvType::Tx,
                hash,
            })
            .collect();
        self.send_getdata(&invs)
    }

    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        // One `filteradd` frame per element: Core's handler inserts exactly
        // one `vector<unsigned char>` per message (net_processing.cpp
        // FILTERADD) — a count-prefixed batch made it insert only the first
        // length byte (P3-A4-4D).
        for item in items {
            if item.len() > MAX_SCRIPT_ELEMENT_SIZE {
                // Core bans the sender (Misbehaving 100) on anything over
                // the limit — never send it.
                return Err(PeerError::Failed(format!(
                    "{}: filteradd element is {} bytes, over {MAX_SCRIPT_ELEMENT_SIZE} (Core would ban us)",
                    self.name,
                    item.len()
                )));
            }
            let add = FilterAdd { data: item.clone() };
            let mut enc = Encoder::new();
            add.encode(&mut enc)
                .map_err(|e| PeerError::Failed(format!("{}: filteradd encode: {e}", self.name)))?;
            self.send_frame("filteradd", enc.finish())?;
        }
        Ok(())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        match self.inbound.try_recv() {
            Ok(Inbound::Msg(msg)) => Some(msg),
            Ok(Inbound::Ready(_)) => {
                // Handshake result was consumed by `connect`; a second
                // `Ready` cannot happen — mark the peer dead and go
                // quiet, naming the anomaly.
                self.last_error =
                    Some("duplicate handshake ready from the session worker".to_string());
                self.dead = true;
                None
            }
            Ok(Inbound::Error(reason)) => {
                // The session died — remember why, mark it, go quiet.
                self.last_error = Some(reason);
                self.dead = true;
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // The worker's channel closed without an error report —
                // it exited a silent path (a clean close, or something
                // dropped its sender). Name that: it is the one death
                // class with no reported reason.
                self.last_error = Some(
                    "session channel closed without a reported error (worker exited a silent path)"
                        .to_string(),
                );
                self.dead = true;
                None
            }
        }
    }

    fn failure_reason(&self) -> Option<String> {
        self.last_error.clone()
    }

    /// A live session can still deliver (the worker's read timeout and
    /// ping keep it honest); only a dead one is exhausted.
    fn exhausted(&self) -> bool {
        self.dead
    }

    /// A dead session's requests hard-fail; it must not be asked for
    /// anything (a drained-but-live scripted peer may still be asked —
    /// see [`ScanPeer::dead`]).
    fn dead(&self) -> bool {
        self.dead
    }

    /// Tear the session down (PLAN §5.3 range stall): mark it dead so
    /// the scanner retires it into the survivors, name the cause for
    /// `failure_reason`, and ask the worker to close the socket. Drop
    /// joins the worker.
    fn disconnect(&mut self) {
        self.last_error = Some(
            "disconnected by the scanner: stalled without advancing its range (PLAN §5.3)"
                .to_string(),
        );
        self.dead = true;
        if let Some(out) = self.out.as_ref() {
            let _ = out.try_send(OutCmd::Close);
        }
    }
}

impl MempoolPeer for TcpScanPeer {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        // Empty payload (Core's MEMPOOL handler ignores the body).
        self.send_frame("mempool", Vec::new())
    }

    fn request_invs(&mut self, invs: &[Inv]) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        self.send_getdata(invs)
    }

    fn extend_heights(&mut self, headers: &dyn HeaderProvider) -> Result<(), PeerError> {
        if self.dead {
            return Err(self.dead_error());
        }
        let Some(new_tip) = headers.tip() else {
            return Ok(());
        };
        // Grow the SHARED index in place (finding 030): idempotent when
        // several peers of the session extend it to the same new tip —
        // the range walks only what is not indexed yet.
        self.index
            .extend_to(headers, new_tip)
            .map_err(|e| PeerError::Failed(format!("{}: {e}", self.name)))
    }
}

impl TcpScanPeer {
    /// A `PeerError::Dead` naming the dead session and, when the worker
    /// reported one, its last error text (the real reason).
    fn dead_error(&self) -> PeerError {
        let detail = match &self.last_error {
            Some(r) => format!(", last error: {r}"),
            None => String::new(),
        };
        PeerError::Dead(format!("{}: peer disconnected{detail}", self.name))
    }

    /// Encode a `getdata` for these invs and queue it for the worker.
    fn send_getdata(&mut self, invs: &[Inv]) -> Result<(), PeerError> {
        let mut enc = Encoder::new();
        Payload::GetData(invs.to_vec())
            .encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{}: getdata encode: {e}", self.name)))?;
        self.send_frame("getdata", enc.finish())
    }

    /// Queue one outbound frame on the worker command channel.
    ///
    /// The death reason is never empty: when the send fails, a pending
    /// [`Inbound::Error`] is drained from `inbound` into `last_error`
    /// (the worker's report sits there behind unread messages), falling
    /// back to the send error's own text. Only `Closed` means the
    /// worker has gone; a full queue is retried for `SEND_FULL_TIMEOUT`
    /// and then dies with the reason `send queue full`.
    fn send_frame(&mut self, command: &str, payload: Vec<u8>) -> Result<(), PeerError> {
        let Some(frame) = build_frame(self.magic, command, payload) else {
            return Err(PeerError::Failed(format!(
                "{}: unknown command `{command}`",
                self.name
            )));
        };
        let Some(out) = self.out.as_ref() else {
            // No command channel left: the worker is gone (reaped).
            self.dead = true;
            self.drain_last_error("worker gone: no command channel");
            return Err(self.dead_error());
        };
        match try_send_with_retry(out, frame, SEND_FULL_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(TrySendError::Closed(_)) => {
                // Only Closed means the worker has gone: its sender was
                // dropped, so a reported reason may still be queued in
                // `inbound` behind unread messages — drain it before
                // building the error.
                self.dead = true;
                self.drain_last_error("worker gone: send channel closed");
                Err(self.dead_error())
            }
            Err(TrySendError::Full(_)) => {
                // The queue stayed full for the whole retry window: the
                // worker is alive but too slow to keep up with the scan.
                self.dead = true;
                self.drain_last_error("send queue full");
                Err(self.dead_error())
            }
        }
    }

    /// Pull a pending [`Inbound::Error`] out of `inbound` into
    /// `last_error` so a failure reason is never empty. The worker's
    /// error report sits behind unread messages; if no error is queued,
    /// `fallback` (the send error's text) names the reason instead. An
    /// already-known reason is kept as-is.
    fn drain_last_error(&mut self, fallback: &str) {
        if self.last_error.is_some() {
            return;
        }
        loop {
            match self.inbound.try_recv() {
                Ok(Inbound::Error(reason)) => {
                    self.last_error = Some(reason);
                    return;
                }
                Ok(_) => {}      // skip messages queued ahead of the error
                Err(_) => break, // empty or disconnected
            }
        }
        self.last_error = Some(fallback.to_string());
    }
}

/// Fetch the full header chain (genesis through tip) from one node over a
/// single P2P session: `getdata` the genesis block (first 80 bytes = its
/// header), then `getheaders` in 2,000-header pages until the node goes
/// quiet (PLAN §5.4 fetch shape; see `crate::sync::fetch`).
///
/// `proxy` routes the connection (`Proxy::None` direct; a SOCKS5 failure
/// is a `PeerError`, never a direct fallback — P4F-12 decision 2).
pub fn fetch_headers(
    magic: [u8; 4],
    endpoint: Endpoint,
    genesis: Hash256,
    proxy: Proxy,
) -> Result<Vec<BlockHeader>, PeerError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| PeerError::Failed(format!("tokio runtime: {e}")))?;
    runtime.block_on(fetch_headers_async(magic, endpoint, genesis, proxy))
}

async fn fetch_headers_async(
    magic: [u8; 4],
    endpoint: Endpoint,
    genesis: Hash256,
    proxy: Proxy,
) -> Result<Vec<BlockHeader>, PeerError> {
    let name = format!("{endpoint}");
    let t = match tokio::time::timeout(CONNECT_TIMEOUT, connect(&endpoint, proxy, CONNECT_TIMEOUT))
        .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(PeerError::Failed(format!("{name}: connect: {e}"))),
        Err(_) => return Err(PeerError::Failed(format!("{name}: connect timeout"))),
    };
    let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
    let _info = hs
        .start(READ_TIMEOUT)
        .await
        .map_err(|e| PeerError::Failed(format!("{name}: handshake: {e}")))?;
    let mut t = hs.into_inner();

    // Page 0: the genesis block itself (a full `block` reply; the first
    // 80 bytes decode as its header).
    let genesis_header = fetch_genesis_header(&mut t, magic, &name, genesis).await?;
    let mut headers = vec![genesis_header];

    // Pages 1..N: getheaders with the single-cursor locator (PLAN §4.6),
    // stopping when the node has nothing further.
    let mut cursor = headers[0].hash();
    loop {
        let req = GetHeaders {
            start_height: (headers.len() - 1) as u32,
            block_locator: vec![cursor],
            hash_stop: Hash256::ZERO,
        };
        let mut enc = Encoder::new();
        req.encode(&mut enc)
            .map_err(|e| PeerError::Failed(format!("{name}: getheaders encode: {e}")))?;
        let Some(frame) = build_frame(magic, "getheaders", enc.finish()) else {
            return Err(PeerError::Failed(format!("{name}: unknown command")));
        };
        t.write_frame(&frame)
            .await
            .map_err(|e| PeerError::Failed(format!("{name}: getheaders write: {e}")))?;

        let mut got = Vec::new();
        let mut page_done = false;
        while !page_done {
            let raw = tokio::time::timeout(READ_TIMEOUT, t.read_frame())
                .await
                .map_err(|_| PeerError::Failed(format!("{name}: getheaders read timeout")))?
                .map_err(|e| PeerError::Failed(format!("{name}: getheaders read: {e}")))?;
            let frame = Frame::decode(&raw)
                .map_err(|e| PeerError::Failed(format!("{name}: frame: {e}")))?;
            let payload = Payload::decode(&frame.command, &frame.payload)
                .map_err(|e| PeerError::Failed(format!("{name}: payload: {e}")))?;
            match payload {
                // A headers page: Core caps a reply at 2,000, so a full
                // page may have a follow-up; a short one is the tip.
                Payload::Headers(hs) => {
                    got.extend(hs);
                    page_done = true;
                }
                Payload::Ping(nonce) => {
                    let mut enc = Encoder::new();
                    if Payload::Pong(nonce).encode(&mut enc).is_ok()
                        && let Some(frame) = build_frame(magic, "pong", enc.finish())
                    {
                        t.write_frame(&frame)
                            .await
                            .map_err(|e| PeerError::Failed(format!("{name}: pong write: {e}")))?;
                    }
                }
                Payload::Reject(_) => {
                    return Err(PeerError::Failed(format!(
                        "{name}: peer rejected getheaders"
                    )));
                }
                _ => {}
            }
        }
        let Some(last) = got.last() else {
            break; // empty page: tip reached
        };
        cursor = last.hash();
        headers.extend(got);
    }
    Ok(headers)
}

/// `getdata` the genesis block and parse its first 80 bytes as a header.
async fn fetch_genesis_header(
    t: &mut Transport,
    magic: [u8; 4],
    name: &str,
    genesis: Hash256,
) -> Result<BlockHeader, PeerError> {
    let invs = vec![Inv {
        inv_type: InvType::Block,
        hash: genesis,
    }];
    let mut enc = Encoder::new();
    Payload::GetData(invs)
        .encode(&mut enc)
        .map_err(|e| PeerError::Failed(format!("{name}: getdata encode: {e}")))?;
    let Some(frame) = build_frame(magic, "getdata", enc.finish()) else {
        return Err(PeerError::Failed(format!("{name}: unknown command")));
    };
    t.write_frame(&frame)
        .await
        .map_err(|e| PeerError::Failed(format!("{name}: getdata write: {e}")))?;

    loop {
        let raw = tokio::time::timeout(READ_TIMEOUT, t.read_frame())
            .await
            .map_err(|_| PeerError::Failed(format!("{name}: genesis read timeout")))?
            .map_err(|e| PeerError::Failed(format!("{name}: genesis read: {e}")))?;
        let frame =
            Frame::decode(&raw).map_err(|e| PeerError::Failed(format!("{name}: frame: {e}")))?;
        if frame.command.as_str() == "block" {
            // A full block reply: the first 80 bytes are the header.
            if frame.payload.len() < 80 {
                return Err(PeerError::Failed(format!(
                    "{name}: genesis block reply too short ({} bytes)",
                    frame.payload.len()
                )));
            }
            let mut dec = Decoder::new(&frame.payload);
            return BlockHeader::decode(&mut dec)
                .map_err(|e| PeerError::Failed(format!("{name}: genesis header: {e}")));
        }
        if frame.command.as_str() == "reject" {
            return Err(PeerError::Failed(format!(
                "{name}: peer rejected genesis getdata"
            )));
        }
        // pong / inv / anything else: keep reading.
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rl_p2p::peer::handshake::PROTOCOL_VERSION;
    use rl_primitives::network::Params;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::mpsc;

    fn test_peer(rx: InboxRx) -> TcpScanPeer {
        TcpScanPeer {
            name: "127.0.0.1:1".to_string(),
            magic: [0u8; 4],
            index: HeightIndex::empty(),
            out: None,
            inbound: rx,
            worker: None,
            dead: false,
            last_error: None,
            inbox_stop: None,
        }
    }

    /// A pending `Inbound::Error` queued BEHIND unread messages becomes
    /// the death reason (the send error must never be reasonless); with
    /// nothing queued the fallback names it; an already-known reason is
    /// kept.
    #[test]
    fn drain_last_error_pulls_queued_error() {
        let (tx, rx) = peer_inbox(InboxBound::SCAN);
        let mut peer = test_peer(rx);
        assert!(
            tx.send_msg(ScanMessage::NotFound(Hash256::ZERO), 61)
                .is_ok()
        );
        tx.send_control(Inbound::Error("payload: trailing byte(s)".to_string()));
        peer.drain_last_error("worker gone: send channel closed");
        assert_eq!(
            peer.last_error.as_deref(),
            Some("payload: trailing byte(s)")
        );

        // Nothing queued: the send error's text is the reason.
        let (_tx, rx) = peer_inbox(InboxBound::SCAN);
        let mut peer = test_peer(rx);
        peer.drain_last_error("send queue full");
        assert_eq!(peer.last_error.as_deref(), Some("send queue full"));

        // An existing reason is never overwritten by the fallback.
        let (tx, rx) = peer_inbox(InboxBound::SCAN);
        let mut peer = test_peer(rx);
        peer.last_error = Some("real reason".to_string());
        tx.send_control(Inbound::Error("stale".to_string()));
        peer.drain_last_error("fallback again");
        assert_eq!(peer.last_error.as_deref(), Some("real reason"));
    }

    /// `try_send_with_retry`: a live receiver takes the frame; a closed
    /// channel comes back as `Closed` immediately (no retry window); a
    /// full channel with a live receiver exhausts the window and comes
    /// back as `Full` (the worker is busy, not gone).
    #[test]
    fn send_retry_full_vs_closed() {
        let frame = Frame::new([0u8; 4], Command::new("getdata").unwrap(), vec![]).unwrap();

        // Live (drained) receiver: accepted at once.
        let (out, mut rx) = tokio::sync::mpsc::channel::<OutCmd>(1);
        assert!(matches!(
            try_send_with_retry(&out, frame.clone(), SEND_FULL_TIMEOUT),
            Ok(())
        ));
        assert!(rx.try_recv().is_ok());

        // Closed channel: `Closed` straight away, no window burned. P6-V42
        // (finding 070 item 6): the window is 20 s, so a retry on a closed
        // channel burns all of it; the bound is half the window, not a
        // load-sensitive 500 ms. The time is printed.
        let (out, rx) = tokio::sync::mpsc::channel::<OutCmd>(1);
        drop(rx);
        let window = Duration::from_secs(20);
        let t0 = std::time::Instant::now();
        let err = match try_send_with_retry(&out, frame.clone(), window) {
            Ok(()) => panic!("expected a closed-channel error"),
            Err(e) => e,
        };
        let took = t0.elapsed();
        eprintln!("closed-channel send came back in {took:?}");
        assert!(
            took < window / 2,
            "a closed channel must not burn the retry window (took {took:?})"
        );
        assert!(matches!(err, TrySendError::Closed(_)));

        // Full channel, live receiver: retries until the (short) window
        // expires, then hands the frame back as `Full`.
        let (out, _rx) = tokio::sync::mpsc::channel::<OutCmd>(1);
        out.try_send(OutCmd::Close).unwrap();
        let t0 = std::time::Instant::now();
        let err = match try_send_with_retry(&out, frame, Duration::from_millis(30)) {
            Ok(()) => panic!("expected a full-channel error"),
            Err(e) => e,
        };
        assert!(matches!(err, TrySendError::Full(_)));
        assert!(t0.elapsed() >= Duration::from_millis(30));
    }

    /// A peer `version` frame advertising NODE_BLOOM, so the fake peer
    /// passes `connect_with`'s service check and the session starts.
    /// The payload is hand-built in Core's wire order with 26-byte
    /// addresses (services u64 + CService), exactly like the
    /// `version_payload` helper in `rl-p2p`'s handshake tests — the
    /// struct-level `Version` encoder would add each `Address`'s
    /// 4-byte timestamp, which Core's `version` message does not carry.
    pub(crate) fn silent_peer_version_bytes(magic: [u8; 4]) -> Vec<u8> {
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        p.extend_from_slice(&NODE_BLOOM.to_le_bytes());
        p.extend_from_slice(&1_700_000_000i64.to_le_bytes());
        for _ in 0..2 {
            // addrMe then addrFrom, each 26 bytes
            p.extend_from_slice(&1u64.to_le_bytes());
            p.extend_from_slice(&[0u8; 16]);
            p.extend_from_slice(&10226u16.to_be_bytes());
        }
        p.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        let sub = b"raptor-lite:test/";
        p.push(sub.len() as u8);
        p.extend_from_slice(sub);
        p.extend_from_slice(&0i32.to_le_bytes());
        p.push(0);
        p.extend_from_slice(&[0u8; 32]);
        p.push(0);
        Frame::new(magic, Command::new(names::VERSION).unwrap(), p)
            .unwrap()
            .encode()
    }

    /// Read one complete wire frame (24-byte header + payload) from a
    /// blocking stream and return its payload — the fake peer uses it to
    /// consume our `version` and `verack`.
    fn read_frame_blocking(stream: &mut std::net::TcpStream, what: &str) -> Vec<u8> {
        let mut header = [0u8; 24];
        stream
            .read_exact(&mut header)
            .unwrap_or_else(|e| panic!("read {what}: {e}"));
        let len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len];
        stream
            .read_exact(&mut payload)
            .unwrap_or_else(|e| panic!("read {what} payload: {e}"));
        payload
    }

    /// A fake peer that finishes the handshake and then goes silent
    /// must be dropped with a `read timeout` once the silence gap
    /// passes the (settable) read timeout — even while the session loop
    /// keeps waking on outbound traffic: the pre-fix code rebuilt
    /// `timeout(READ_TIMEOUT, …)` on every pass, so the 10 s ping tick
    /// won first and the countdown reset forever.
    #[test]
    fn silent_peer_is_dropped_on_read_timeout() {
        let magic = Params::REGTEST.magic;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // The fake peer: consume our version, reply with its own
        // (NODE_BLOOM), consume our verack, then hold the socket open
        // and send nothing.
        let peer_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_frame_blocking(&mut stream, "our version");
            stream.write_all(&silent_peer_version_bytes(magic)).unwrap();
            let _ = read_frame_blocking(&mut stream, "our verack");
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut one = [0u8; 1];
            loop {
                match stream.read(&mut one) {
                    Ok(0) => break, // worker dropped the connection
                    Ok(_) => {}     // never expected — we are silent
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(e) => panic!("fake peer read: {e}"),
                }
            }
        });
        // The listener moved into the peer thread with the accept.

        let mut headers = crate::scan::MemoryHeaders::new();
        headers.push(BlockHeader {
            version: 3,
            prev_block: Hash256::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1,
            bits: 0x1d00_ffff,
            nonce: 0,
        });

        let ep = Endpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let index = HeightIndex::build(&headers, 0).expect("index from the one stored header");
        let mut peer =
            TcpScanPeer::connect_with(magic, ep, index, Duration::from_secs(2), Proxy::None)
                .expect("handshake with the silent peer");

        let t0 = Instant::now();
        let mut last_kick = t0;
        loop {
            while peer.next_message().is_some() {}
            if peer.failure_reason().as_deref() == Some("read timeout") {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "silent peer not dropped within 15 s"
            );
            // Keep waking the session loop during the silence, the way
            // scan traffic would: a per-pass-rebuilt timeout used to
            // reset on every wake and never fire. A send error means
            // the session already died — the next check handles it.
            if last_kick.elapsed() >= Duration::from_millis(300) {
                let _ = peer.request_txs(&[Hash256::ZERO]);
                last_kick = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(peer);
        peer_thread.join().unwrap();
    }

    /// Finding 030: every peer of a session holds a CLONE of one index
    /// allocation — build once over the range, clone per peer, one copy
    /// of the hashes. Extending through any clone grows the shared data
    /// (idempotent when several peers race to the same tip), a height
    /// outside the built range misses, and `build` keeps the old
    /// connect-time validations (no headers / start above tip).
    #[test]
    fn height_index_is_one_shared_allocation() {
        let mut headers = crate::scan::MemoryHeaders::new();
        for _ in 0..3 {
            headers.push(BlockHeader {
                version: 3,
                prev_block: Hash256::ZERO,
                merkle_root: Hash256::ZERO,
                time: 1,
                bits: 0x1d00_ffff,
                nonce: 0,
            });
        }
        let index = HeightIndex::build(&headers, 0).expect("builds over the stored range");
        assert_eq!(index.base(), 0);
        assert_eq!(index.tip(), Some(2));
        assert_eq!(index.hash_at(1), Some(headers.header_at(1).unwrap().hash()));
        assert_eq!(index.hash_at(3), None); // outside the built range

        // Four peers of one session: four clones, ONE allocation.
        let peers: Vec<HeightIndex> = (0..4).map(|_| index.clone()).collect();
        for p in &peers {
            assert!(Arc::ptr_eq(&p.inner, &index.inner));
        }

        // Extending through one clone is visible through all of them,
        // and a second extension to the same tip is a no-op.
        headers.push(BlockHeader {
            version: 3,
            prev_block: Hash256::ZERO,
            merkle_root: Hash256::ZERO,
            time: 2,
            bits: 0x1d00_ffff,
            nonce: 0,
        });
        peers[0]
            .extend_to(&headers, 3)
            .expect("extends to the new tip");
        assert_eq!(peers[3].tip(), Some(3));
        assert_eq!(
            peers[3].hash_at(3),
            Some(headers.header_at(3).unwrap().hash())
        );
        peers[1]
            .extend_to(&headers, 3)
            .expect("extending to an already-reached tip is a no-op");
        assert_eq!(peers[2].tip(), Some(3));

        // The connect-time validations moved to the build.
        assert!(matches!(
            HeightIndex::build(&headers, 4),
            Err(PeerError::Failed(_))
        ));
        let empty = crate::scan::MemoryHeaders::new();
        assert!(matches!(
            HeightIndex::build(&empty, 0),
            Err(PeerError::Failed(_))
        ));
    }

    /// P4F-12 (decision 2) fail closed: a scan peer dialed through a
    /// SOCKS5 proxy that REFUSES the tunnel must fail — even though the
    /// target peer sits on a directly reachable loopback address. The
    /// peer's accept counter proves the direct fallback never happened:
    /// a pre-fix `connect(.., Proxy::None)`-behaviour (or a proxy-failure
    /// fallback) would show ≥1 accepted connection.
    #[test]
    fn proxied_connect_refused_tunnel_never_falls_back_to_direct() {
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicU32, Ordering};

        let magic = Params::REGTEST.magic;

        // The target peer: a plain listener counting every accepted
        // connection (any direct fallback would accept here).
        let peer_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_port = peer_listener.local_addr().unwrap().port();
        let peer_seen = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&peer_seen);
        let peer_thread = std::thread::spawn(move || {
            let _ = peer_listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match peer_listener.accept() {
                    Ok((s, _)) => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        drop(s);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => break,
                }
            }
        });

        // The SOCKS5 stub: no-auth greeting, one CONNECT, refused tunnel
        // (reply code 1 — general SOCKS server failure).
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr: SocketAddr = proxy_listener.local_addr().unwrap();
        let proxy_thread = std::thread::spawn(move || {
            let (mut s, _) = proxy_listener.accept().unwrap();
            let mut g = [0u8; 3];
            s.read_exact(&mut g).unwrap();
            assert_eq!(g, [5, 1, 0], "SOCKS5 greeting");
            s.write_all(&[5, 0]).unwrap();
            let mut head = [0u8; 4];
            s.read_exact(&mut head).unwrap();
            assert_eq!((head[0], head[1]), (5, 1), "CONNECT request");
            match head[3] {
                1 => {
                    let mut rest = [0u8; 6];
                    s.read_exact(&mut rest).unwrap();
                }
                3 => {
                    let mut lb = [0u8; 1];
                    s.read_exact(&mut lb).unwrap();
                    let len = lb[0] as usize;
                    let mut buf = vec![0u8; len + 2];
                    s.read_exact(&mut buf).unwrap();
                }
                other => panic!("unexpected atyp {other}"),
            }
            s.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        });

        let mut headers = crate::scan::MemoryHeaders::new();
        headers.push(BlockHeader {
            version: 3,
            prev_block: Hash256::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1,
            bits: 0x1d00_ffff,
            nonce: 0,
        });
        let index = HeightIndex::build(&headers, 0).expect("index from the one stored header");
        let ep = Endpoint {
            host: "127.0.0.1".into(),
            port: peer_port,
        };

        // Refused tunnel: a peer error from the connect phase (the
        // handshake was never started — no services check, no NODE_BLOOM).
        let err =
            TcpScanPeer::connect_proxied(magic, ep, index, Proxy::Socks5(proxy_addr)).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("connect"),
            "expected a connect-phase error, got: {msg}"
        );

        // The proxy saw the CONNECT ...
        proxy_thread.join().unwrap();
        // ... and the directly reachable peer never did.
        peer_thread.join().unwrap();
        assert_eq!(
            peer_seen.load(Ordering::SeqCst),
            0,
            "a direct fallback reached the peer"
        );
    }

    /// Finding 013 item 4: the session's shared inbox is BOUNDED. When the
    /// cap is reached a peer's worker BLOCKS on send — it stops reading its
    /// socket and TCP applies back-pressure — instead of letting one fast
    /// peer pile unbounded messages onto the scanner thread. Draining one
    /// frees space; the blocked send completes.
    #[test]
    fn bounded_inbox_backpressure_blocks_when_full() {
        let inbox = Arc::new(BoundedInbox::new(2));
        inbox.send((0, ScanMessage::Inv(Vec::new())));
        inbox.send((1, ScanMessage::Inv(Vec::new())));
        assert_eq!(inbox.len(), 2, "at the cap");

        // A third send (the worker's side) parks until space frees up.
        let sender = {
            let inbox = Arc::clone(&inbox);
            std::thread::spawn(move || inbox.send((2, ScanMessage::Inv(Vec::new()))))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            inbox.len(),
            2,
            "a full inbox must not grow past its cap while the send is parked"
        );

        let popped = inbox
            .recv_timeout(Duration::from_secs(1))
            .expect("one was queued");
        assert_eq!(popped.0, 0, "FIFO: the oldest tagged message drains first");
        sender
            .join()
            .expect("the parked send completes once space is freed");
        assert_eq!(inbox.len(), 2, "back at the cap, never above it");
        assert_eq!(inbox.recv_timeout(Duration::from_millis(50)).unwrap().0, 1);
        assert_eq!(inbox.recv_timeout(Duration::from_millis(50)).unwrap().0, 2);
        assert!(inbox.is_empty());
    }

    /// Finding 013 item 2, the wait half: `recv_timeout` BLOCKS until a
    /// message arrives (returning it as soon as it does) or until the
    /// deadline — an empty wait consumes the full beat (the quiet branch's
    /// 10 ms), so no thread spins a core polling for peer data.
    #[test]
    fn bounded_inbox_recv_timeout_wakes_on_send() {
        let inbox = Arc::new(BoundedInbox::new(4));
        let t0 = Instant::now();
        assert!(
            inbox.recv_timeout(Duration::from_millis(20)).is_none(),
            "an empty inbox times out"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(15),
            "the wait must block the full beat, not spin (took {:?})",
            t0.elapsed()
        );

        let waiter = {
            let inbox = Arc::clone(&inbox);
            std::thread::spawn(move || inbox.recv_timeout(Duration::from_secs(1)))
        };
        std::thread::sleep(Duration::from_millis(20)); // let the waiter reach the block
        let t1 = Instant::now();
        inbox.send((3, ScanMessage::Inv(Vec::new())));
        let got = waiter.join().expect("the waiter returned");
        assert_eq!(got.expect("the arrival wakes the wait").0, 3);
        assert!(
            t1.elapsed() < Duration::from_millis(900),
            "the wake lands on the send, not the one-second deadline ({:?})",
            t1.elapsed()
        );
    }

    /// P6-F013 review fix: a sender parked on a full inbox gives up once
    /// its stop flag is set and the senders are woken. The peer's drop
    /// does exactly that before it joins the worker.
    #[test]
    fn stopped_sender_gives_up_on_a_full_inbox() {
        let inbox = Arc::new(BoundedInbox::new(1));
        inbox.send((0, ScanMessage::Inv(Vec::new())));
        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel();
        let parked = {
            let inbox = Arc::clone(&inbox);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let sent = inbox.send_unless((1, ScanMessage::Inv(Vec::new())), &stop);
                let _ = done_tx.send(sent);
            })
        };
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "the sender parks while the inbox is full"
        );
        stop.store(true, Ordering::Release);
        inbox.wake_senders();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(false),
            "woken, it gives up without queueing"
        );
        parked.join().expect("the sender returned");
        assert_eq!(inbox.len(), 1, "only the first message is queued");
        assert!(
            !inbox.send_unless((1, ScanMessage::Inv(Vec::new())), &stop),
            "a stopped sender never queues"
        );
    }

    /// P6-F013 review fix, end to end: a fake peer floods `inv` frames
    /// into a session inbox that holds ONE message and that nobody
    /// drains, so the worker parks on the full inbox. Dropping the peer
    /// must still return. Before the fix the drop joined a worker that
    /// never woke: a session's scanner stops draining when the session
    /// ends, and a flooding peer can fill the inbox between rounds.
    #[test]
    fn drop_returns_while_the_worker_is_parked_on_a_full_inbox() {
        let magic = Params::REGTEST.magic;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_frame_blocking(&mut stream, "our version");
            stream.write_all(&silent_peer_version_bytes(magic)).unwrap();
            let _ = read_frame_blocking(&mut stream, "our verack");
            // An empty `inv` (count 0) is a valid frame that the worker
            // routes into the shared inbox.
            let inv = Frame::new(magic, Command::new(names::INV).unwrap(), vec![0u8])
                .unwrap()
                .encode();
            for _ in 0..16 {
                if stream.write_all(&inv).is_err() {
                    return;
                }
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut buf = [0u8; 256];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break, // the worker closed (or 20 s passed)
                    Ok(_) => {}
                }
            }
        });

        let mut headers = crate::scan::MemoryHeaders::new();
        headers.push(BlockHeader {
            version: 3,
            prev_block: Hash256::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1,
            bits: 0x1d00_ffff,
            nonce: 0,
        });
        let ep = Endpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let index = HeightIndex::build(&headers, 0).expect("index from the one stored header");
        let inbox = Arc::new(BoundedInbox::new(1));
        let peer = TcpScanPeer::connect_with_inbound(
            magic,
            ep,
            index,
            Duration::from_secs(30),
            Proxy::None,
            Arc::clone(&inbox),
            0,
        )
        .expect("handshake with the flooding peer");

        let t0 = Instant::now();
        while inbox.is_empty() {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "no inv reached the inbox"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // The next inv parks the worker on the full inbox.
        std::thread::sleep(Duration::from_millis(300));

        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(peer);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "dropping the peer hung on the full inbox"
        );
        assert_eq!(inbox.len(), 1, "nothing was queued past the bound");
        peer_thread
            .join()
            .expect("the fake peer exits once the worker closes");
    }
}
