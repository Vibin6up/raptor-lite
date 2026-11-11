//! The live side `rl-cli` drives today, moved beside [`Core`] (P5-A0-1,
//! Fable 036) so `rl-cli` and `rl-gui` share one copy.
//!
//! [`Core::start`] opens the wallet and nothing else: it wires no
//! broadcaster and runs no sync, so a GUI built on `Core` alone never
//! syncs and cannot send. This module wires the broadcaster and the SPV
//! side and owns the two plain `std::thread`s that drive the live side
//! (PLAN §4.5/§4.7): the PLAN §5.2 startup sequence (a failed phase
//! retries after 5 s, a stop flag is read between retries) and the
//! steady-state pump (one round every 5 s while steady).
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

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_primitives::network::{Chain, Params};
use tokio::runtime::{Builder, Runtime};

use crate::api::{Core, CoreConfig, CoreError, SyncPhase};
use crate::broadcast::P2pBroadcaster;
use crate::live::wire_live_side;
use crate::spv::{
    RecordingBroadcaster, SpvStartupResult, WatchElement, set_thread_generation,
    spv_catch_up_hidden, spv_mark_address_used, spv_note_tip_time, spv_pump, spv_startup_with_stop,
    spv_tick,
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

/// A failed startup phase retries after this long (the CLI's 5 s; the
/// sleep is sliced so a stop request is honoured between attempts).
const RETRY_SLICES: u32 = 20;

/// Slice length of the 5 s retry sleep and the pump's `every` sleep.
const SLICE: Duration = Duration::from_millis(250);

/// The pump's wait-for-steady poll cadence (the CLI's 500 ms poll).
const PUMP_POLL: Duration = Duration::from_millis(500);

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
/// plain threads that drive it — the PLAN §5.2 startup sequence (5 s
/// retry, stop flag) and the steady-state pump.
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
    /// The "spv-startup" thread ([`Self::spawn_startup`]).
    startup: Mutex<Option<JoinHandle<()>>>,
    /// The "spv-pump" thread ([`Self::spawn_pump`]).
    pump: Mutex<Option<JoinHandle<()>>>,
}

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
        let chain = cfg.network;
        let data_dir = cfg.data_dir.clone();
        let proxy = match &cfg.socks5 {
            Some(url) => Some(socks5_addr(url)?),
            None => None,
        };
        let book = load_address_book(&data_dir, chain);
        let endpoints = broadcaster_endpoints(chain, &connect, &book);
        let core = Core::start(cfg)?;
        if !endpoints.is_empty() {
            let broadcaster =
                P2pBroadcaster::from_params(&Params::for_chain(chain), endpoints.to_vec())
                    .with_socks5(proxy);
            set_broadcaster(Arc::new(RecordingBroadcaster::new(Arc::new(broadcaster))))?;
        }
        wire_live_side(endpoints)?;
        Ok((
            core,
            LiveDriver {
                connect,
                stop: Arc::new(AtomicBool::new(false)),
                startup: Mutex::new(None),
                pump: Mutex::new(None),
            },
        ))
    }

    /// Spawn the startup thread (PLAN §5.2): a plain named
    /// `std::thread` ("spv-startup") runs [`spv_startup_with_stop`]
    /// with the driver's stop flag, so header sync (between rounds)
    /// and the scan (at each batch boundary) see a stop request inside
    /// the sequence, not only between retries (P5-A0-3): a cancelled
    /// restore exits the thread cleanly — it is a cancel, NOT a retry;
    /// a failed phase without a stop request retries after 5 s (in
    /// 250 ms slices so a stop request is honoured between attempts);
    /// a success ends the thread (steady state — the event stream
    /// decides the rest).
    ///
    /// A spawn failure is a `tracing::error!` and a dead startup
    /// (the frozen contract has no error return); calling twice
    /// replaces the previous thread.
    pub fn spawn_startup(&self) {
        let stop = Arc::clone(&self.stop);
        let handle = match std::thread::Builder::new()
            .name("spv-startup".into())
            .spawn(move || {
                // P5-A0-F2: record this Core's generation — after a
                // restart the slot holds the next Core's runtime, and a
                // stale thread's results must be refused, not written in.
                set_thread_generation();
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    match spv_startup_with_stop(&stop) {
                        SpvStartupResult::Steady => return, // steady state; the events decide exit
                        // P5-A0-3: a stop request landed mid-sequence
                        // (header sync between rounds, or the scan at a
                        // batch boundary) — a clean exit, never a
                        // retry.
                        SpvStartupResult::Cancelled => return,
                        SpvStartupResult::Failed(e) => {
                            tracing::warn!("live driver: startup: {e} (retrying in 5 s)")
                        }
                    }
                    // 5 s in slices so a stop request is honoured
                    // between attempts.
                    for _ in 0..RETRY_SLICES {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(SLICE);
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
        let handle = match std::thread::Builder::new()
            .name("spv-pump".into())
            .spawn(move || {
                // P5-A0-F2: same generation record as the startup thread
                // — a stale pump round is skipped in `spv_pump`.
                set_thread_generation();
                // Wait for steady state (drive_to_steady's exit
                // condition) before the first round.
                while !stop.load(Ordering::SeqCst) {
                    if steady_state_reached() {
                        break;
                    }
                    std::thread::sleep(PUMP_POLL);
                }
                loop {
                    // `every` in slices so the stop check is prompt.
                    let round_at = Instant::now();
                    while round_at.elapsed() < every {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(SLICE);
                    }
                    round(None);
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
    /// [`spv_catch_up_hidden`] → [`spv_tick`]. Best-effort: a failed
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
        round(deadline);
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

    /// Restart: stop (the bounded joins of [`Self::stop`]) and shut the
    /// old core down, then [`Self::start`] with the new config and the
    /// ORIGINAL `connect` list (the endpoints are re-picked by
    /// [`broadcaster_endpoints`] + [`load_address_book`]).
    pub fn restart(self, core: Core, cfg: CoreConfig) -> Result<(Core, LiveDriver), CoreError> {
        let connect = self.connect.clone();
        self.teardown(core);
        Self::start(cfg, connect)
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

    /// The `stop` body: flags → bounded joins (one total deadline) →
    /// `Core::shutdown`.
    fn teardown(self, core: Core) {
        self.stop.store(true, Ordering::SeqCst);
        // One deadline across BOTH joins (P5-A0-R1 note b): the closing
        // window is 5 s total, not 5 s per thread.
        let deadline = Instant::now() + JOIN_BOUND;
        join_bounded(&self.startup, "spv-startup", deadline);
        join_bounded(&self.pump, "spv-pump", deadline);
        match small_runtime() {
            Ok(rt) => rt.block_on(core.shutdown()),
            Err(e) => {
                tracing::error!("live driver: cannot build the shutdown runtime: {e}")
            }
        }
    }
}

/// One steady round (the [`LiveDriver::steady_round`] body): pump → tip
/// time → hidden-tx catch-up → tick, warnings only.
fn round(deadline: Option<Instant>) {
    let pr = spv_pump();
    if let Err(e) = pr {
        tracing::warn!("live driver: pump: {e} (warning, continuing)");
    }
    if let Err(e) = spv_note_tip_time() {
        tracing::warn!("live driver: tip time: {e} (warning, continuing)");
    }
    if let Err(e) = catch_up_hidden(deadline) {
        tracing::warn!("live driver: hidden catch-up: {e} (warning, continuing)");
    }
    if let Err(e) = spv_tick() {
        tracing::warn!("live driver: tick: {e} (warning, continuing)");
    }
}

/// The async seam of the steady round: [`spv_catch_up_hidden`] on a
/// small current-thread runtime of the driver's own (P3-B4-9 item 3:
/// never inside a tokio context; IO + timers enabled like the CLI's
/// guard runtime — the fetcher dials peers).
fn catch_up_hidden(deadline: Option<Instant>) -> Result<usize, CoreError> {
    let rt = small_runtime()?;
    rt.block_on(spv_catch_up_hidden(deadline))
}

/// The small current-thread runtime for the driver's `block_on` seams.
/// The CLI's `CoreGuard` kept one per process; the driver builds one
/// per call — the calls sit seconds apart on plain threads, and a
/// per-call runtime cannot be shared across them anyway (a tokio
/// `Runtime` is `!Send`).
fn small_runtime() -> Result<Runtime, CoreError> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CoreError::Other(format!("failed to build tokio runtime: {e}")))
}

/// The cached snapshot's phase is [`SyncPhase::SteadyState`] (the pump's
/// wait condition; `false` before a `Core` exists or after shutdown).
fn steady_state_reached() -> bool {
    crate::core::with_runtime(|rt| Ok(rt.events.snapshot().sync.phase == SyncPhase::SteadyState))
        .unwrap_or(false)
}

/// Join one driver thread within the shared deadline (PLAN §4.5): poll
/// `is_finished` (the threads exit within a 250 ms flag slice, so the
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
