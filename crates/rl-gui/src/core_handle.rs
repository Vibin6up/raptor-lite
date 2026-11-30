//! `CoreHandle` (PLAN §4.5/§7.4, P5-A1-1): the only door the UI has into
//! `Core`.
//!
//! The Slint event loop owns the main thread; nothing on it awaits or blocks
//! on `Core`. `CoreHandle::call` runs the caller's async closure on the
//! handle's ONE long-lived multi-threaded tokio runtime (P6-A2i: built once
//! in `CoreHandle::new` — a tokio `Runtime` is `Send + Sync`, so every call
//! shares it instead of spawning two worker threads per call) inside
//! `catch_unwind(AssertUnwindSafe(..))` — a panic becomes `CoreError::Other`
//! plus a `tracing::error!` — and the result comes back through the caller's
//! `on_done` callback (the GUI wraps it in `slint::invoke_from_event_loop`,
//! cookbook pattern 19, so the result lands ON the Slint thread). `CoreHandle::snapshot` goes through the same
//! door because it does DB I/O (the ledger read).
//!
//! P6-A2j (Fable 022 item 6): the call no longer runs ON the command thread.
//! The "core-commands" thread is a DISPATCHER: it hands every call to one of
//! the handle's lane workers (a small fixed pool, least loaded first — P6-X31), so the
//! command thread stays free and calls run CONCURRENTLY. That is the fast
//! lane for local work: while a network call (an IPFS preview through a
//! gateway, an `update_info` check, `confirm`'s broadcast up to its 30 s
//! budget) occupies a worker, a `Core::lock` (auto-lock) or a `snapshot`
//! dispatched meanwhile runs on another worker and completes in milliseconds
//! instead of queuing behind the slow call. A global per-call timeout is
//! deliberately NOT added: `confirm`'s broadcast legitimately runs up to its
//! 30 s budget, so a blanket bound would kill legitimate work — each Core
//! method keeps its own internal budgets.
//!
//! The `Core` and `LiveDriver` slots are read-write SWAP SLOTS: a call holds
//! a READ guard for its duration (reads share), while `CoreHandle::restart`
//! and `CoreHandle::stop` take the WRITE (the swap). So `CoreHandle::subscribe`
//! and `CoreHandle::stop_flag` read the slots from the UI thread WITHOUT
//! being held up by an in-flight call — only an active restart or stop
//! delays them.
//! A restart is still delayed by in-flight calls (they hold their read
//! guards) — the same order as before, when the single thread held the
//! exclusive slot lock.
//!
//! One handle per process: `CoreHandle::new` takes the `Core` and
//! `LiveDriver` a `crate::main`-side `LiveDriver::start` produced;
//! `CoreHandle::stop` takes them back and stops everything.
//! `CoreHandle::restart` swaps in a fresh
//! `(Core, LiveDriver)` pair (wrapping `LiveDriver::restart`) on its own
//! thread — the bounded joins can take up to 5 s, so `on_done` carries the
//! outcome back instead of blocking the caller.
//!
//! The event pump is a function of the handle (Fable 003, P5-FX-003): the
//! bus is per-`Core` and does not replay, so a pump subscribed to one bus
//! dies with it. `CoreHandle::attach_pump` takes the app's pump wiring once
//! (the closure subscribes the pump to the `Core`'s bus and posts one
//! snapshot flush) and the handle runs it — immediately, and after EVERY
//! successful `restart` against the NEW `Core`. No caller can forget to
//! re-subscribe after a Fast restore or a network save.
//!
//! `spv_*` never runs inside this runtime: the live side stays on the
//! `LiveDriver`'s plain threads (PLAN §4.5); this runtime drives `Core`'s
//! `async fn`s only.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rl_core::Address;
use rl_core::api::{Core, CoreConfig, CoreError, Event, Snapshot};
use rl_core::driver::{LiveDriver, RestartError};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::broadcast;

/// The join bound for the command thread on [`CoreHandle::stop`] (PLAN §4.5:
/// the closing window shuts down within 5 s, else exits with a warning).
const JOIN_BOUND: Duration = Duration::from_secs(5);

/// The steady-round cadence [`CoreHandle::restart`] respawns the
/// driver's pump thread at (P5-A0-F2) — the same value `src/main.rs`
/// uses when it spawns the first Core's threads (PLAN §5.9 CLI
/// `--follow` form).
const PUMP_EVERY: Duration = Duration::from_secs(5);

/// One queued unit of work for the command thread.
enum Cmd {
    /// A [`CoreHandle::call`]: the boxed closure is DISPATCHED to a lane
    /// worker (P6-A2j) — the command thread never runs a call itself, so a
    /// slow network call can no longer hold it up.
    Call(BoxedCmd),
    /// Stop after the queue drains (in-flight calls finish first).
    Done,
}

/// The lane pool size (P6-A2j): two workers. The finding's slow-call shapes
/// (one IPFS preview, one update check, one 30 s broadcast at a time) occupy
/// ONE worker, leaving the other free for local work — `lock`, `snapshot`,
/// history and settings calls dispatched meanwhile run concurrently and
/// finish in milliseconds. Both workers are spawned in [`CoreHandle::new`]
/// (they are part of the process's baseline thread count) and joined by
/// [`CoreHandle::stop`].
const LANE_WORKERS: usize = 2;

/// One queued unit of work for a lane worker.
enum LaneMsg {
    /// A [`CoreHandle::call`]: the boxed closure does the catch_unwind, the
    /// shared runtime and the `on_done`. The [`LaneLoad`] counts it on its
    /// lane until the closure drops it.
    Call(BoxedCmd, LaneLoad),
    /// End the worker after the queue drains (its in-flight call finishes
    /// first).
    Done,
}

/// A queued call: it gets its [`LaneLoad`] and drops it when its work is
/// done. P6-X83 (a5 GPT1 F3): [`run_call`] drops it AFTER `on_done` returns
/// — an `on_done` that works on the lane (the CSV export writes its file
/// there) keeps the lane counted busy, so the dispatcher does not queue the
/// next call behind it while another lane sits idle.
type BoxedCmd = Box<dyn FnOnce(LaneLoad) + Send>;

/// P6-X31 (fix-check a2 Fable F5): one call counted on its lane (queued or
/// running). The dispatcher adds one when it hands the call over; the drop
/// takes it off (also on a panic's unwind or an undelivered message).
struct LaneLoad(Arc<AtomicUsize>);

impl Drop for LaneLoad {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// P6-X31 (fix-check a2 Fable F5): the lane for the next call: the least
/// loaded one, ties going round-robin from `rr`. Round-robin alone dealt
/// about every second call (a padlock or idle `Core::lock` among them) to
/// the lane held by `confirm`'s broadcast (up to 30 s) while the other lane
/// sat idle. Calls on one lane still run in order; nothing is cancelled.
///
/// P6-X31-R (C5): a lane whose worker is gone (`dead`) is never picked. Its
/// count reads 0 for good, so it would look like the idle lane and take
/// every call. `None` = no worker is left.
fn pick_lane(loads: &[Arc<AtomicUsize>], dead: &[bool], rr: usize) -> Option<usize> {
    let n = loads.len();
    let mut best: Option<(usize, usize)> = None;
    for k in 0..n {
        let i = (rr + k) % n;
        if dead[i] {
            continue;
        }
        let l = loads[i].load(Ordering::SeqCst);
        match best {
            Some((_, best_load)) if l >= best_load => {}
            _ => best = Some((i, l)),
        }
    }
    best.map(|(i, _)| i)
}

/// The app's pump wiring (Fable 003): given the handle (which now wraps
/// the current `Core`), (re)start the event pump against that `Core`'s bus
/// and post one snapshot flush through the handle's door.
type PumpWiring = Arc<dyn Fn(&CoreHandle) + Send + Sync>;

/// Fable 003: the bus is per-`Core` and does not replay — the pump
/// subscribed to the OLD bus exited with the old `Core` (its sender
/// dropped), and the NEW one starts empty. After every pair swap (a
/// successful restart OR a restored fallback) re-run the pump wiring (if
/// attached) against the NEW `Core`: a fresh receiver, a fresh pump
/// thread, and one snapshot flush through the handle's door (state booked
/// before the new Core's first bus round never arrives as an event). Runs
/// BEFORE `on_done`: the UI sees the snapshot when the restart result
/// lands.
fn rewire_pump(inner: &Arc<Inner>) {
    if let Some(start) = inner.pump_wiring.get() {
        let h = CoreHandle {
            inner: Arc::clone(inner),
        };
        start(&h);
    }
}

struct Inner {
    /// The started `Core` (taken by [`CoreHandle::stop`], swapped by
    /// [`CoreHandle::restart`]). P6-A2j: a read-write SWAP SLOT — a call
    /// holds a READ guard for its whole duration (calls run concurrently),
    /// the restart/stop take the WRITE (the swap).
    core: RwLock<Option<Core>>,
    /// The driver beside it (same take/swap, same read/write split).
    driver: RwLock<Option<LiveDriver>>,
    /// The command queue (the `Done` sentinel ends the thread).
    cmd_tx: std::sync::mpsc::Sender<Cmd>,
    /// The "core-commands" thread (joined by [`CoreHandle::stop`]).
    cmd_thread: Mutex<Option<JoinHandle<()>>>,
    /// The lane workers' queues (P6-A2j): the dispatcher hands each call to
    /// one of these, least loaded first (P6-X31). The workers themselves never see this list
    /// dying out — a dead worker's send fails and is logged.
    lane_tx: Vec<std::sync::mpsc::Sender<LaneMsg>>,
    /// The lane workers (joined by [`CoreHandle::stop`], one bounded join
    /// each).
    lane_threads: Mutex<Option<Vec<JoinHandle<()>>>>,
    /// The event pump wiring (Fable 003); `None` until
    /// [`CoreHandle::attach_pump`]. `restart` re-runs it against the NEW
    /// `Core` after every pair swap (a success OR a restored fallback).
    pump_wiring: OnceLock<PumpWiring>,
    /// The config the running pair was started with (P5-FX-005, Fable 005
    /// item 1): a `restart` whose new config fails AFTER the teardown
    /// restarts THIS config (the "Restored" outcome) instead of leaving
    /// the app with no Core at all. Set by [`CoreHandle::note_config`],
    /// refreshed after every successful swap.
    last_config: Mutex<Option<CoreConfig>>,
    /// The handle's ONE long-lived multi-threaded tokio runtime (P6-A2i,
    /// Fable 022 item 5): built once in [`CoreHandle::new`] and shared by
    /// every call — a tokio `Runtime` is `Send + Sync`, so the old
    /// per-call build (two thread spawns and joins per call, snapshot and
    /// pure DB reads included) was unnecessary.
    runtime: Runtime,
}

/// Cloneable handle onto the process `Core` (PLAN §7.4 `src/core_handle.rs`).
#[derive(Clone)]
pub struct CoreHandle {
    inner: Arc<Inner>,
}

impl CoreHandle {
    /// Adopt a started `(Core, LiveDriver)` pair and spawn the
    /// "core-commands" thread (which owns the command queue and DISPATCHES
    /// every call to the lane workers — P6-A2j) and the lane pool itself
    /// (P6-A2j: two workers, shared by every call — P6-A2i's one long-lived
    /// multi-threaded tokio runtime, no per-call build).
    pub fn new(core: Core, driver: LiveDriver) -> Result<Self, CoreError> {
        let (tx, rx) = std::sync::mpsc::channel();
        // P6-A2j (Fable 022 item 6): the lane channels come first — the
        // SENDERS live in `Inner` (the dispatcher hands calls to them).
        let mut lanes: Vec<(
            std::sync::mpsc::Sender<LaneMsg>,
            std::sync::mpsc::Receiver<LaneMsg>,
        )> = Vec::with_capacity(LANE_WORKERS);
        for _ in 0..LANE_WORKERS {
            lanes.push(std::sync::mpsc::channel());
        }
        let lane_tx: Vec<std::sync::mpsc::Sender<LaneMsg>> =
            lanes.iter().map(|(t, _)| t.clone()).collect();
        // P6-A2i (Fable 022 item 5): build the handle's ONE long-lived
        // runtime before the command thread starts — every call (snapshot,
        // pure DB reads, the `send` path's peer dials) shares it; the old
        // per-call build spawned and joined two worker threads per call.
        let runtime = small_runtime()?;
        let inner = Arc::new(Inner {
            core: RwLock::new(Some(core)),
            driver: RwLock::new(Some(driver)),
            cmd_tx: tx,
            cmd_thread: Mutex::new(None),
            lane_tx: lane_tx.clone(),
            lane_threads: Mutex::new(None),
            pump_wiring: OnceLock::new(),
            last_config: Mutex::new(None),
            runtime,
        });
        let inner_thread = Arc::clone(&inner);
        // P6-A2j: the lane workers — the calls' executors. Spawned BEFORE
        // the command thread (so before any call can arrive) and therefore
        // part of the process's baseline thread count; a call's own panics
        // are caught inside its closure (`run_call`), this guard traces an
        // unexpected death of the worker loop itself.
        let mut lane_handles = Vec::with_capacity(LANE_WORKERS);
        for (i, (_lane_tx, lane_rx)) in lanes.into_iter().enumerate() {
            let spawn = std::thread::Builder::new()
                .name(format!("core-lane-{i}"))
                .spawn(move || {
                    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                        while let Ok(msg) = lane_rx.recv() {
                            match msg {
                                LaneMsg::Call(cmd, load) => cmd(load),
                                LaneMsg::Done => break,
                            }
                        }
                    })) {
                        tracing::error!(
                            "core handle: the core-lane-{i} worker panicked: {}",
                            panic_message(&payload)
                        );
                    }
                });
            let Ok(handle) = spawn else {
                let lane = i.to_string();
                return Err(CoreError::Other(crate::i18n::tr_args(
                    "failed to spawn the core-lane-{} worker: {}",
                    &[&lane, &format!("{spawn:?}")],
                )));
            };
            lane_handles.push(handle);
        }
        *inner.lane_threads.lock().unwrap_or_else(|p| p.into_inner()) = Some(lane_handles);
        let spawn = std::thread::Builder::new()
            .name("core-commands".into())
            .spawn(move || {
                // P6-A2j (Fable 022 item 6): the command thread is the
                // DISPATCHER — it hands every call to a lane worker
                // least loaded first and never runs one itself, so a slow network
                // call (an IPFS preview, an update check, a 30 s broadcast)
                // keeps the thread free and a local call (`Core::lock` for
                // auto-lock, `snapshot`) dispatched meanwhile runs on the
                // other worker and finishes in milliseconds.
                // P6-X31 (fix-check a2 Fable F5): the least loaded lane
                // ([`pick_lane`]), so that holds whatever the call count's
                // parity.
                let mut rr = 0usize;
                let loads: Vec<Arc<AtomicUsize>> =
                    lane_tx.iter().map(|_| Arc::new(AtomicUsize::new(0))).collect();
                // P6-X31-R (C5): the lanes whose worker is gone (a send to
                // it failed). They are skipped from then on.
                let mut dead = vec![false; lane_tx.len()];
                if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                    while let Ok(msg) = rx.recv() {
                        match msg {
                            Cmd::Call(cmd) => {
                                let mut next = Some(cmd);
                                while let Some(cmd) = next.take() {
                                    let Some(idx) = pick_lane(&loads, &dead, rr) else {
                                        tracing::error!(
                                            "core handle: no core-lane worker is left; dropping the call"
                                        );
                                        break;
                                    };
                                    loads[idx].fetch_add(1, Ordering::SeqCst);
                                    let load = LaneLoad(Arc::clone(&loads[idx]));
                                    if let Err(std::sync::mpsc::SendError(back)) =
                                        lane_tx[idx].send(LaneMsg::Call(cmd, load))
                                    {
                                        // Only reachable if that worker died
                                        // (its loop guard logged it). P6-X31-R
                                        // (C5): the lane is skipped from now
                                        // on and the call goes to another
                                        // one (the returned `LaneLoad` drops
                                        // here and takes its count off).
                                        dead[idx] = true;
                                        tracing::error!(
                                            "core handle: the core-lane-{idx} worker is gone; its calls go to another lane"
                                        );
                                        if let LaneMsg::Call(cmd, _old_load) = back {
                                            next = Some(cmd);
                                        }
                                    }
                                }
                                rr = rr.wrapping_add(1);
                            }
                            Cmd::Done => break,
                        }
                    }
                })) {
                    tracing::error!(
                        "core handle: the core-commands thread panicked: {}",
                        panic_message(&payload)
                    );
                }
            });
        let Ok(handle) = spawn else {
            return Err(CoreError::Other(crate::i18n::tr_args(
                "failed to spawn the core-commands thread: {}",
                &[&format!("{spawn:?}")],
            )));
        };
        *inner.cmd_thread.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(Self {
            inner: inner_thread,
        })
    }

    /// Register the config the running pair was started with (P5-FX-005,
    /// Fable 005 item 1): if a later `restart` fails AFTER tearing the old
    /// Core down, the handle restarts THIS config (the "Restored" outcome)
    /// instead of leaving the app with no Core at all.
    pub fn note_config(&self, cfg: CoreConfig) {
        *self
            .inner
            .last_config
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(cfg);
    }

    /// Run one operation against the `Core`, through the door.
    ///
    /// The shape is the CLI's `CoreGuard::run` (P5-A0-2) — `F` is
    /// `FnOnce(&Core, &Runtime) -> T`: the closure builds AND `block_on`s the
    /// future itself (`|core, rt| rt.block_on(core.method(..))`), so no
    /// future escapes the closure (the region a future borrowing the `Core`
    /// would need cannot be expressed in a closure's return type). The body
    /// runs on the handle's long-lived multi-threaded tokio runtime (IO +
    /// timers enabled, like the CLI's — the `send` path dials peers inside
    /// it) inside `catch_unwind(AssertUnwindSafe(..))`: a panic becomes
    /// `CoreError::Other(<message>)` plus a `tracing::error!`.
    ///
    /// P6-A2j (Fable 022 item 6): the closure runs on a LANE WORKER, not on
    /// the command thread — the command thread dispatches it (least loaded first) to
    /// the pool and stays free, so calls run CONCURRENTLY: a network call
    /// (an IPFS preview, an `update_info` check, `confirm`'s broadcast) no
    /// longer holds up a local one (`Core::lock` for auto-lock, `snapshot`)
    /// dispatched meanwhile. The `Core` slot is held under a READ guard for
    /// the call's duration (reads share; only an active restart/stop swap
    /// waits for them).
    ///
    /// Non-blocking for the caller: the result arrives through `on_done` on
    /// a lane worker thread — wrap that in `slint::invoke_from_event_loop`
    /// (cookbook pattern 19) to land on the Slint thread.
    pub fn call<T, F>(&self, f: F, on_done: impl FnOnce(Result<T, CoreError>) + Send + 'static)
    where
        T: Send + 'static,
        F: FnOnce(&Core, &Runtime) -> T + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let cmd: BoxedCmd = Box::new(move |load| run_call(&inner, f, on_done, load));
        if self.inner.cmd_tx.send(Cmd::Call(cmd)).is_err() {
            // Only reachable after an untraced command-thread death (`stop`
            // consumes the handle before any later call); the call cannot be
            // delivered.
            tracing::error!("core handle: the command thread is gone; dropping the call");
        }
    }

    /// The cached [`Snapshot`] — through the same door as [`Self::call`]
    /// (it does DB I/O: the ledger read).
    pub fn snapshot(&self, on_done: impl FnOnce(Result<Snapshot, CoreError>) + Send + 'static) {
        self.call(|core, _rt| core.snapshot(), on_done)
    }

    /// A fresh receive address for the default account (PLAN §6.2).
    ///
    /// Precondition (enforced by `Core`, not by this handle): a wallet is
    /// open, and the wallet is not WIF-only or is unlocked — HD and xpub
    /// wallets derive while locked. The frozen `Core::receive_address` has no
    /// error channel, so a violated precondition panics with a typed message;
    /// this handle's catch_unwind converts it into `CoreError::Other`.
    pub fn receive_address(
        &self,
        label: Option<String>,
        on_done: impl FnOnce(Result<Address, CoreError>) + Send + 'static,
    ) {
        self.call(|core, rt| rt.block_on(core.receive_address(label)), on_done)
    }

    /// A receiver on the `Core` event stream (for [`crate::events::spawn_pump`]).
    /// A handle whose `Core` was already taken out yields a dead receiver
    /// (`recv()` → `Closed`), mirroring `Core::subscribe`'s never-started
    /// fallback. After a `restart` this returns a receiver on the NEW bus —
    /// the pump wiring the app attached through [`Self::attach_pump`] does
    /// exactly this for the app.
    ///
    /// P6-A2j: reads the SWAP SLOT under a READ guard — an in-flight call
    /// (which holds its own read guard) never delays it; only an active
    /// restart/stop swap does.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        let guard = self.inner.core.read().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(core) => core.subscribe(),
            None => dead_receiver(),
        }
    }

    /// Attach the app's event pump wiring (Fable 003, P5-FX-003). The
    /// closure is called with a clone of the handle — against whatever
    /// `Core` the handle wraps — and it (re)starts the event pump: subscribe
    /// to the `Core`'s bus, spawn the pump thread, and post one snapshot
    /// flush through the handle's door (the bus does not replay — state
    /// booked before this `Core`'s first bus round never arrives as an
    /// event, so the snapshot is the guaranteed first paint).
    ///
    /// The handle owns the wiring from then on: this call runs it once,
    /// immediately (the initial pump + snapshot), and EVERY successful
    /// [`Self::restart`] re-runs it against the NEW `Core` — the bus is
    /// per-`Core` and does not replay, so without the re-run the pump would
    /// sit on the dropped bus and the UI would freeze (balance, sync pill,
    /// rows, toasts). No caller can forget to re-subscribe.
    ///
    /// Call it once, right after [`Self::new`], before the first `restart`
    /// (a second attach is refused — the first wiring wins). A handle
    /// without wiring restarts the `Core` only; its caller manages the pump.
    pub fn attach_pump(&self, start: impl Fn(&CoreHandle) + Send + Sync + 'static) {
        let wiring: PumpWiring = Arc::new(start);
        if self.inner.pump_wiring.set(wiring.clone()).is_err() {
            tracing::warn!(
                "core handle: the pump wiring was already attached; the first wiring wins"
            );
            return;
        }
        wiring(self);
    }

    /// Restart with `cfg` (wraps [`LiveDriver::restart`] — P5-FX-005,
    /// Fable 005 item 1: TRANSACTIONAL). A bad value (an unparseable proxy)
    /// is refused BEFORE the old pair goes down: the `Err` reports it and
    /// the OLD Core keeps running (the pair is put straight back into the
    /// slots, still answering). Where a step can only run after the
    /// teardown, the driver restarts the config registered with
    /// [`Self::note_config`] (the "Restored" outcome — a fresh pair on the
    /// previous settings, wired like a success) and reports the original
    /// failure. Runs on its own "core-restart" thread — the bounded joins
    /// can take up to 5 s and `Core::start` does DB work, so the outcome
    /// comes back through `on_done` instead of blocking the caller.
    pub fn restart(
        &self,
        cfg: CoreConfig,
        on_done: impl FnOnce(Result<(), CoreError>) + Send + 'static,
    ) {
        self.restart_then(cfg, |_core, _rt| (), on_done);
    }

    /// [`Self::restart`], then `before_startup` on the NEW `Core` before
    /// its startup thread spawns (P6-X63b). A Fast restore or import
    /// creates its wallet here, so the startup's Scan phase adopts it and
    /// takes the verified-Electrum fast path (`spv.rs`, the only place it
    /// lives): a wallet created after the startup had passed that phase
    /// would reach the steady pump's appear path, which scans P2P from
    /// the wallet's start. The closure runs on the core-restart thread
    /// with the slots still held (no call can slip in between) and the
    /// handle's runtime; its value comes back through `on_done`. It runs
    /// only when the NEW config started: a refused or failed restart
    /// drops it unrun (its captured secrets drop with it) and reports
    /// the restart's error. A panicking step reports `CoreError::Other`
    /// with the panic message, and the new pair is still installed and
    /// runs, as for any success (review C2).
    pub fn restart_then<T, F>(
        &self,
        cfg: CoreConfig,
        before_startup: F,
        on_done: impl FnOnce(Result<T, CoreError>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: FnOnce(&Core, &Runtime) -> T + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        // `on_done` must fire exactly once, whether the worker thread runs or
        // the spawn itself fails — park it where both paths can reach it.
        let report = Arc::new(Mutex::new(Some(on_done)));
        let report_thread = Arc::clone(&report);
        let spawn = std::thread::Builder::new()
            .name("core-restart".into())
            .spawn(move || {
                // The flag reports that the pair SWAPPED (a success or a
                // restored fallback): the caller re-wires the pump only in
                // that case, and only AFTER this closure returns — the
                // wiring's `subscribe()` reads the same core slot these
                // guards hold, so a re-wire inside would self-deadlock
                // (P5-FX-005 retry 2).
                let result: Result<(Result<T, CoreError>, bool), Box<dyn Any + Send>> =
                    catch_unwind(AssertUnwindSafe(|| {
                        // Lock order: core, then driver (the only order this
                        // module uses — no deadlock with `stop`). P6-A2j:
                        // the WRITE (the swap) — in-flight calls hold their
                        // read guards, so the swap waits for them, the same
                        // order as before when the single thread held the
                        // exclusive slot lock.
                        let mut core_slot = inner.core.write().unwrap_or_else(|p| p.into_inner());
                        let mut driver_slot =
                            inner.driver.write().unwrap_or_else(|p| p.into_inner());
                        let (core, driver) = match (core_slot.take(), driver_slot.take()) {
                            (Some(core), Some(driver)) => (core, driver),
                            (..) => return (Err(CoreError::NotStarted), false),
                        };
                        // P5-FX-005 (Fable 005 item 1): the fallback — the
                        // config this pair was started with — is what the
                        // driver restarts if the NEW config fails after the
                        // teardown. A pre-teardown refusal (a bad proxy)
                        // comes back with the OLD pair still running.
                        let fallback = inner
                            .last_config
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        let next_config = cfg.clone();
                        match LiveDriver::restart(driver, core, cfg, fallback.as_ref()) {
                            Ok((core, driver)) => {
                                // P5-A0-F2: a restarted Core must be a
                                // RUNNING driver. `src/main.rs` spawns the
                                // first Core's startup + steady-round
                                // threads once, at startup; the swap above
                                // yields a FRESH driver with none, so every
                                // later Core (Fast restore, a network
                                // change in Settings) would sit at the last
                                // seen tip with no P2P activity and never
                                // scan a wallet (P5-A2-E's live test saw
                                // exactly this). Respawn them here, at the
                                // CLI's steady cadence. (Spawn BEFORE the
                                // slot takes ownership: the spawners borrow
                                // the driver.)
                                // P6-X63b: the caller's step on the new
                                // Core runs first (a Fast restore's wallet
                                // must exist when the startup scans).
                                // Review C2: its own catch — both slots
                                // were taken above, so a panic unwinding
                                // to the outer catch would drop the new
                                // pair and leave the app with no Core.
                                let value = catch_unwind(AssertUnwindSafe(|| {
                                    before_startup(&core, &inner.runtime)
                                }))
                                .map_err(|payload| {
                                    let msg = panic_message(&payload);
                                    tracing::error!(
                                        "core handle: the restart step panicked: {msg}"
                                    );
                                    CoreError::Other(msg)
                                });
                                driver.spawn_startup();
                                driver.spawn_pump(PUMP_EVERY);
                                *core_slot = Some(core);
                                *driver_slot = Some(driver);
                                *inner
                                    .last_config
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner()) = Some(next_config);
                                (value, true)
                            }
                            Err(RestartError::Kept { pair: (core, driver), error }) => {
                                // Pre-teardown refusal (an unparseable
                                // proxy): the OLD pair still runs — its
                                // startup and pump threads were never
                                // stopped — so put it straight back and
                                // report the cause (the toast shows it).
                                *core_slot = Some(core);
                                *driver_slot = Some(driver);
                                (Err(error), false)
                            }
                            Err(RestartError::Restored { pair: (core, driver), error }) => {
                                // The new config died mid-start; the driver
                                // restarted the FALLBACK config — the app
                                // runs on the previous settings. Wire the
                                // fresh pair like a success (a fresh driver
                                // has no threads; the flag below makes the
                                // caller re-wire the pump against the new
                                // bus — Fable 003) and report the original
                                // failure.
                                driver.spawn_startup();
                                driver.spawn_pump(PUMP_EVERY);
                                *core_slot = Some(core);
                                *driver_slot = Some(driver);
                                let message = error.to_string();
                                (
                                    Err(CoreError::Other(
                                        crate::i18n::tr_args(
                                            "network change failed ({}); the wallet restarted on the previous network settings",
                                            &[&message],
                                        ),
                                    )),
                                    true,
                                )
                            }
                            Err(RestartError::Lost { new, old }) => {
                                // No pair survived (the slots stay empty —
                                // every later call reports NotStarted; the
                                // UI quits from here).
                                let old_part = match old {
                                    Some(o) => {
                                        let message = o.to_string();
                                        crate::i18n::tr_args(
                                            ", and the fallback restart failed too ({})",
                                            &[&message],
                                        )
                                    }
                                    None => String::new(),
                                };
                                let message = new.to_string();
                                (
                                    Err(CoreError::Other(
                                        crate::i18n::tr_args(
                                            "network change failed ({}){}: the wallet has no running core",
                                            &[&message, &old_part],
                                        ),
                                    )),
                                    false,
                                )
                            }
                        }
                    }));
                let (value, swapped) = match result {
                    Ok((value, swapped)) => (value, swapped),
                    Err(payload) => {
                        let msg = panic_message(&payload);
                        tracing::error!("core handle: restart panicked: {msg}");
                        (Err(CoreError::Other(msg)), false)
                    }
                };
                // Fable 003: the pump's wiring subscribes through
                // `subscribe()`, which locks the core slot — so it runs
                // HERE, after the slot guards above dropped (a re-wire inside
                // the closure would self-deadlock, P5-FX-005 retry 2). A
                // swapped pair (success or restored fallback) needs it
                // before `on_done`: the UI sees the snapshot when the
                // restart result lands. `Kept` never swapped (the old pair
                // keeps its pump); `Lost` leaves no Core to wire to.
                if swapped {
                    rewire_pump(&inner);
                }
                if let Some(cb) = report_thread
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    cb(value);
                }
            });
        if let Err(e) = spawn
            && let Some(cb) = report.lock().unwrap_or_else(|p| p.into_inner()).take()
        {
            let message = e.to_string();
            cb(Err(CoreError::Other(crate::i18n::tr_args(
                "failed to spawn the core-restart thread: {}",
                &[&message],
            ))));
        }
    }

    /// The driver's stop flag (P5-A0-3): setting it stops the driver —
    /// **not** how a restore/import cancel works anymore (P5-FX-004b:
    /// [`Self::cancel_scan`] pauses the scan and keeps the wallet; the
    /// stop flag stays the app-shutdown path). `None` once the driver is
    /// stopped.
    pub fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        // P6-A2j: the SWAP SLOT under a READ guard — an in-flight call never
        // delays it (only an active restart/stop swap does).
        self.inner
            .driver
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|d| d.stop_flag())
    }

    /// Pause the wallet scan (P5-FX-004b, Fable 004 item a — the owner D5):
    /// `LiveDriver::cancel_scan` stops the scan after its current batch —
    /// the wallet is KEPT, the driver keeps running, and nothing scans
    /// until [`Self::resume_scan`]. Never the driver's shutdown flag (a
    /// stopped driver cannot be resumed).
    ///
    /// P5-FX-004b requirement 4: queued on the command thread like
    /// [`Self::call`] — the caller only sends on the mpsc channel, so it
    /// never takes the core/driver slot locks that [`Self::restart`]
    /// holds across its bounded joins.
    pub fn cancel_scan(&self) {
        let inner = Arc::clone(&self.inner);
        if self
            .inner
            .cmd_tx
            .send(Cmd::Call(Box::new(move |_load| {
                let guard = inner.driver.read().unwrap_or_else(|p| p.into_inner());
                if let Some(d) = guard.as_ref() {
                    d.cancel_scan();
                }
            })))
            .is_err()
        {
            tracing::error!("cancel_scan: command thread gone");
        }
    }

    /// Resume a paused scan (the "Scan paused — Resume" banner's Resume,
    /// P5-FX-004b): `LiveDriver::resume_scan` — the scan continues from
    /// its persisted batch (P5-FX-004a). Same command-thread queueing as
    /// [`Self::cancel_scan`] (requirement 4).
    pub fn resume_scan(&self) {
        let inner = Arc::clone(&self.inner);
        if self
            .inner
            .cmd_tx
            .send(Cmd::Call(Box::new(move |_load| {
                let guard = inner.driver.read().unwrap_or_else(|p| p.into_inner());
                if let Some(d) = guard.as_ref() {
                    d.resume_scan();
                }
            })))
            .is_err()
        {
            tracing::error!("resume_scan: command thread gone");
        }
    }

    /// Whether the driver's scan is currently paused (test / UI
    /// convergence, P5-FX-004b): reported through `on_done` on the
    /// command thread. Reports `false` when there is no driver or the
    /// command thread is gone.
    pub fn scan_paused(&self, on_done: impl FnOnce(bool) + Send + 'static) {
        let inner = Arc::clone(&self.inner);
        if self
            .inner
            .cmd_tx
            .send(Cmd::Call(Box::new(move |load| {
                let guard = inner.driver.read().unwrap_or_else(|p| p.into_inner());
                let v = guard.as_ref().is_some_and(LiveDriver::scan_paused);
                drop(guard);
                on_done(v);
                // P6-X83: the lane stays counted busy through `on_done`.
                drop(load);
            })))
            .is_err()
        {
            // A dead command thread can never deliver the report; the
            // caller's convergence loop keeps polling (same contract as
            // [`Self::call`], whose send-error branch logs and drops).
            tracing::error!("scan_paused: command thread gone");
        }
    }

    /// Stop (PLAN §4.5): take the `Core` and the driver, drain the command
    /// queue, join the command thread (5 s bound, warn + detach past it),
    /// end the lane workers (each with the same bound), then
    /// [`LiveDriver::stop`] (bounded joins of the driver threads +
    /// `Core::shutdown`). Consumes the handle.
    ///
    /// P6-A2j: the swap is the WRITE on both slots — in-flight calls hold
    /// their read guards, so the take waits for them to finish (the same
    /// "in-flight calls finish first" order as before); a call dispatched
    /// meanwhile sees the empty slots and reports `NotStarted`.
    pub fn stop(self) {
        let inner = self.inner;
        let (core, driver) = {
            let mut core_slot = inner.core.write().unwrap_or_else(|p| p.into_inner());
            let mut driver_slot = inner.driver.write().unwrap_or_else(|p| p.into_inner());
            (core_slot.take(), driver_slot.take())
        };
        // Let in-flight calls finish, then end the command thread.
        let _ = inner.cmd_tx.send(Cmd::Done);
        if let Some(handle) = inner
            .cmd_thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            join_bounded(handle, "core-commands");
        }
        // P6-A2j: end the lane workers — each drains (its in-flight call, if
        // any, finishes first) and exits on the `Done` sentinel.
        if let Some(handles) = inner
            .lane_threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            for lane_tx in inner.lane_tx.iter() {
                let _ = lane_tx.send(LaneMsg::Done);
            }
            for (i, handle) in handles.into_iter().enumerate() {
                join_bounded(handle, &format!("core-lane-{i}"));
            }
        }
        if let (Some(core), Some(driver)) = (core, driver) {
            driver.stop(core);
        }
    }
}

/// The `call` body, on a lane worker (P6-A2j): take the `Core` under a READ
/// guard of the swap slot (other calls' reads share it; a restart/stop swap
/// waits for it), run the caller's closure (which does the `block_on`) on
/// the handle's shared runtime inside `catch_unwind(AssertUnwindSafe(..))`,
/// hand the value — or the panic as `CoreError::Other` — to `on_done`.
/// P6-X31: the call's [`LaneLoad`] counts the lane busy; P6-X83: it goes
/// only after `on_done` returned (also on its unwind).
fn run_call<T, F>(
    inner: &Arc<Inner>,
    f: F,
    on_done: impl FnOnce(Result<T, CoreError>),
    load: LaneLoad,
) where
    T: Send + 'static,
    F: FnOnce(&Core, &Runtime) -> T + Send,
{
    let result: Result<Result<T, CoreError>, Box<dyn Any + Send>> =
        catch_unwind(AssertUnwindSafe(|| {
            // P6-A2j: the READ guard — held for the call's duration. Reads
            // share, so a slow network call on another worker no longer
            // blocks this one (or `subscribe`/`stop_flag`).
            let guard = inner.core.read().unwrap_or_else(|p| p.into_inner());
            let core = guard.as_ref().ok_or(CoreError::NotStarted)?;
            // P6-A2i: the handle's one long-lived runtime — no per-call
            // build (a tokio `Runtime` is `Send + Sync`; the old comment's
            // `!Send` premise was wrong).
            let rt = &inner.runtime;
            Ok::<T, CoreError>(f(core, rt))
        }));
    match result {
        Ok(value) => on_done(value),
        Err(payload) => {
            let msg = panic_message(&payload);
            tracing::error!("core handle: call panicked: {msg}");
            on_done(Err(CoreError::Other(msg)));
        }
    }
    drop(load);
}

/// The handle's ONE long-lived small multi-threaded runtime (PLAN §4.5: it
/// drives `Core`'s `async fn`s only). P6-A2i: built once in
/// [`CoreHandle::new`] and kept in [`Inner`] — a tokio `Runtime` is
/// `Send + Sync`, so every call shares it (the old per-call build spawned
/// and joined two worker threads per call, snapshot and pure DB reads
/// included; the same shape `LiveDriver` keeps for its pump thread).
fn small_runtime() -> Result<Runtime, CoreError> {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| {
            let message = e.to_string();
            CoreError::Other(crate::i18n::tr_args(
                "failed to build the core tokio runtime: {}",
                &[&message],
            ))
        })
}

/// A dead event receiver (the no-`Core` fallback of [`CoreHandle::subscribe`]):
/// a channel whose sender is dropped, so `recv()` yields `Closed` at once.
fn dead_receiver() -> broadcast::Receiver<Event> {
    let (tx, rx) = broadcast::channel(1);
    drop(tx);
    rx
}

/// The panic payload as a user-safe message (`String` or `&str`; a bare
/// `panic!()` without a message gets the generic text).
fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "panicked (no message)".to_string()
    }
}

/// Join with the 5 s bound (the driver's `join_bounded` shape): poll
/// `is_finished`; past the bound, warn and detach.
fn join_bounded(handle: JoinHandle<()>, name: &str) {
    let started = Instant::now();
    while !handle.is_finished() {
        if started.elapsed() >= JOIN_BOUND {
            tracing::warn!(
                "core handle: the {name} thread did not join within {JOIN_BOUND:?}; detaching"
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

    fn loads(counts: &[usize]) -> Vec<Arc<AtomicUsize>> {
        counts
            .iter()
            .map(|c| Arc::new(AtomicUsize::new(*c)))
            .collect()
    }

    /// P6-X31-R (C5): a lane whose worker is gone reads load 0 for good.
    /// It is never picked, whatever the other lane's load or the turn; with
    /// no lane left there is no pick. Red without the `dead` check: the
    /// dead lane 0 is picked (load 0 < 3).
    #[test]
    fn a_dead_lane_is_never_picked() {
        let l = loads(&[0, 3]);
        for rr in 0..4 {
            assert_eq!(pick_lane(&l, &[true, false], rr), Some(1), "turn {rr}");
        }
        assert_eq!(pick_lane(&l, &[true, true], 0), None, "no lane left");
    }

    /// The live rule is unchanged: the least loaded lane, ties in turn.
    #[test]
    fn the_least_loaded_live_lane_is_picked_ties_in_turn() {
        let alive = [false, false];
        assert_eq!(pick_lane(&loads(&[2, 1]), &alive, 0), Some(1));
        assert_eq!(pick_lane(&loads(&[1, 2]), &alive, 1), Some(0));
        assert_eq!(pick_lane(&loads(&[1, 1]), &alive, 0), Some(0));
        assert_eq!(pick_lane(&loads(&[1, 1]), &alive, 1), Some(1));
    }
}
