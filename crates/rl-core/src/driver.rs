//! The live side `rl-cli` drives today, moved beside [`Core`] (P5-A0-1,
//! Fable 036) so `rl-cli` and `rl-gui` share one copy.
//!
//! [`Core::start`] opens the wallet and nothing else: it wires no
//! broadcaster and runs no sync, so a GUI built on `Core` alone never
//! syncs and cannot send. This module wires the broadcaster and the SPV
//! side and owns the two plain `std::thread`s that drive the live side
//! (PLAN §4.5/§4.7): the PLAN §5.2 startup sequence (a failed phase
//! retries with a per-phase backoff — 5 s doubling to a 2 min ceiling
//! with ±20 % jitter, P5-FX-017c — reporting the error and the next
//! retry in `SyncProgress`; the stop flag is read in slices of 100 ms
//! or less) and the steady-state pump (one round every 5 s while steady).
//!
//! `rl-spv`'s `LiveNet` blocks a private tokio runtime of its own, so
//! the `spv_*` calls run on plain threads, never inside a tokio context
//! (P3-B4-9 item 3). The async seams the driver needs
//! (`spv_catch_up_hidden`, [`Core::shutdown`]) run through a small
//! current-thread runtime of the driver's own via `block_on` — the same
//! shape as the CLI's one-runtime-per-process guard.
//!
//! Progress for callers comes from [`Core::subscribe()`] events (row
//! 492) and [`Core::snapshot()`]; this module never prints — warnings
//! go through `tracing`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_primitives::network::{Chain, Params};
use tokio::runtime::{Builder, Runtime};

use crate::api::{Core, CoreConfig, CoreError, Event, SyncPhase};
use crate::broadcast::P2pBroadcaster;
use crate::live::wire_live_side;
use crate::spv::{
    RecordingBroadcaster, SpvStartupResult, WatchElement, set_thread_generation,
    spv_catch_up_hidden, spv_mark_address_used, spv_note_tip_time, spv_publish_peers, spv_pump,
    spv_rebroadcast_if_due, spv_startup_done, spv_startup_with_stop, spv_tick,
};
use crate::{AddressStore, SqliteAddressStore, embedded_seeds, set_broadcaster, socks5_addr};

/// The peers at most handed to the broadcaster by each address-book tier
/// (PLAN §5.3 `peer_limit` 8; P4-T2 decision 2).
pub const PEER_LIMIT: usize = 8;

/// The join bound [`LiveDriver::stop`] gives the TWO thread joins as a
/// ONE total deadline (PLAN §4.5: the closing window stops the driver
/// and shuts `Core` down within 5 s — per-thread bounds could let a
/// hung pair pass 5 s in sum, P5-A0-R1 note b).
const JOIN_BOUND: Duration = Duration::from_secs(5);

/// The stop-check slice of every driver sleep (P5-FX-017c item 2):
/// the retry backoff sleep and the pump's `every` wait both check the
/// stop flag in slices of this length or less, so [`LiveDriver::stop`]'s
/// 5 s bound holds even mid-way through a 2-minute backoff wait.
const SLICE: Duration = Duration::from_millis(100);

/// The pump's wait-for-steady poll cadence (the CLI's 500 ms poll).
const PUMP_POLL: Duration = Duration::from_millis(500);

/// The base retry gaps of the per-phase backoff (P5-FX-017c, the owner
/// 11-12: 2 min, not 5): the first failure of a phase sleeps 5 s, each
/// consecutive failure doubles up to 80 s, and every failure after that
/// sleeps 2 min. Index 0 is the first failure; the last entry is the
/// ceiling.
const BACKOFF_BASE: [u64; 6] = [5, 10, 20, 40, 80, 120];

/// The jitter span on each backoff gap (P5-FX-017c): a uniform ±20 %,
/// so many drivers do not line up on the same wall-clock moment.
const JITTER_SPAN: f64 = 0.4;

/// The wall-clock jump factor (P5-FX-017c): when the time elapsed since
/// a phase's last failure exceeds this multiple of the gap the pacer
/// expected to sleep, the computer went to sleep and woke up — its
/// backoff resets immediately (fresh context; the outage may be over).
const WALL_JUMP_FACTOR: u32 = 3;

/// The driver's retry-timing seam (P5-FX-017c item 4): the wall clock
/// and the sliced retry sleep in one place. Production is
/// [`RealClock`] (real wall clock, real sleep); tests inject a scripted
/// implementation so the backoff gaps are recorded without real waiting
/// and the wall clock can be jumped (the computer waking from sleep).
pub trait RetryClock: Send + Sync {
    /// The wall clock (the pacer's jump check compares against it).
    fn now(&self) -> Instant;

    /// Sleep for `gap`, checking `stop` in slices of 100 ms or less
    /// (so [`LiveDriver::stop`]'s 5 s bound holds mid 2-minute wait).
    /// Returns `false` as soon as `stop` is set, `true` when the full
    /// `gap` elapsed.
    fn sleep(&self, gap: Duration, stop: &AtomicBool) -> bool;
}

/// [`RetryClock`] over the real wall clock and `std::thread::sleep`:
/// the production implementation.
#[derive(Clone, Copy, Default)]
pub struct RealClock;

impl RetryClock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, gap: Duration, stop: &AtomicBool) -> bool {
        let end = Instant::now() + gap;
        loop {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(SLICE));
        }
    }
}

/// The per-phase retry backoff (P5-FX-017c, Fable 017 item 5): each
/// failing phase counts its consecutive failures, and the gap after the
/// n-th failure is `BACKOFF_BASE` (5 s doubling to 2 min) with ±20 %
/// jitter. Any success of that phase resets its counter (the next
/// failure sleeps the base 5 s), and a wall-clock jump of more than
/// `WALL_JUMP_FACTOR` times the expected gap — the computer woke from
/// sleep — resets it immediately. A network-settings save restarts
/// `Core`, and the new driver's pacer starts fresh anyway.
#[derive(Debug)]
pub struct RetryPacer {
    entries: HashMap<String, PhaseBackoff>,
    rng: SplitMix64,
}

/// One phase's backoff state.
#[derive(Debug)]
struct PhaseBackoff {
    /// Consecutive failures (0 before the first).
    failures: u32,
    /// The gap the pacer last asked a sleeper to sleep (the expected
    /// gap between rounds, for the wall-jump check).
    expected: Duration,
    /// Wall time of the last recorded failure.
    last_failure: Option<Instant>,
}

/// A small deterministic PRNG (splitmix64) for the ±20 % jitter — enough
/// to decorrelate drivers' retry moments, nothing more; seeded from the
/// wall clock plus the process id.
#[derive(Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    /// A uniform `f64` in [0, 1).
    fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

impl Default for RetryPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl RetryPacer {
    /// A fresh pacer (every phase at the base gap), seeded from the
    /// wall clock.
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ u64::from(std::process::id());
        Self {
            entries: HashMap::new(),
            rng: SplitMix64(seed),
        }
    }

    /// The gap to sleep after ANOTHER failure of `phase` at `now`: first
    /// the wall-jump check (elapsed since the phase's last failure
    /// beyond 3× the expected gap resets its counter — the machine woke),
    /// then the failure count bumps and the jittered base gap is
    /// returned and remembered as the expected gap.
    pub fn next_gap(&mut self, phase: &str, now: Instant) -> Duration {
        let entry = self
            .entries
            .entry(phase.to_owned())
            .or_insert(PhaseBackoff {
                failures: 0,
                expected: Duration::ZERO,
                last_failure: None,
            });
        if let Some(last) = entry.last_failure
            && now - last > entry.expected * WALL_JUMP_FACTOR
        {
            entry.failures = 0;
        }
        entry.failures += 1;
        let idx = (entry.failures - 1).min((BACKOFF_BASE.len() - 1) as u32) as usize;
        let base = BACKOFF_BASE[idx];
        let jitter = 1.0 - JITTER_SPAN / 2.0 + self.rng.next_f64() * JITTER_SPAN;
        let gap = Duration::from_secs_f64(base as f64 * jitter);
        entry.expected = gap;
        entry.last_failure = Some(now);
        gap
    }

    /// Whether a retry of `phase` is due at `now` (P5-FX-017c-F1: the
    /// steady round's finality retry asks before it runs). A phase that
    /// never failed is due at once; otherwise the wall-jump check first
    /// — elapsed since the phase's last failure beyond 3× the expected
    /// gap resets its counter (the machine woke, fresh context; such a
    /// jump always covers the expected gap, so the retry is due) — then
    /// the retry is due when the expected gap has elapsed.
    pub fn due(&mut self, phase: &str, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(phase) else {
            return true;
        };
        let Some(last) = entry.last_failure else {
            return true;
        };
        let elapsed = now.checked_duration_since(last).unwrap_or(Duration::ZERO);
        if elapsed > entry.expected * WALL_JUMP_FACTOR {
            entry.failures = 0;
        }
        elapsed >= entry.expected
    }

    /// A success of `phase`: its next failure sleeps the base 5 s.
    pub fn reset(&mut self, phase: &str) {
        if let Some(entry) = self.entries.get_mut(phase) {
            entry.failures = 0;
            entry.last_failure = None;
        }
    }

    /// Every phase succeeded (the startup sequence reached steady
    /// state): all counters reset.
    pub fn reset_all(&mut self) {
        for entry in self.entries.values_mut() {
            entry.failures = 0;
            entry.last_failure = None;
        }
    }
}

/// P6-A2e (finding 023): what one pump iteration's wall measurements
/// mean for the catch-up after a sleep/wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// No jump: the round ran on the normal timer.
    None,
    /// The wall jumped more than [`WALL_JUMP_FACTOR`] × the round
    /// interval ACROSS THE WAIT: the machine slept and woke — the just-
    /// run round is the one catch-up pass (it ran at once; the timer is
    /// already spent, so no extra wait).
    Wait,
    /// The wall jumped more than [`WALL_JUMP_FACTOR`] × the round
    /// interval DURING THE ROUND (the machine slept while it ran): one
    /// catch-up pass must run NOW instead of the next timer tick.
    Round,
}

/// The pump's wake check (P6-A2e, finding 023): the wall jumped when a
/// stretch of the round's life — the wait for the timer, or the round
/// itself — took more than [`WALL_JUMP_FACTOR`] × `every` (the same
/// 3× rule the pacer's backoff reset uses). `catchup_just_ran` keeps a
/// slow catch-up pass from chaining another: one pass per wake.
pub(crate) fn wake(
    wait_wall: Duration,
    round_wall: Duration,
    every: Duration,
    catchup_just_ran: bool,
) -> Wake {
    let bound = every * WALL_JUMP_FACTOR;
    if wait_wall > bound {
        return Wake::Wait;
    }
    if round_wall > bound && !catchup_just_ran {
        return Wake::Round;
    }
    Wake::None
}

/// The pacing the driver shares with the SPV runtime (P5-FX-017c-F1):
/// the retry pacer and the driver's clock, as one pairing. The runtime's
/// steady finality retry backs off on the SAME pacer as the startup loop
/// (under the `"finality"` phase key) on the SAME clock, so a finality
/// outage gets the same 5 s → 2 min backoff, jitter and wall-jump reset.
/// [`LiveDriver::start_with_clock`] registers the driver's pairing;
/// `ensure_spv` hands it to the runtime it builds (latest wins across a
/// process's successive Cores — each runtime keeps its own copy; a
/// standalone `Core` without a driver has none and its finality retry
/// keeps the legacy every-round shape).
#[derive(Clone)]
pub(crate) struct Pacing {
    pub(crate) pacer: Arc<Mutex<RetryPacer>>,
    pub(crate) clock: Arc<dyn RetryClock>,
}

/// The registered pairing (see [`Pacing`]).
static PACING: Mutex<Option<Pacing>> = Mutex::new(None);

/// Register the driver's pairing (latest wins).
pub(crate) fn register_pacing(pacing: Pacing) {
    *PACING.lock().unwrap_or_else(|p| p.into_inner()) = Some(pacing);
}

/// The registered pairing, if any (standalone `Core`s without a driver
/// have none — their finality retry keeps the legacy every-round shape).
pub(crate) fn pacing() -> Option<Pacing> {
    PACING.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The address-book peers from the chain store's `peers` table (P4-T2
/// decision 2, moved from `rl-cli` by P5-A0-1): an empty book when the
/// chain store file is absent; a store that fails to read is a `tracing`
/// warning and an empty book — never a failure of [`LiveDriver::start`].
pub fn load_address_book(data_dir: &Path, chain: Chain) -> Vec<crate::PeerRecord> {
    let db = data_dir.join(chain.name()).join("chain.sqlite");
    if !db.is_file() {
        return Vec::new();
    }
    match SqliteAddressStore::open(&db) {
        Ok(store) => store.load(),
        Err(e) => {
            tracing::warn!("live driver: could not read the address book ({db:?}): {e}");
            Vec::new()
        }
    }
}

/// The broadcaster endpoints for [`LiveDriver::start`] (P3-G-F2, P4-T2
/// decision 2 and the 2026-11-03 tier decision, moved from `rl-cli`),
/// concatenated in order:
/// 1. If a `connect` list is given: that list alone, as before.
/// 2. Otherwise: the address book's peers that passed a handshake
///    (`last_handshake > 0`, not banned — `banned_until` unset or in the
///    past), best score first, at most [`PEER_LIMIT`];
/// 3. then the chain's embedded seeds (mainnet only — [`embedded_seeds`]
///    keeps them 10226-only and non-empty there), skipping any already
///    listed;
/// 4. then the address book's never-handshaken peers
///    (`last_handshake == 0`, not banned), best score first, at most
///    [`PEER_LIMIT`], skipping any already listed.
///
/// Tier 4 exists because the p2p `/16` bookkeeping cap
/// (`ManagerConfig::max_per_sixteen` = 2, PLAN §5.3) records at most two
/// peers per address block: on a pure-loopback regtest every node shares
/// one /16, so a third peer is handshaken successfully yet recorded with
/// `last_handshake == 0`. Without tier 4 the book could never hand the
/// broadcaster its third endpoint. It is safe because `broadcast_tx`
/// performs a full handshake of every endpoint at send time, so a
/// never-handshaken row adds no unverified trust; mainnet's trust order
/// is unchanged — handshaken rows and the curated seeds still come
/// before never-handshaken gossip rows.
///
/// An empty list leaves the broadcaster unwired and `Core::confirm`
/// fails without a wired broadcaster.
pub fn broadcaster_endpoints(
    chain: Chain,
    connect: &Option<Vec<(String, u16)>>,
    address_book: &[crate::PeerRecord],
) -> Vec<(String, u16)> {
    let connect = connect.as_deref().unwrap_or_default();
    if !connect.is_empty() {
        return connect.to_vec();
    }
    let now = unix_secs();
    let mut out: Vec<(String, u16)> = Vec::new();
    let mut listed: HashSet<String> = HashSet::new();
    let push =
        |out: &mut Vec<(String, u16)>, listed: &mut HashSet<String>, host: String, port: u16| {
            if listed.insert(format!("{host}:{port}")) {
                out.push((host, port));
            }
        };
    // Tier 2: handshooked book rows, best score first.
    for r in best_score_first(
        address_book
            .iter()
            .filter(|r| r.last_handshake > 0 && !is_banned(r, now))
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .take(PEER_LIMIT)
    {
        push(
            &mut out,
            &mut listed,
            r.endpoint.host.clone(),
            r.endpoint.port,
        );
    }
    // Tier 3: the embedded seeds (mainnet only), skipping duplicates.
    if matches!(chain, Chain::Mainnet) {
        for ep in embedded_seeds(chain) {
            push(&mut out, &mut listed, ep.host, ep.port);
        }
    }
    // Tier 4: never-handshaken book rows (see the doc comment for why).
    for r in best_score_first(
        address_book
            .iter()
            .filter(|r| r.last_handshake == 0 && !is_banned(r, now))
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .take(PEER_LIMIT)
    {
        push(
            &mut out,
            &mut listed,
            r.endpoint.host.clone(),
            r.endpoint.port,
        );
    }
    out
}

/// Unix seconds now (u32 — `banned_until`/`last_handshake` are u32 too;
/// the overflow into year 2106 is far outside this project's window).
fn unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// A record is banned while `banned_until` lies in the future.
fn is_banned(r: &crate::PeerRecord, now: u32) -> bool {
    r.banned_until.is_some_and(|until| until > now)
}

/// Book rows sorted by score, best first. `sort_by` is stable: equal
/// scores keep the store's (endpoint-key) order. Scores are finite
/// credits, so `partial_cmp` cannot hit NaN — the `Equal` fallback keeps
/// a would-be NaN from reordering anything either way.
fn best_score_first(rows: Vec<&crate::PeerRecord>) -> Vec<&crate::PeerRecord> {
    let mut best = rows;
    best.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    best
}

/// The live side shared by `rl-cli` and `rl-gui` (Fable 036): the
/// broadcaster + SPV-side wiring of a started [`Core`], plus the two
/// plain threads that drive it — the PLAN §5.2 startup sequence
/// (per-phase backoff retry, stop flag) and the steady-state pump.
///
/// One driver per process (the process-wide core slot): [`Self::start`]
/// builds it; [`Self::stop`] and [`Self::restart`] consume it. Progress
/// for callers is the [`Core::subscribe()`] event stream (row 492) and
/// [`Core::snapshot()`] — the driver itself never prints.
pub struct LiveDriver {
    /// The `connect` list from [`Self::start`] — [`Self::restart`]
    /// re-picks the endpoints from it (plus the address book).
    connect: Option<Vec<(String, u16)>>,
    /// The stop flag both threads read between attempts/rounds.
    stop: Arc<AtomicBool>,
    /// The per-scan cancel token (P5-FX-004a, the owner's D5) — separate
    /// from [`Self::stop`]: `cancel_scan` pauses the wallet's scan while
    /// the driver keeps running (a `Sync` event keeps flowing); a stop
    /// is a shutdown, a pause is not. Reset to false at driver start and
    /// by [`Self::resume_scan`] — never auto-cleared when a scan starts,
    /// so a cancel pressed between rounds survives until resumed.
    scan_pause: Arc<AtomicBool>,
    /// The retry-timing seam (P5-FX-017c): wall clock + sliced sleep.
    /// Production: [`RealClock`]; tests inject a scripted clock so the
    /// backoff gaps are observable without real waiting.
    clock: Arc<dyn RetryClock>,
    /// The per-phase retry backoff (P5-FX-017c), shared by the two
    /// driver threads.
    pacer: Arc<Mutex<RetryPacer>>,
    /// The "spv-startup" thread ([`Self::spawn_startup`]).
    startup: Mutex<Option<JoinHandle<()>>>,
    /// The "spv-pump" thread ([`Self::spawn_pump`]).
    pump: Mutex<Option<JoinHandle<()>>>,
}

/// A failed [`LiveDriver::restart`] (P5-FX-005) — and what, if
/// anything, the caller can put back into its slots.
///
/// `Debug` is manual (NOT derived): the surviving pairs carry a live
/// `Core` (runtime + services) that is not `Debug`; the variant and its
/// errors are all the debug output carries anyway.
pub enum RestartError {
    /// The new config was rejected BEFORE the old Core was stopped
    /// (the `socks5` URL does not parse, or the proxy host does not
    /// resolve — fail closed, P4F-12). `pair` is the still-running old
    /// `(Core, LiveDriver)` — the caller puts it straight back where it
    /// found it; the session is untouched.
    Kept {
        /// The still-running old pair.
        pair: (Core, LiveDriver),
        /// Why the new config was refused.
        error: CoreError,
    },
    /// The old Core was stopped and the new start failed, but the
    /// fallback (old) config restarted successfully. `pair` is the
    /// running pair on the old config; `error` is why the NEW config
    /// failed — the caller reports it and keeps the old settings in
    /// force (it must not persist the new ones).
    Restored {
        /// The running pair on the fallback config.
        pair: (Core, LiveDriver),
        /// Why the new config failed.
        error: CoreError,
    },
    /// The new start failed and the fallback restart failed too (or no
    /// fallback was given): no pair survives.
    Lost {
        /// The new config's start failure.
        new: CoreError,
        /// The fallback restart's failure (`None` = no fallback given).
        old: Option<CoreError>,
    },
}

impl std::fmt::Debug for RestartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kept { error, .. } => f
                .debug_struct("Kept")
                .field("error", error)
                .finish_non_exhaustive(),
            Self::Restored { error, .. } => f
                .debug_struct("Restored")
                .field("error", error)
                .finish_non_exhaustive(),
            Self::Lost { new, old } => f
                .debug_struct("Lost")
                .field("new", new)
                .field("old", old)
                .finish(),
        }
    }
}

impl std::fmt::Display for RestartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kept { error, .. } => {
                write!(f, "restart failed before the old Core was stopped: {error}")
            }
            Self::Restored { error, .. } => write!(
                f,
                "the restart with the new config failed ({error}); the old config was restarted"
            ),
            Self::Lost { new, old } => {
                write!(f, "the restart lost the old Core: {new}")?;
                if let Some(old) = old {
                    write!(f, " (and the fallback restart failed too: {old})")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RestartError {}

impl LiveDriver {
    /// Start a `Core` (frozen `Core::start`) and wire its live side
    /// (moved from `rl-cli`'s `start_core` by P5-A0-1): the endpoints
    /// are picked exactly as [`broadcaster_endpoints`] +
    /// [`load_address_book`] pick them (`connect` alone, else the book
    /// tiers plus the embedded seeds), and `CoreConfig.socks5` is
    /// resolved once, up front — fail closed (P4F-12). Then
    /// `Core::start(cfg)`. Then, with non-empty endpoints,
    /// [`P2pBroadcaster`] wrapped in [`RecordingBroadcaster`] is wired
    /// as the broadcaster (the offline-broadcast record survives
    /// `send`/`sync` being separate processes, P3-B4-9 item 4), dialing
    /// its peers through the proxy too (P4F-12). Finally
    /// [`wire_live_side`] wires the production SPV side over the same
    /// endpoints (an empty list means the embedded mainnet seeds;
    /// regtest without `connect` is an error — the caller may log and
    /// continue sideless, as the CLI's `sync` did).
    ///
    /// Call outside any tokio runtime (as the CLI already called
    /// `start_core`).
    pub fn start(
        cfg: CoreConfig,
        connect: Option<Vec<(String, u16)>>,
    ) -> Result<(Core, LiveDriver), CoreError> {
        Self::start_with_clock(cfg, connect, Arc::new(RealClock))
    }

    /// [`Self::start`] with an injected retry-timing seam
    /// ([`RetryClock`], P5-FX-017c item 4): production callers use
    /// [`Self::start`] (the real clock); tests pass a scripted clock so
    /// the backoff gaps are recorded without real waiting and the wall
    /// clock can be jumped (the computer waking from sleep).
    pub fn start_with_clock(
        cfg: CoreConfig,
        connect: Option<Vec<(String, u16)>>,
        clock: Arc<dyn RetryClock>,
    ) -> Result<(Core, LiveDriver), CoreError> {
        let chain = cfg.network;
        let data_dir = cfg.data_dir.clone();
        let proxy = match &cfg.socks5 {
            Some(url) => Some(socks5_addr(url)?),
            None => None,
        };
        let book = load_address_book(&data_dir, chain);
        let endpoints = broadcaster_endpoints(chain, &connect, &book);
        Self::start_prepared(cfg, connect, proxy, endpoints, clock)
    }

    /// The shared tail of [`Self::start`] and [`Self::restart`]:
    /// `Core::start` → the broadcaster (non-empty endpoints only) →
    /// [`wire_live_side`].
    fn start_prepared(
        cfg: CoreConfig,
        connect: Option<Vec<(String, u16)>>,
        proxy: Option<std::net::SocketAddr>,
        endpoints: Vec<(String, u16)>,
        clock: Arc<dyn RetryClock>,
    ) -> Result<(Core, LiveDriver), CoreError> {
        let chain = cfg.network;
        let core = Core::start(cfg)?;
        if !endpoints.is_empty() {
            let broadcaster =
                P2pBroadcaster::from_params(&Params::for_chain(chain), endpoints.to_vec())
                    .with_socks5(proxy);
            set_broadcaster(Arc::new(RecordingBroadcaster::new(Arc::new(broadcaster))))?;
        }
        wire_live_side(endpoints)?;
        let driver = LiveDriver {
            connect,
            stop: Arc::new(AtomicBool::new(false)),
            scan_pause: Arc::new(AtomicBool::new(false)),
            clock: Arc::clone(&clock),
            pacer: Arc::new(Mutex::new(RetryPacer::new())),
            startup: Mutex::new(None),
            pump: Mutex::new(None),
        };
        // P5-FX-004a: publish this driver's scan-pause token to the
        // rl-spv bridge slot — `spv_startup_with_stop` and `spv_pump`
        // hand it to the scanner around each scan window (teardown
        // clears the slot again).
        crate::spv::set_scan_pause_token(Some(Arc::clone(&driver.scan_pause)));
        // P6-X69: and the stop flag, so a scan inside a steady round (an
        // import made while the app runs, a growth re-check) ends at its
        // next batch boundary when the app closes.
        crate::spv::set_scan_stop_token(Some(Arc::clone(&driver.stop)));
        // P5-FX-017c-F1: the runtime's steady finality retry runs on
        // this driver's pacer and clock (`ensure_spv` picks the
        // registration up when it builds the runtime).
        register_pacing(Pacing {
            pacer: Arc::clone(&driver.pacer),
            clock: Arc::clone(&driver.clock),
        });
        Ok((core, driver))
    }

    /// Spawn the startup thread (PLAN §5.2): a plain named
    /// `std::thread` ("spv-startup") runs [`spv_startup_with_stop`]
    /// with the driver's stop flag, so header sync (between rounds)
    /// and the scan (at each batch boundary) see a stop request inside
    /// the sequence, not only between retries (P5-A0-3): a cancelled
    /// restore exits the thread cleanly — it is a cancel, NOT a retry;
    /// a failed phase without a stop request backs off per phase
    /// (P5-FX-017c: 5 s doubling to a 2 min ceiling with ±20 % jitter,
    /// reset on that phase's success or on a wall-clock jump), reporting
    /// the error and the next retry in `SyncProgress`; the sleep checks
    /// the stop flag in slices of 100 ms or less; a success ends the
    /// thread (steady state — the event stream decides the rest).
    ///
    /// A spawn failure is a `tracing::error!` and a dead startup
    /// (the frozen contract has no error return); calling twice
    /// replaces the previous thread.
    pub fn spawn_startup(&self) {
        let stop = Arc::clone(&self.stop);
        let clock = Arc::clone(&self.clock);
        let pacer = Arc::clone(&self.pacer);
        let handle = match std::thread::Builder::new()
            .name("spv-startup".into())
            .spawn(move || {
                // P5-A0-F2: record this Core's generation — after a
                // restart the slot holds the next Core's runtime, and a
                // stale thread's results must be refused, not written in.
                set_thread_generation();
                let mut last_failed: Option<&'static str> = None;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    match spv_startup_with_stop(&stop) {
                        SpvStartupResult::Steady => {
                            // Every phase succeeded: reset the whole
                            // backoff and clear the retry report (the
                            // steady pump owns the timing from here on).
                            pacer.lock().unwrap_or_else(|p| p.into_inner()).reset_all();
                            set_retry_report(None, None);
                            return; // steady state; the events decide exit
                        }
                        // P5-A0-3: a stop request landed mid-sequence
                        // (header sync between rounds, or the scan at a
                        // batch boundary) — a clean exit, never a
                        // retry.
                        SpvStartupResult::Cancelled => return,
                        SpvStartupResult::Failed(e) => {
                            // P5-FX-017c: back off per failing phase. If
                            // the stuck phase advanced since the last
                            // failure, the previous phase succeeded in
                            // the meantime: reset its counter.
                            let phase = failing_phase_name();
                            if let Some(prev) = last_failed
                                && prev != phase
                            {
                                pacer.lock().unwrap_or_else(|p| p.into_inner()).reset(prev);
                            }
                            let gap = {
                                let mut p = pacer.lock().unwrap_or_else(|p| p.into_inner());
                                p.next_gap(phase, clock.now())
                            };
                            tracing::warn!("live driver: startup: {e} (retrying in {gap:?})");
                            // The sync pill reads these (a later card):
                            // the failing phase and its error, and when
                            // it retries (no secrets, rule 8).
                            set_retry_report(Some(format!("{phase}: {e}")), Some(gap.as_secs()));
                            last_failed = Some(phase);
                            // Sliced sleep: a stop request is honoured
                            // between attempts (≤ 100 ms slices).
                            if !clock.sleep(gap, &stop) {
                                return;
                            }
                        }
                    }
                }
            }) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("live driver: cannot spawn the startup thread: {e}");
                return;
            }
        };
        *self.startup.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
    }

    /// Spawn the pump thread (PLAN §5.9 steady state): a plain named
    /// `std::thread` ("spv-pump") waits for [`SyncPhase::SteadyState`]
    /// (polling the cached snapshot every 500 ms) and then runs one
    /// steady round every `every` — 5 s in the CLI's `--follow` shape.
    /// Each round passes `None` to the catch-up (P4-B1-F10: the sync's
    /// deadline has passed by the steady state; follow rounds catch up
    /// unbounded).
    ///
    /// A spawn failure is a `tracing::error!` (as
    /// [`Self::spawn_startup`]); calling twice replaces the previous
    /// thread.
    pub fn spawn_pump(&self, every: Duration) {
        let stop = Arc::clone(&self.stop);
        let clock = Arc::clone(&self.clock);
        let handle = match std::thread::Builder::new()
            .name("spv-pump".into())
            .spawn(move || {
                // P5-A0-F2: same generation record as the startup thread
                // — a stale pump round is skipped in `spv_pump`.
                set_thread_generation();
                // Wait for steady state (drive_to_steady's exit
                // condition) before the first round. P7-S5: that round
                // runs at once (it reads the newest full blocks, and a
                // first sync reads "synced" only after them), but only
                // with the runtime back in its slot.
                let mut wait = every;
                while !stop.load(Ordering::SeqCst) {
                    let steady = steady_state_reached();
                    if spv_startup_done() {
                        wait = Duration::ZERO;
                        break;
                    }
                    std::thread::sleep(PUMP_POLL);
                    if steady {
                        if spv_startup_done() {
                            wait = Duration::ZERO;
                        }
                        break;
                    }
                }
                // P6-A2i: ONE long-lived runtime for this thread — every
                // round's catch-up `block_on` runs on it instead of a fresh
                // build per round (a tokio `Runtime` is `Send + Sync`; the
                // old `!Send` premise was wrong). A build failure degrades
                // to the pre-P6-A2i per-round build, so a bad machine never
                // loses the pump.
                let shared_rt = match small_runtime() {
                    Ok(rt) => Some(rt),
                    Err(e) => {
                        tracing::error!("live driver: pump: cannot build the shared runtime: {e}");
                        None
                    }
                };
                // P6-A2e (finding 023): one catch-up pass per wake — a
                // jump that already ran its pass must not chain another
                // when the pass itself was slow.
                let mut catchup_just_ran = false;
                loop {
                    // `every` through the shared seam (P5-FX-017c): the
                    // stop check stays prompt (≤ 100 ms slices) and is
                    // injectable; the steady rounds — and their
                    // best-effort finality retries (P5-FX-017b) — follow
                    // this cadence.
                    let wait_start = clock.now();
                    if !clock.sleep(wait, &stop) {
                        return;
                    }
                    wait = every;
                    let round_start = clock.now();
                    round(None, clock.as_ref(), shared_rt.as_ref());
                    let round_wall = clock.now().duration_since(round_start);
                    let wait_wall = round_start.duration_since(wait_start);
                    // P6-A2e (finding 023): the machine slept (the wall
                    // jumped more than 3× the round interval across the
                    // wait or the round) — the catch-up pass runs at
                    // once, not after the next timer tick.
                    match wake(wait_wall, round_wall, every, catchup_just_ran) {
                        Wake::None => catchup_just_ran = false,
                        Wake::Wait => {
                            tracing::info!(
                                "live driver: pump: wake detected ({wait_wall:?} across the wait, bound {:?}) — this round is the catch-up pass",
                                every * WALL_JUMP_FACTOR
                            );
                            catchup_just_ran = true;
                        }
                        Wake::Round => {
                            tracing::info!(
                                "live driver: pump: wake detected ({round_wall:?} round wall, bound {:?}) — running one catch-up pass now",
                                every * WALL_JUMP_FACTOR
                            );
                            let pass_start = clock.now();
                            round(None, clock.as_ref(), shared_rt.as_ref());
                            let pass_wall = clock.now().duration_since(pass_start);
                            tracing::info!("live driver: pump: catch-up pass took {pass_wall:?}");
                            catchup_just_ran = true;
                        }
                    }
                }
            }) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("live driver: cannot spawn the pump thread: {e}");
                return;
            }
        };
        *self.pump.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
    }

    /// One steady-state round, exactly what `rl-cli` ran (P4-B1-F5E/F7,
    /// moved by P5-A0-1): [`spv_pump`] → [`spv_note_tip_time`] →
    /// [`spv_catch_up_hidden`] → [`spv_tick`] → [`spv_publish_peers`] →
    /// [`spv_rebroadcast_if_due`] (the P5-FX-011 peer-facts publication
    /// and the 10-minute rebroadcast timer). Best-effort: a failed
    /// step is a `tracing::warn!`, the round continues (the next round
    /// retries — a missed step never loses a fact).
    ///
    /// `deadline` bounds the hidden-tx catch-up (the sync's remaining
    /// time — P4-B1-F10 decision 3); the driver's pump thread passes
    /// `None` (follow rounds are unbounded).
    ///
    /// Run from a plain thread, never inside a tokio runtime: the
    /// catch-up `block_on`s on a runtime of its own (the same reason as
    /// [`spv_startup_with_stop`]), and the production side blocks `LiveNet`'s
    /// private runtime inside `spv_pump` — both panic from within a
    /// runtime context.
    pub fn steady_round(&self, deadline: Option<Instant>) {
        // P6-A2i: this entry point keeps the pre-P6-A2i per-call runtime —
        // the caller (the CLI's follow loop, on a plain thread) is not the
        // pump thread, whose one long-lived runtime `spawn_pump` owns. A
        // current-thread build adds no OS threads anyway.
        round(deadline, self.clock.as_ref(), None);
    }

    /// Mark an address used: extend the gap window and grow the watch
    /// set (spec 13) — wraps [`spv_mark_address_used`]; returns the
    /// added elements.
    ///
    /// Run from a plain thread, never inside a tokio runtime: the
    /// production side's `extend_watch` blocks `LiveNet`'s private
    /// runtime (the same constraint as [`Self::steady_round`]).
    pub fn mark_address_used(
        &self,
        internal: bool,
        index: u32,
    ) -> Result<Vec<WatchElement>, CoreError> {
        spv_mark_address_used(internal, index)
    }

    /// Restart — **transactional** (P5-FX-005). First, BEFORE the old
    /// Core is stopped, everything the new config requires is checked:
    /// the `socks5` proxy is parsed AND resolved (fail closed, P4F-12)
    /// and the endpoints are picked ([`broadcaster_endpoints`] +
    /// [`load_address_book`], the ORIGINAL `connect` list). A failure
    /// here returns [`RestartError::Kept`] carrying the still-running
    /// old pair — the caller (the GUI's `CoreHandle`) puts it straight
    /// back into its slots: a mistyped proxy no longer kills the
    /// session.
    ///
    /// Where a step can only run after the old Core is down —
    /// `Core::start` and [`wire_live_side`] (the process-wide core slot
    /// is occupied until the teardown) — a failure restarts the
    /// `fallback` config (the one the running `Core` started with,
    /// handed in by the caller) and reports BOTH errors:
    /// [`RestartError::Restored`] (the recovered pair + why the new
    /// config failed — the caller reports the error and must NOT
    /// persist the new settings) or [`RestartError::Lost`] (no pair
    /// survives — the only path that leaves an app without a `Core`).
    ///
    /// Call outside any tokio runtime (as the CLI already called
    /// `start_core`).
    // The `Kept`/`Restored` variants carry the still-running pair BY
    // DESIGN (that IS the contract — the caller puts it back); boxing
    // it would only obscure the error's payload.
    #[allow(clippy::result_large_err)]
    pub fn restart(
        self,
        core: Core,
        cfg: CoreConfig,
        fallback: Option<&CoreConfig>,
    ) -> Result<(Core, LiveDriver), RestartError> {
        let connect = self.connect.clone();
        // The fallback restart (below) needs the connect list again.
        let fallback_connect = connect.clone();
        // ── Pre-teardown checks: a bad value must not cost the running Core.
        let proxy = match &cfg.socks5 {
            Some(url) => match socks5_addr(url) {
                Ok(addr) => Some(addr),
                Err(e) => {
                    return Err(RestartError::Kept {
                        pair: (core, self),
                        error: e,
                    });
                }
            },
            None => None,
        };
        let book = load_address_book(&cfg.data_dir, cfg.network);
        let endpoints = broadcaster_endpoints(cfg.network, &connect, &book);
        // ── From here on the old Core goes down; a failure restarts the fallback.
        self.teardown(core);
        match Self::start_prepared(cfg, connect, proxy, endpoints, Arc::new(RealClock)) {
            Ok(pair) => Ok(pair),
            Err(new_error) => match fallback {
                Some(fallback) => match Self::start(fallback.clone(), fallback_connect) {
                    Ok(pair) => Err(RestartError::Restored {
                        pair,
                        error: new_error,
                    }),
                    Err(old_error) => Err(RestartError::Lost {
                        new: new_error,
                        old: Some(old_error),
                    }),
                },
                None => Err(RestartError::Lost {
                    new: new_error,
                    old: None,
                }),
            },
        }
    }

    /// Stop the driver (PLAN §4.5: the closing window stops the driver
    /// and shuts `Core` down within 5 s): set both threads' stop flag,
    /// join both against ONE 5 s total deadline (a thread still running
    /// past it is a `tracing::warn!` and detached — per-thread bounds
    /// could let a hung pair pass 5 s in sum), then [`Core::shutdown`]
    /// on a small runtime of the driver's own (flushes the DB WAL).
    ///
    /// Consumes the `Core` (its `shutdown` is consuming). Call from
    /// outside any tokio runtime.
    pub fn stop(self, core: Core) {
        self.teardown(core);
    }

    /// The stop flag both threads read between attempts/rounds — and
    /// that [`Self::spawn_startup`] hands to [`spv_startup_with_stop`],
    /// so header sync and the scan see a stop request inside the
    /// sequence (P5-A0-3). Exposed as a test seam: a scripted side can
    /// honour a stop the way the production scanner does (check per
    /// batch, cancel cleanly).
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Cancel the wallet's SCAN (P5-FX-004a, Fable 004 item a — the owner's
    /// D5): the scan stops after its current batch (the startup scan, a
    /// pump round, or the appeared-wallet rescan — every scan path checks
    /// the token at each batch boundary), and nothing scans until
    /// [`Self::resume_scan`]. The wallet stays and the driver keeps
    /// running — steady rounds and `Sync` events continue; this is a
    /// PAUSE, not a shutdown (contrast [`Self::stop`], which tears the
    /// driver down within 5 s and never comes back).
    pub fn cancel_scan(&self) {
        self.scan_pause.store(true, Ordering::SeqCst);
    }

    /// Resume a cancelled scan (the [`Self::cancel_scan`] inverse): the
    /// next scan continues from the last persisted batch boundary — the
    /// side's scan step and the appeared-wallet rescan both pick up at
    /// `scanned_height + 1`.
    pub fn resume_scan(&self) {
        self.scan_pause.store(false, Ordering::SeqCst);
    }

    /// Whether the wallet's scan is paused by [`Self::cancel_scan`] (the
    /// `scan_paused` fact for the GUI — P5-FX-004b consumes it).
    pub fn scan_paused(&self) -> bool {
        self.scan_pause.load(Ordering::SeqCst)
    }

    /// The `stop` body: flags → bounded joins (one total deadline) →
    /// `Core::shutdown`.
    fn teardown(self, core: Core) {
        self.stop.store(true, Ordering::SeqCst);
        // One deadline across BOTH joins (P5-A0-R1 note b): the closing
        // window is 5 s total, not 5 s per thread.
        let deadline = Instant::now() + JOIN_BOUND;
        join_bounded(&self.startup, "spv-startup", deadline);
        join_bounded(&self.pump, "spv-pump", deadline);
        // P5-FX-004a: no more scan windows exist for this driver — clear
        // the bridge slot so a later Core in this process does not inherit
        // a stale token.
        crate::spv::set_scan_pause_token(None);
        crate::spv::set_scan_stop_token(None);
        match small_runtime() {
            Ok(rt) => rt.block_on(core.shutdown()),
            Err(e) => {
                tracing::error!("live driver: cannot build the shutdown runtime: {e}")
            }
        }
    }
}

/// One steady round (the [`LiveDriver::steady_round`] body): pump → tip
/// time → hidden-tx catch-up → tick → peer facts → rebroadcast,
/// warnings only.
///
/// P5-FX-011 (the owner's D8): the last two steps replace the never-run
/// "on new peer" rebroadcast (Fable 011) — the side's handshaken peer
/// count and distinct /16 subnets are published as `PeersChanged` when
/// they change (the `LowPeers` dip latch rides along), and every own tx
/// still unmined is re-sent on the 10-minute timer (`now` is the
/// driver's clock — the scripted-clock seam the tests jump it).
///
/// P6-A2i: `rt` is the pump thread's ONE long-lived runtime for the
/// catch-up seam (`None` — the CLI `steady_round` shape — builds the
/// per-call runtime, as before).
fn round(deadline: Option<Instant>, clock: &dyn RetryClock, rt: Option<&Runtime>) {
    let pr = spv_pump();
    if let Err(e) = pr {
        tracing::warn!("live driver: pump: {e} (warning, continuing)");
    }
    if let Err(e) = spv_note_tip_time() {
        tracing::warn!("live driver: tip time: {e} (warning, continuing)");
    }
    if let Err(e) = catch_up_hidden(deadline, rt) {
        tracing::warn!("live driver: hidden catch-up: {e} (warning, continuing)");
    }
    if let Err(e) = spv_tick() {
        tracing::warn!("live driver: tick: {e} (warning, continuing)");
    }
    // P5-FX-011: the live side's peer facts (the UI's "N/limit peers") —
    // the count the dead `on_new_peer` hook could never increment (Fable
    // 011; P6-W13 removed the seam, and the startup phases now publish
    // through `publish_peers_startup`).
    if let Err(e) = spv_publish_peers() {
        tracing::warn!("live driver: peer facts: {e} (warning, continuing)");
    }
    // P5-FX-011 (the owner's D8): the rebroadcast timer — the first round
    // after start always runs it, then every 10 minutes while unmined.
    if let Err(e) = spv_rebroadcast_if_due(clock.now()) {
        tracing::warn!("live driver: rebroadcast: {e} (warning, continuing)");
    }
}

/// The async seam of the steady round: [`spv_catch_up_hidden`] on a
/// small current-thread runtime of the driver's own (P3-B4-9 item 3:
/// never inside a tokio context; IO + timers enabled like the CLI's
/// guard runtime — the fetcher dials peers).
///
/// P6-A2i: `rt` is the pump thread's ONE long-lived runtime (a tokio
/// `Runtime` is `Send + Sync` — one per thread, not one per round);
/// `None` (the CLI's `steady_round` shape) keeps the per-call build.
fn catch_up_hidden(deadline: Option<Instant>, rt: Option<&Runtime>) -> Result<usize, CoreError> {
    // P5-A0-F2 parity with the pump's other seams: a restart landed
    // while this thread was running — the slot holds ANOTHER Core's
    // runtime, so act on nothing instead of planning and fetching
    // against it.
    if crate::spv::stale_driver_thread() {
        return Ok(0);
    }
    // P6-X123: a quit ends the pass between two slices and inside a fetch.
    let _tokens = crate::spv::publish_round_tokens();
    // P6-A2b item 1: peek the plan BEFORE building the small runtime —
    // an empty plan (no spv yet, or no heights left to fetch) opens no
    // connection, so a quiet round's catch-up costs nothing. A
    // non-empty plan takes the exact old path (ensure_spv →
    // spv_catch_up_hidden); the plan's catch-up warning (the gap over
    // the full-block window) is emitted by the peek, once.
    let has_plan = crate::core::with_runtime(|rt| {
        let Some(spv) = rt.spv.as_mut() else {
            return Ok(false);
        };
        Ok(!spv.plan_hidden_catchup()?.heights.is_empty())
    })?;
    if !has_plan {
        return Ok(0);
    }
    let owned_rt = rt.is_none().then(small_runtime).transpose()?;
    let rt = match (owned_rt.as_ref(), rt) {
        (Some(r), _) => r,
        (None, Some(r)) => r,
        // Unreachable by construction (`owned_rt` exists exactly when `rt`
        // is `None`) — but the seam reports it as a typed error anyway.
        (None, None) => {
            return Err(CoreError::Other(
                "catch-up seam: no runtime to block on".into(),
            ));
        }
    };
    rt.block_on(spv_catch_up_hidden(deadline))
}

/// The small current-thread runtime for the driver's `block_on` seams.
/// P6-A2i: the pump thread builds ONE per thread (`spawn_pump`) and
/// reuses it for every round — a tokio `Runtime` is `Send + Sync` (the
/// old `!Send` premise was wrong), so a long-lived thread shares one.
/// The remaining seams keep a per-call build: the CLI's `steady_round`
/// shape (via `round(.., None)`), the teardown shutdown (once per driver
/// lifetime), and the SPV module's block_ons
/// ([`crate::spv::spv_rebroadcast_if_due`] and scan-resolve — P5-FX-011
/// and P3-B4-9 item 3, built on their own threads).
pub(crate) fn small_runtime() -> Result<Runtime, CoreError> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CoreError::Other(format!("failed to build tokio runtime: {e}")))
}

/// The cached snapshot's phase is [`SyncPhase::SteadyState`] (the pump's
/// wait condition; `false` before a `Core` exists or after shutdown).
fn steady_state_reached() -> bool {
    // P6-X69: or the startup sequence finished with a re-check still owed
    // (it then reports `Scanning`, honestly, and never `SteadyState`): the
    // rounds are what finish that re-check, so the pump must start.
    crate::core::with_runtime(|rt| Ok(rt.events.snapshot().sync.phase == SyncPhase::SteadyState))
        .unwrap_or(false)
        || crate::spv::spv_startup_done()
}

/// The failing phase's pacer key (P5-FX-017c), from the cached
/// snapshot's `sync.phase`: startup emits an `Event::Sync` as each phase
/// begins, so after a `Failed` result the cache names the phase that
/// failed (the sequence resumes from there on the next attempt).
fn failing_phase_name() -> &'static str {
    let phase = crate::core::with_runtime(|rt| Ok(rt.events.snapshot().sync.phase))
        .unwrap_or(SyncPhase::Idle);
    match phase {
        SyncPhase::Headers => "headers",
        SyncPhase::Scanning => "scanning",
        SyncPhase::SteadyState => "steady",
        SyncPhase::Idle => "idle",
    }
}

/// Publish the retry state into the cached snapshot's `SyncProgress`
/// (P5-FX-017c item 3): patch `last_error` (the failing phase and its
/// user-safe error — never secrets, rule 8) and `next_retry_secs` (the
/// backoff gap), then emit `Event::Sync`; a later card shows them in the
/// sync pill. With no live runtime there is nothing to publish to —
/// skip silently (the driver thread only runs alongside one). The
/// steady finality retry reports its outage through the same seam
/// (P5-FX-017c-F1).
pub(crate) fn set_retry_report(last_error: Option<String>, next_retry_secs: Option<u64>) {
    let _ = crate::core::with_runtime(|rt| {
        let mut p = rt.events.snapshot().sync;
        p.last_error = last_error;
        p.next_retry_secs = next_retry_secs;
        rt.events.emit(Event::Sync(p));
        Ok(())
    });
}

/// Join one driver thread within the shared deadline (PLAN §4.5): poll
/// `is_finished` (the threads exit within a 100 ms flag slice, so the
/// bound is headroom, not the expected path); past it, warn and detach.
/// A detached thread sees the stop flag on its next slice and exits on
/// its own; the slot is cleared meanwhile, so a stray `spv_*` call of
/// its own degrades to a typed `NotStarted`, never a panic.
fn join_bounded(slot: &Mutex<Option<JoinHandle<()>>>, name: &str, deadline: Instant) {
    let handle = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(handle) = handle else {
        return;
    };
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::warn!(
                "live driver: {name} thread did not join before the {JOIN_BOUND:?} total deadline; detaching"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = handle.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-A2e (finding 023): the wake decision — the pump's round
    /// interval is 5 s (the GUI's `spawn_pump(5 s)`), so the bound is
    /// 15 s; a normal iteration (≤ 5 s wait + a fast round) never trips.
    #[test]
    fn wake_normal_iteration_never_trips() {
        let every = Duration::from_secs(5);
        assert_eq!(
            wake(
                Duration::from_secs(5),
                Duration::from_millis(200),
                every,
                false
            ),
            Wake::None
        );
        // The boundary: exactly 3× the interval is NOT a jump ("more
        // than" — the same strict rule as the pacer's jump check).
        assert_eq!(wake(every * 3, Duration::ZERO, every, false), Wake::None);
        assert_eq!(wake(Duration::ZERO, every * 3, every, false), Wake::None);
    }

    /// A wall jump across the wait (the machine slept and woke): the
    /// just-run round is the catch-up pass.
    #[test]
    fn wake_jump_across_the_wait_marks_the_round_the_catch_up() {
        let every = Duration::from_secs(5);
        assert_eq!(
            wake(
                Duration::from_secs(16),
                Duration::from_millis(50),
                every,
                false
            ),
            Wake::Wait
        );
        // The wait-jump wins over a slow round (one report per wake).
        assert_eq!(
            wake(
                Duration::from_secs(900),
                Duration::from_secs(600),
                every,
                false
            ),
            Wake::Wait
        );
    }

    /// A wall jump DURING the round (the machine slept while it ran):
    /// one catch-up pass must run now, at once.
    #[test]
    fn wake_jump_during_the_round_runs_a_catch_up_pass_now() {
        let every = Duration::from_secs(5);
        assert_eq!(
            wake(
                Duration::from_secs(5),
                Duration::from_secs(16),
                every,
                false
            ),
            Wake::Round
        );
    }

    /// One catch-up pass per wake: a SLOW catch-up pass (itself stretched
    /// by a further sleep) must not chain another.
    #[test]
    fn wake_a_slow_catch_up_pass_does_not_chain() {
        let every = Duration::from_secs(5);
        assert_eq!(
            wake(
                Duration::from_secs(5),
                Duration::from_secs(600),
                every,
                true
            ),
            Wake::None
        );
        // ...and after the next normal iteration the arming is back
        // (a later genuine jump fires again).
        assert_eq!(
            wake(
                Duration::from_secs(5),
                Duration::from_secs(16),
                every,
                false
            ),
            Wake::Round
        );
    }
}
