//! The unsolicited-traffic rule of a long-lived peer session (P6-V40c,
//! finding 043b; PLAN §5.3).
//!
//! A session counts the frames, and their wire bytes, of the commands the
//! wallet did NOT ask for, in fixed one-second windows, and ends the session
//! once one window holds more than [`UNSOLICITED_FRAMES_PER_SEC`] frames or
//! [`UNSOLICITED_BYTES_PER_SEC`] bytes. Before, a peer could stream tiny
//! frames of commands the worker skips (unknown commands, `addr`, stray
//! `pong`s …) as fast as the socket allowed: nothing slowed it down.
//!
//! Replies to the session's own requests are never counted. [`ReplyLedger`]
//! records what the session sent and admits only the matching answers:
//! - a `getdata` admits the reply commands of the inv types it asked for
//!   (`merkleblock` + `tx` + `islock` for a filtered block, `tx` for a tx,
//!   `block`, `islock`/`isdlock`, `clsig`), plus `notfound`. Core pushes
//!   the `islock` of every matched tx right after a filtered block's txs
//!   (`net_processing.cpp`, the `MSG_FILTERED_BLOCK` branch);
//! - a `getheaders` admits `headers`, so a sync's header burst is never
//!   counted;
//! - a `mempool` admits Core's reply pages: full [`MAX_INV_ENTRIES`] `inv`
//!   pages, closed by the first short page (at most [`MEMPOOL_REPLY_PAGES`]);
//! - each `ping` admits one `pong`; `getsporks` admits `spork`; `getmnlistd`
//!   admits `mnlistdiff`.
//!
//! # How N and M were chosen
//!
//! What an honest Core peer (458a069) sends that the wallet did not ask
//! for, between rounds: tx `inv`s trickled to an inbound peer on a Poisson
//! timer averaging `INVENTORY_BROADCAST_INTERVAL` = 5 s, one block `inv`
//! per block (`MAX_BLOCKS_TO_ANNOUNCE`), filtered lock and `clsig` `inv`s
//! batched per send pass (~10 passes a second at most), an `addr` every
//! `AVG_ADDRESS_BROADCAST_INTERVAL` = 30 s (at most `MAX_ADDR_TO_SEND` =
//! 1,000 entries, ~30 KB: its largest unsolicited frame), a `ping` every
//! `PING_INTERVAL` = 2 min, and once, right after the handshake, a handful
//! of one-shot frames (`sendcmpct`, `senddsq`, `getheaders`, …). Its worst
//! second is about ten frames and one `addr`.
//!
//! - N = [`UNSOLICITED_FRAMES_PER_SEC`] = 100: ten times that worst second.
//!   A flood of 24-byte empty frames trips it inside the first second, so a
//!   hostile peer gets at most 100 skipped frames a second out of a worker.
//! - M = [`UNSOLICITED_BYTES_PER_SEC`] = 1 MiB: about 30 times the largest
//!   honest unsolicited frame; one hostile 4 MiB unsolicited frame trips it
//!   at once.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::cmd::names;

/// N: the most unsolicited frames a peer may send in one window.
pub const UNSOLICITED_FRAMES_PER_SEC: u32 = 100;
/// M: the most unsolicited wire bytes (24-byte header + payload) a peer may
/// send in one window.
pub const UNSOLICITED_BYTES_PER_SEC: u64 = 1 << 20;
/// The window the rule counts in.
pub const RATE_WINDOW: Duration = Duration::from_secs(1);
/// Core's `MAX_INV_SZ`: a full `inv` page. Core sends its `mempool` reply
/// as full pages followed by one short page.
pub const MAX_INV_ENTRIES: u64 = 50_000;
/// The most `inv` pages one `mempool` request admits (400,000 entries, far
/// above any filtered mempool reply); later pages count as unsolicited.
pub const MEMPOOL_REPLY_PAGES: u32 = 8;
/// The most outstanding pings a ledger remembers (the worker pings every
/// 10 s; a peer that never answers is timed out long before this fills).
const MAX_PONGS_OWED: u32 = 64;

/// The limits of the rule: N frames and M bytes per [`RATE_WINDOW`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    /// N: unsolicited frames per window.
    pub frames: u32,
    /// M: unsolicited wire bytes per window.
    pub bytes: u64,
}

impl RateLimit {
    /// The production limits ([`UNSOLICITED_FRAMES_PER_SEC`],
    /// [`UNSOLICITED_BYTES_PER_SEC`]).
    pub const DEFAULT: Self = Self {
        frames: UNSOLICITED_FRAMES_PER_SEC,
        bytes: UNSOLICITED_BYTES_PER_SEC,
    };
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A test clock: starts at its creation instant and moves only when
/// [`ManualClock::advance`] is called, so a rate test never reads the wall
/// clock.
#[derive(Debug)]
pub struct ManualClock {
    base: Instant,
    offset_nanos: AtomicU64,
}

impl ManualClock {
    /// A clock frozen at "now" until advanced.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset_nanos: AtomicU64::new(0),
        })
    }

    /// Move the clock forward by `by`.
    pub fn advance(&self, by: Duration) {
        let nanos = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        let _ = self
            .offset_nanos
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_add(nanos))
            });
    }

    /// The clock's current instant.
    #[must_use]
    pub fn now(&self) -> Instant {
        let offset = Duration::from_nanos(self.offset_nanos.load(Ordering::SeqCst));
        self.base.checked_add(offset).unwrap_or(self.base)
    }
}

/// The clock the rule reads: the system clock in production, a
/// [`ManualClock`] in tests.
#[derive(Debug, Clone, Default)]
pub enum Clock {
    /// `Instant::now()`.
    #[default]
    System,
    /// A test clock that moves only when advanced.
    Manual(Arc<ManualClock>),
}

impl Clock {
    /// The current instant.
    #[must_use]
    pub fn now(&self) -> Instant {
        match self {
            Self::System => Instant::now(),
            Self::Manual(c) => c.now(),
        }
    }
}

/// A peer went over the rate: the counts of the window that tripped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateExceeded {
    /// Unsolicited frames counted in the window.
    pub frames: u32,
    /// Unsolicited wire bytes counted in the window.
    pub bytes: u64,
    /// The limits it went over.
    pub limit: RateLimit,
}

impl fmt::Display for RateExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsolicited traffic over the rate: {} frames / {} bytes within 1 s \
             (limit {} frames / {} bytes per second)",
            self.frames, self.bytes, self.limit.frames, self.limit.bytes
        )
    }
}

impl std::error::Error for RateExceeded {}

/// The fixed-window counter behind the rule. A window opens at the first
/// counted frame after the previous one expired and lasts [`RATE_WINDOW`].
#[derive(Debug, Clone)]
pub struct UnsolicitedRate {
    limit: RateLimit,
    window_start: Option<Instant>,
    frames: u32,
    bytes: u64,
}

impl UnsolicitedRate {
    /// A counter with these limits and an empty window.
    #[must_use]
    pub fn new(limit: RateLimit) -> Self {
        Self {
            limit,
            window_start: None,
            frames: 0,
            bytes: 0,
        }
    }

    /// Count one unsolicited frame of `wire_bytes` arriving at `now`.
    /// `Err` once the current window holds more than N frames or M bytes.
    pub fn record(&mut self, now: Instant, wire_bytes: usize) -> Result<(), RateExceeded> {
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) < RATE_WINDOW => {}
            _ => {
                self.window_start = Some(now);
                self.frames = 0;
                self.bytes = 0;
            }
        }
        self.frames = self.frames.saturating_add(1);
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(wire_bytes).unwrap_or(u64::MAX));
        if self.frames > self.limit.frames || self.bytes > self.limit.bytes {
            return Err(RateExceeded {
                frames: self.frames,
                bytes: self.bytes,
                limit: self.limit,
            });
        }
        Ok(())
    }
}

/// What the session asked for, so the answers are not counted (see the
/// module docs for the pairs).
#[derive(Debug, Clone, Default)]
pub struct ReplyLedger {
    /// A `getdata` asked for a tx or a filtered block: `tx` answers it.
    tx: bool,
    /// A `getdata` asked for a filtered block: `merkleblock` answers it.
    merkleblock: bool,
    /// A `getdata` asked for a full block.
    block: bool,
    /// A `getdata` asked for a lock or a filtered block (`islock` /
    /// `isdlock` answer it: Core follows a filtered block's matched txs
    /// with their locks).
    lock: bool,
    /// A `getdata` asked for a ChainLock.
    clsig: bool,
    /// Any `getdata`: `notfound` answers it.
    notfound: bool,
    /// A `getheaders` was sent: `headers` pages answer it.
    headers: bool,
    /// A `getsporks` was sent.
    spork: bool,
    /// A `getmnlistd` was sent.
    mnlistdiff: bool,
    /// Pings sent and not yet answered.
    pongs_owed: u32,
    /// `inv` pages still admitted as the reply to our last `mempool`.
    mempool_pages: u32,
}

impl ReplyLedger {
    /// Record one frame the session SENT (its command and payload).
    pub fn on_sent(&mut self, command: &str, payload: &[u8]) {
        match command {
            names::GETDATA => {
                self.notfound = true;
                for inv_type in getdata_types(payload) {
                    match inv_type {
                        1 => self.tx = true,
                        2 => self.block = true,
                        3 => {
                            self.merkleblock = true;
                            self.tx = true;
                            self.lock = true;
                        }
                        29 => self.clsig = true,
                        30 | 31 => self.lock = true,
                        _ => {}
                    }
                }
            }
            names::GETHEADERS => self.headers = true,
            names::GETSPORKS => self.spork = true,
            names::GETMNLISTD => self.mnlistdiff = true,
            names::MEMPOOL => self.mempool_pages = MEMPOOL_REPLY_PAGES,
            names::PING => self.pongs_owed = (self.pongs_owed + 1).min(MAX_PONGS_OWED),
            _ => {}
        }
    }

    /// Whether one RECEIVED frame answers a request of this session. A
    /// `pong` uses up one ping; an `inv` page uses up one mempool page (a
    /// short page closes the reply, as Core's last page does).
    pub fn is_reply(&mut self, command: &str, payload: &[u8]) -> bool {
        match command {
            names::MERKLEBLOCK => self.merkleblock,
            names::TX => self.tx,
            "block" => self.block,
            names::ISLOCK | names::ISDLOCK => self.lock,
            names::CLSIG => self.clsig,
            names::NOTFOUND => self.notfound,
            names::HEADERS => self.headers,
            names::SPORK => self.spork,
            names::MNLISTDIFF => self.mnlistdiff,
            names::PONG if self.pongs_owed > 0 => {
                self.pongs_owed -= 1;
                true
            }
            names::INV if self.mempool_pages > 0 => {
                let full = read_compact(payload).is_some_and(|(n, _)| n >= MAX_INV_ENTRIES);
                self.mempool_pages = if full { self.mempool_pages - 1 } else { 0 };
                true
            }
            _ => false,
        }
    }
}

/// The inv types of a `getdata` payload (count-prefixed 36-byte entries:
/// u32 LE type + 32-byte hash). A malformed payload yields what parsed.
fn getdata_types(payload: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let (count, start) = read_compact(payload).unwrap_or((0, payload.len()));
    payload
        .get(start..)
        .unwrap_or(&[])
        .chunks_exact(36)
        .take(usize::try_from(count).unwrap_or(usize::MAX))
        .filter_map(|e| {
            e.get(..4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_le_bytes)
        })
}

/// A Bitcoin compact-size prefix: `(value, bytes used)`.
fn read_compact(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let wide = |n: usize| -> Option<u64> {
        let bytes = b.get(1..=n)?;
        let mut v = [0u8; 8];
        v.get_mut(..n)?.copy_from_slice(bytes);
        Some(u64::from_le_bytes(v))
    };
    match first {
        0xfd => Some((wide(2)?, 3)),
        0xfe => Some((wide(4)?, 5)),
        0xff => Some((wide(8)?, 9)),
        n => Some((u64::from(n), 1)),
    }
}

/// The rule for one session: the [`ReplyLedger`] decides what is
/// unsolicited, the [`UnsolicitedRate`] counts it against the limits, on
/// the session's [`Clock`].
#[derive(Debug, Clone)]
pub struct UnsolicitedGuard {
    ledger: ReplyLedger,
    rate: UnsolicitedRate,
    clock: Clock,
}

impl UnsolicitedGuard {
    /// A guard with these limits on this clock.
    #[must_use]
    pub fn new(limit: RateLimit, clock: Clock) -> Self {
        Self {
            ledger: ReplyLedger::default(),
            rate: UnsolicitedRate::new(limit),
            clock,
        }
    }

    /// Record a frame the session sent.
    pub fn on_sent(&mut self, command: &str, payload: &[u8]) {
        self.ledger.on_sent(command, payload);
    }

    /// Account one received frame (`wire_bytes` = header + payload). A
    /// reply passes uncounted; anything else is counted, and `Err` means
    /// the peer went over the rate and the session must end.
    pub fn on_received(
        &mut self,
        command: &str,
        payload: &[u8],
        wire_bytes: usize,
    ) -> Result<(), RateExceeded> {
        if self.ledger.is_reply(command, payload) {
            return Ok(());
        }
        self.rate.record(self.clock.now(), wire_bytes)
    }
}
