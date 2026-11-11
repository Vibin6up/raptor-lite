//! View models (PLAN §7 rule 1): no business logic in the `.slint` files —
//! screens are layout + bindings, and formatting/state live here in Rust with
//! unit tests.
//!
//! The module map is one-to-one with the screens (P5-A1-2 decision 1):
//! `router` owns the back stack, `lock` owns the lock screen state, and every
//! other screen has a stub module its card will fill in. `AppVm` ties the
//! app-wide pieces together — the router stack, the toast queue and the
//! lock/auto-lock state — and `wire` hooks the app's globals to it.

pub mod about;
pub mod activity;
pub mod address_book;
pub mod asset_detail;
pub mod assets;
pub mod format;
pub mod futures;
pub mod home;
pub mod lock;
pub mod onboarding_create;
pub mod onboarding_import;
pub mod onboarding_restore;
pub mod onboarding_services;
pub mod receive;
pub mod router;
pub mod send;
pub mod send_review;
pub mod send_review_future;
pub mod settings;
pub mod settings_network;
pub mod settings_security;
pub mod tx_detail;

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use rl_core::api::{
    AssetBalance, CoreConfig, CoreError, CoreWarning, FutureLock, SecretString, TxDetail, TxSummary,
};
use rl_core::{Chain, Txid};
use slint::ComponentHandle;
use slint::SharedString;

use crate::config::GuiConfig;
use crate::core_handle::CoreHandle;
use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{
    Activity as ActivityGlobal, App, AutoLock, Futures as FuturesGlobal, Home as HomeGlobal,
    Lock as LockGlobal, Router as RouterGlobal, Settings as SettingsGlobal,
    SettingsNetwork as SettingsNetworkGlobal, Toasts, TxDetail as TxDetailGlobal,
};

/// The kind of a toast (decision 2: the queue carries info, success, warning
/// and error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToastKind {
    /// Neutral information (LowPeers, Message, confirmations like "Copied").
    Info,
    /// A confirmed action (a send accepted).
    Success,
    /// A degraded-but-working condition (a Rescan).
    Warning,
    /// Something failed (an ElectrumDisagreement).
    Error,
}

impl ToastKind {
    /// The UI discriminant (toast styling hook for later cards).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            ToastKind::Info => 0,
            ToastKind::Success => 1,
            ToastKind::Warning => 2,
            ToastKind::Error => 3,
        }
    }
}

/// One queued toast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// The kind (see [`ToastKind`]).
    pub kind: ToastKind,
    /// The user-facing message (user-safe — never a secret, PLAN §8).
    pub message: String,
    /// Sticky toasts stay on screen until the user dismisses them (Escape) or
    /// a newer toast pushes them; non-sticky ones auto-dismiss after 4 s.
    pub sticky: bool,
}

/// The toast queue (decision 2): one visible at a time; the rest wait.
#[derive(Default)]
pub struct ToastQueue {
    current: Option<Toast>,
    queued: VecDeque<Toast>,
}

impl ToastQueue {
    /// An empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a toast (it shows when nothing else is on screen).
    pub fn push(&mut self, toast: Toast) {
        self.queued.push_back(toast);
    }

    /// The toast currently on screen (one at a time).
    #[must_use]
    pub fn current(&self) -> Option<&Toast> {
        self.current.as_ref()
    }

    /// Promote the next queued toast if nothing is showing.
    ///
    /// Returns what is now on screen (possibly unchanged).
    #[must_use]
    pub fn promote(&mut self) -> Option<Toast> {
        if self.current.is_none() {
            self.current = self.queued.pop_front();
        }
        self.current().cloned()
    }

    /// Dismiss the on-screen toast (auto or manual) and promote the next.
    ///
    /// Returns the dismissed toast, if any.
    #[must_use]
    pub fn dismiss(&mut self) -> Option<Toast> {
        let gone = self.current.take();
        self.current = self.queued.pop_front();
        gone
    }

    /// How many toasts are pending or on screen.
    #[must_use]
    pub fn len(&self) -> usize {
        usize::from(self.current.is_some()) + self.queued.len()
    }

    /// Whether no toast is pending or on screen.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `Event::Warning` → toast (decision 2): `LowPeers` info, `Rescan` warning,
/// `ElectrumDisagreement` error (sticky until dismissed), `Message` info.
#[must_use]
pub fn warning_toast(w: &CoreWarning) -> Toast {
    match w {
        CoreWarning::LowPeers(n) => Toast {
            kind: ToastKind::Info,
            message: format!("Few peers connected ({n})"),
            sticky: false,
        },
        CoreWarning::Rescan(m) => Toast {
            kind: ToastKind::Warning,
            message: m.clone(),
            sticky: false,
        },
        CoreWarning::ElectrumDisagreement(m) => Toast {
            kind: ToastKind::Error,
            message: m.clone(),
            sticky: true,
        },
        CoreWarning::Message(m) => Toast {
            kind: ToastKind::Info,
            message: m.clone(),
            sticky: false,
        },
    }
}

/// A result from a `Core` call the VM fired; applied by [`AppVm::pump_results`].
#[derive(Debug)]
pub enum VmResult {
    /// The outcome of a `Core::unlock` attempt (the lock screen).
    Unlock(Result<(), CoreError>),
    /// `Core::lock` finished (auto-lock or a manual lock).
    Lock,
    /// One `Core::history` page landed (P5-B1-2): `asset_id` = `None` for the
    /// base/label views, `Some` for one held asset's history page.
    ActivityPage {
        /// The asset context the page was loaded under (`None` = base view).
        asset_id: Option<String>,
        /// The page's rows (Core orders them; the VM sorts + dedupes).
        rows: Vec<TxSummary>,
    },
    /// The activity aux fetch landed (P5-B1-2 decision 1): the futures locks
    /// (Futures filter + countdowns) and the held assets (Assets filter).
    ActivityAux {
        /// The futures locks (`Core::futures`).
        futures: Vec<FutureLock>,
        /// The held assets (`Core::assets`).
        assets: Vec<AssetBalance>,
    },
    /// An activity `Core` call failed on the command thread (one toast).
    ActivityError,
    /// The `Core::tx_detail` result landed (P5-B1-3): `None` = the ledger
    /// does not know the txid (the screen shows "not found").
    TxDetail {
        /// The detail, or `None` when the txid is unknown.
        detail: Option<TxDetail>,
    },
    /// The futures fetch landed (P5-B1-4): the ledger's future locks, the tip
    /// (the height-countdown reference) and each lock's creating-tx net (the
    /// incoming/outgoing split — a send, net < 0, is our own future send).
    Futures {
        /// The ledger's future locks (`Core::futures`).
        locks: Vec<FutureLock>,
        /// The current tip height (`Core::snapshot`; 0 = no tip seen yet).
        tip: u32,
        /// Each lock's creating-tx net (`Core::tx_detail` per lock); absent =
        /// the ledger does not know the txid → the row counts as incoming.
        nets: std::collections::HashMap<Txid, i64>,
    },
    /// A futures `Core` call died on the command thread (one toast).
    FuturesError,
    /// The settings currency persist landed (P5-B3-1 decision 2: the
    /// read-modify-write `Core::set_settings` of
    /// `ServicesSettings::fiat_currency`; a failure reverts the previous
    /// value and toasts).
    Currency(Result<(), CoreError>),
    /// The settings network save ran `CoreHandle::restart` (P5-B3-1
    /// decision 1): the new core comes up with the saved `CoreConfig`; the
    /// "Reconnecting…" line clears on the first `Sync` event (Fable 043).
    NetworkRestart(Result<(), CoreError>),
}

/// The app view model (P5-A1-2 decisions 1–3): the router stack, the toast
/// queue and the lock/auto-lock state. Everything here runs on the Slint
/// thread; `Core` calls go through [`CoreHandle`] (P5-A1-1) and their results
/// come back through a channel that [`AppVm::pump_results`] drains.
pub struct AppVm {
    app: Rc<App>,
    router: router::RouterVm,
    toasts: ToastQueue,
    lock: lock::LockVm,
    /// The home screen state (P5-B1-1): balances, sync pill, recent rows.
    home: home::HomeVm,
    /// The activity screen state (P5-B1-2): the paged history list, filters,
    /// futures countdowns and asset rows.
    activity: activity::ActivityVm,
    /// The tx detail screen state (P5-B1-3): the selected txid, the
    /// `Core::tx_detail` result, the tip and the gui.toml settings.
    tx_detail: tx_detail::TxDetailVm,
    /// The futures screen state (P5-B1-4): the ledger's future locks, the
    /// creating-tx nets (the incoming/outgoing split), the tip and the wall
    /// clock.
    futures: futures::FuturesVm,
    /// The settings screens' state (P5-B3-1): the currency picker, explorer
    /// links, the theme (the settings root) and the network & peers screen
    /// (peers line, SOCKS5, Electrum, the restart in flight).
    settings: settings::SettingsVm,
    /// The wallet handle (`None` in node-less UI tests).
    handle: Option<CoreHandle>,
    /// The idle limit from gui.toml's `auto_lock_minutes` (default 10).
    auto_lock: Duration,
    /// When the last user activity happened (button presses, typing, Escape).
    last_activity: Instant,
    results_tx: mpsc::Sender<VmResult>,
    results_rx: mpsc::Receiver<VmResult>,
}

/// Flatten [`CoreHandle::call`]'s double result: outer = command-thread
/// transport (panic → `CoreError::Other`), inner = the Core API result.
fn flatten_result(res: Result<Result<(), CoreError>, CoreError>) -> Result<(), CoreError> {
    match res {
        Ok(inner) => inner,
        Err(e) => Err(e),
    }
}

impl AppVm {
    /// Build the app VM.
    ///
    /// `initial` is the route shown at startup (a walletless start lands on
    /// onboarding; a locked wallet lands on the lock screen — main decides).
    /// `auto_lock` is the idle limit (zero disables auto-lock).
    #[must_use]
    pub fn new(
        app: Rc<App>,
        handle: Option<CoreHandle>,
        auto_lock: Duration,
        initial: Screen,
    ) -> Self {
        let (results_tx, results_rx) = mpsc::channel();
        Self {
            app,
            router: router::RouterVm::start(initial),
            toasts: ToastQueue::new(),
            lock: lock::LockVm::new(),
            home: home::HomeVm::new(),
            activity: activity::ActivityVm::new(),
            tx_detail: tx_detail::TxDetailVm::new(),
            futures: futures::FuturesVm::new(),
            settings: settings::SettingsVm::new(),
            handle,
            auto_lock,
            last_activity: Instant::now(),
            results_tx,
            results_rx,
        }
    }

    /// Sync every global once (call right after construction / wiring).
    pub fn start(&mut self) {
        self.sync_all();
    }

    /// The router (forward navigation is a screen's own action).
    pub fn navigate(&mut self, s: Screen) {
        self.router.navigate(s);
        self.note_activity();
        if s == Screen::Activity {
            // Entering the activity screen: plan its first page(s) and the
            // futures/assets aux fetch (P5-B1-2 decisions 1–3).
            self.enter_activity();
        }
        if s == Screen::Futures {
            // Entering the futures screen: fetch its locks (P5-B1-4).
            self.enter_futures();
        }
        self.sync_all();
    }

    /// Escape (decision 1 + 2 + 3, in priority order):
    ///
    /// 1. a toast is on screen → dismiss it (sticky included — the user
    ///    dismisses errors by hand);
    /// 2. the lock screen is shown → do nothing (it has no back; only a
    ///    correct unlock exits it — no modal dead-end AND no bypass);
    /// 3. otherwise → pop the back stack (a no-op at the root).
    pub fn escape(&mut self) {
        self.note_activity();
        if self.toasts.current().is_some() {
            let _ = self.toasts.dismiss();
            self.sync_all();
            return;
        }
        if self.router.current() == Screen::Lock {
            return;
        }
        if self.router.can_go_back() {
            let _ = self.router.go_back();
            self.sync_all();
        }
    }

    /// Record user activity (resets the auto-lock idle clock).
    pub fn note_activity(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Queue a toast (decision 2: one visible at a time; a new non-sticky
    /// toast displaces whatever is showing).
    pub fn push_toast(&mut self, t: Toast) {
        self.note_activity();
        if let Some(current) = self.toasts.current() {
            // A newer toast displaces the on-screen one (its remaining dwell
            // is simply dropped).
            let _ = current;
        }
        self.toasts.push(t);
        if self.toasts.current().is_none() {
            let _ = self.toasts.promote();
        }
        self.sync_toast();
    }

    /// Feed one pump flush: every `Warning` becomes a toast (in order), and
    /// the coalesced values feed the home screen (P5-B1-1 decision 3: the
    /// recent rows refresh on every `TxChanged`; the pill and balances on the
    /// latest `Sync` / `BalanceChanged`) AND the activity screen (P5-B1-2
    /// decision 3: one row upsert per `TxChanged`, never a whole-model
    /// rebuild; the global is written only while the screen is shown).
    pub fn handle_flush(&mut self, flush: &UiFlush) {
        for w in &flush.warnings {
            self.push_toast(warning_toast(w));
        }
        if !flush.is_empty() {
            self.home.apply_flush(flush);
            self.sync_home();
            self.activity.apply_flush(flush);
            if self.route() == Screen::Activity {
                self.sync_activity();
            }
            // The tx detail (P5-B1-3): the tip drives the "n of 6" line and a
            // `TxChanged` for the shown txid refreshes its badge.
            if let Some(t) = flush.tip {
                self.tx_detail.set_tip(t.height);
                // The futures countdowns count blocks from the confirming
                // block: the latest tip is their height reference (P5-B1-4).
                self.futures.set_tip(t.height);
            }
            for tx in &flush.txs {
                self.tx_detail.apply_tx(tx);
            }
            if self.route() == Screen::TxDetail {
                self.sync_tx_detail();
            }
            if self.route() == Screen::Futures {
                self.sync_futures();
            }
            // The settings screens (P5-B3-1): the peers line refreshes on
            // every `PeersChanged`, and the first `Sync` event after a
            // restart clears "Reconnecting…" (decision 1, Fable 043).
            self.settings.apply_flush(flush);
            if self.route() == Screen::Settings {
                self.sync_settings();
            }
            if self.route() == Screen::SettingsNetwork {
                self.sync_network();
            }
        }
    }

    /// The on-screen toast dismissed itself (the KitToast timer ran out).
    pub fn on_toast_dismissed(&mut self) {
        self.note_activity();
        let _ = self.toasts.dismiss();
        let _ = self.toasts.promote();
        self.sync_toast();
    }

    /// Show the lock screen (auto-lock fired, or a manual lock).
    ///
    /// Pushes `Lock` onto the stack (so a successful unlock pops back to
    /// exactly where you were), clears the outcome state and focuses the
    /// password field.
    pub fn show_lock(&mut self) {
        self.note_activity();
        if self.router.current() != Screen::Lock {
            self.router.navigate(Screen::Lock);
        }
        self.lock.begin_lock_screen();
        self.sync_all();
        self.app.invoke_focus_lock_field();
    }

    /// The Unlock button fired (pointer click, Space or Return): run
    /// `Core::unlock` with the field's password. The result lands in
    /// [`AppVm::pump_results`].
    pub fn request_unlock(&mut self) {
        self.note_activity();
        if self.lock.unlock_in_flight() {
            return; // the button is disabled anyway — belt and braces
        }
        let password = self.app.global::<LockGlobal>().get_password().to_string();
        self.lock.begin_unlock();
        self.sync_all();
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.unlock(SecretString::new(password))),
                    move |res| {
                        // `call` wraps the Core API result in a transport
                        // result; flatten (outer error wins nothing new).
                        let _ = tx.send(VmResult::Unlock(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::Unlock(Err(CoreError::NotStarted)));
            }
        }
    }

    /// Apply the pending `Core` results (drained; returns whether anything
    /// was applied). The real app calls it from the 200 ms tick
    /// ([`AppVm::on_auto_lock_tick`]); tests call it directly.
    #[must_use]
    pub fn pump_results(&mut self) -> bool {
        let mut any = false;
        while let Ok(r) = self.results_rx.try_recv() {
            any = true;
            match r {
                VmResult::Unlock(res) => {
                    let ok = self.lock.apply_unlock(res);
                    self.app
                        .global::<LockGlobal>()
                        .set_password(SharedString::new());
                    if ok {
                        // Back where you were (decision 3): pop the lock screen.
                        if self.router.can_go_back() {
                            let _ = self.router.go_back();
                        } else {
                            self.router.navigate(Screen::Home);
                        }
                    } else {
                        // Wrong password: the error shows, the field cleared
                        // above, focus stays in the field.
                        self.app.invoke_focus_lock_field();
                    }
                }
                VmResult::Lock => {
                    self.lock.apply_lock();
                    self.show_lock();
                }
                VmResult::ActivityPage { asset_id, rows } => {
                    self.apply_activity_page(asset_id, &rows);
                }
                VmResult::ActivityAux { futures, assets } => {
                    self.apply_aux(futures, assets);
                }
                VmResult::ActivityError => {
                    // A history/aux call died on the command thread: the page
                    // simply never lands (no progress → no more paging); the
                    // user sees one toast, not a crash and not a secret.
                    self.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: "Failed to load activity history".into(),
                        sticky: false,
                    });
                }
                VmResult::TxDetail { detail } => {
                    self.apply_tx_detail(detail);
                }
                VmResult::Futures { locks, tip, nets } => {
                    self.apply_futures(locks, tip, nets);
                }
                VmResult::FuturesError => {
                    // A futures call died on the command thread: the screen
                    // keeps its last rows (or stays empty); one toast.
                    self.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: "Failed to load futures locks".into(),
                        sticky: false,
                    });
                }
                VmResult::Currency(res) => {
                    // The currency persist landed (P5-B3-1 decision 2): a
                    // failure reverts the previous value (the VM does it)
                    // and toasts. (The sender already flattened the
                    // double result.)
                    if let Some(msg) = self.settings.settle_currency(&res) {
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: msg,
                            sticky: false,
                        });
                    }
                    self.sync_settings();
                }
                VmResult::NetworkRestart(res) => {
                    // The network save's restart landed (P5-B3-1 decision 1):
                    // `Ok` keeps "Reconnecting…" up (the next `Sync` flush
                    // clears it); `Err` drops it and toasts.
                    self.settings.apply_restart_result(&res);
                    if let Err(e) = &res {
                        self.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: format!("reconnect failed: {e}"),
                            sticky: false,
                        });
                    }
                    if self.route() == Screen::SettingsNetwork {
                        self.sync_network();
                    }
                }
            }
        }
        if any {
            self.sync_all();
        }
        any
    }

    /// An activity row was tapped (P5-B1-3): open the tx's detail — the load
    /// is issued on the command thread and the result lands through
    /// [`VmResult::TxDetail`] → [`Self::apply_tx_detail`]. A malformed hex
    /// (should not happen — the rows carry the VM's own display strings)
    /// simply does not navigate.
    pub fn open_tx_detail(&mut self, txid_hex: String) {
        self.note_activity();
        let Ok(txid) = Txid::from_display_hex(&txid_hex) else {
            return;
        };
        self.load_tx_detail(txid);
        self.router.navigate(Screen::TxDetail);
        self.sync_all();
    }

    /// Issue the `Core::tx_detail` fetch; the VM shows its loading state
    /// until the result lands. A `None` handle (node-less UI tests) issues
    /// nothing — those tests feed [`Self::apply_tx_detail`] directly.
    fn load_tx_detail(&mut self, txid: Txid) {
        self.tx_detail.open(txid);
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.tx_detail(txid)),
            move |res| {
                let _ = tx.send(VmResult::TxDetail {
                    detail: res.ok().flatten(),
                });
            },
        );
    }

    /// The `Core::tx_detail` result landed (the `VmResult::TxDetail` path;
    /// the node-less UI tests call this directly as their feed): apply it to
    /// the VM — `None` = unknown txid → "not found".
    pub fn apply_tx_detail(&mut self, detail: Option<TxDetail>) {
        self.tx_detail.apply(detail);
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
    }

    /// The screen's "Open in explorer" button (P5-B1-3 decision 2): open the
    /// URL in the system browser. A spawn failure toasts — the link never
    /// dies silently.
    pub fn on_explorer_clicked(&mut self) {
        self.note_activity();
        let url = self.tx_detail.view().explorer_url;
        if url.is_empty() {
            return;
        }
        if let Err(e) = tx_detail::open_in_browser(&url) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: format!("Could not open the explorer: {e}"),
                sticky: false,
            });
        }
    }

    /// The gui.toml settings the screens read (set by `main` from the loaded
    /// config): the wallet's chain (address display + explorer base) and
    /// whether history rows open explorer links (default off).
    pub fn set_gui_settings(&mut self, network: Chain, explorer_links: bool) {
        self.tx_detail.set_network(network);
        self.tx_detail.set_explorer_links(explorer_links);
        if self.route() == Screen::TxDetail {
            self.sync_tx_detail();
        }
    }

    /// One auto-lock tick (every `Theme.m-normal` = 200 ms): drain results,
    /// then, when the wallet is unlocked and idle past the limit, fire
    /// `Core::lock` (decision 3). A zero `auto_lock` disables the feature.
    pub fn on_auto_lock_tick(&mut self) {
        let _ = self.pump_results();
        if self.auto_lock.is_zero() || !self.lock.is_unlocked() {
            return;
        }
        if self.router.current() == Screen::Lock {
            return;
        }
        if self.last_activity.elapsed() >= self.auto_lock {
            self.note_activity(); // the lock screen counts as activity
            let tx = self.results_tx.clone();
            match &self.handle {
                Some(h) => {
                    let h = h.clone();
                    h.call(
                        move |core, rt| rt.block_on(core.lock()),
                        move |res| {
                            // Lock the UI only if the Core locked; a failed
                            // lock must not show the lock screen.
                            if res.is_ok() {
                                let _ = tx.send(VmResult::Lock);
                            }
                        },
                    );
                }
                None => {
                    let _ = tx.send(VmResult::Lock);
                }
            }
        }
    }

    /// The current route (for tests and shots).
    #[must_use]
    pub fn route(&self) -> Screen {
        self.router.current()
    }

    /// The wallet is unlocked (auto-lock only watches unlocked wallets).
    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.lock.is_unlocked()
    }

    /// A `Core::unlock` attempt is running (the Unlock button stays disabled).
    #[must_use]
    pub fn unlock_in_flight(&self) -> bool {
        self.lock.unlock_in_flight()
    }

    // ── Activity screen (P5-B1-2, PLAN §7.2) ──────────────────────────────────

    /// The screen was entered: make sure its current view gets its first
    /// page(s), fetch the futures/assets aux (the countdowns + the Assets
    /// filter) and sync. Idempotent — a re-entry with a loaded view only
    /// refreshes the aux (local wallet queries, never network).
    pub fn enter_activity(&mut self) {
        self.activity.enter();
        self.issue_aux();
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        self.sync_activity();
    }

    /// The screen's `filter-selected` callback (chip index 0–4): switch the
    /// view, re-plan its first page and sync.
    pub fn on_activity_filter(&mut self, d: i32) {
        self.note_activity();
        self.activity.set_filter(activity::Filter::from_ui(d));
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        self.sync_activity();
    }

    /// The screen's `label-changed` callback (the search text; "" clears back
    /// to the chip filter): switch to the label view, re-plan and sync.
    pub fn on_activity_label(&mut self, q: String) {
        self.note_activity();
        self.activity.set_label(q);
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        self.sync_activity();
    }

    /// The screen's `load-more-requested` callback (scrolled to the end):
    /// issue the next page for every view whose last page was full
    /// (decision 3: `to` = the oldest loaded timestamp, duplicates dropped in
    /// [`activity::ActivityVm::apply_page`]).
    pub fn on_activity_load_more(&mut self) {
        self.note_activity();
        let plan = self.activity.next_page_plan();
        for (ctx, to) in plan {
            self.issue_history(ctx, to);
        }
        self.sync_activity();
    }

    /// Apply one history page (the `VmResult::ActivityPage` path; the
    /// node-less UI tests call this directly as their page feed): the asset
    /// context by id (the VM keeps the display names; a short id covers an
    /// asset that left the held list mid-flight), dedupe against the loaded
    /// rows and sync while the screen is shown.
    pub fn apply_activity_page(&mut self, asset_id: Option<String>, rows: &[TxSummary]) {
        let ctx = match asset_id {
            Some(id) => Some(
                self.activity
                    .assets()
                    .iter()
                    .find(|a| a.asset_id == id)
                    .cloned()
                    .unwrap_or_else(|| activity::AssetRef::of_id(&id)),
            ),
            None => None,
        };
        self.activity.apply_page(ctx, rows);
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// Apply the activity aux result (`VmResult::ActivityAux`; the node-less
    /// tests call this directly as their seed): the futures locks + held
    /// assets, and — if the Assets view is waiting for its list — plan the
    /// per-asset pages now.
    pub fn apply_aux(&mut self, futures: Vec<FutureLock>, assets: Vec<AssetBalance>) {
        self.activity.set_futures(futures);
        self.activity.set_assets(assets);
        let plan = self.activity.first_page_plan();
        for ctx in plan {
            self.issue_history(ctx, None);
        }
        if self.route() == Screen::Activity {
            self.sync_activity();
        }
    }

    /// Issue one `Core::history` query on the command thread; the page lands
    /// through [`VmResult::ActivityPage`]. A `None` handle (node-less UI
    /// tests) issues nothing — those tests seed rows through
    /// [`Self::handle_flush`] / [`Self::apply_aux`].
    fn issue_history(&mut self, ctx: Option<activity::AssetRef>, to: Option<i64>) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let label = if self.activity.label().is_empty() {
            None
        } else {
            Some(self.activity.label().to_owned())
        };
        let query = activity::query_for(&ctx, label.as_deref(), to);
        let asset_id = ctx.map(|a| a.asset_id);
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| rt.block_on(core.history(query)),
            move |res| match res {
                Ok(rows) => {
                    let _ = tx.send(VmResult::ActivityPage { asset_id, rows });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::ActivityError);
                }
            },
        );
        self.activity.note_outgoing();
    }

    /// Fetch the activity aux (futures locks + held assets) on the command
    /// thread; the result lands through [`VmResult::ActivityAux`].
    fn issue_aux(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                let futures = rt.block_on(core.futures());
                let assets = rt.block_on(core.assets());
                (futures, assets)
            },
            move |res| match res {
                Ok((futures, assets)) => {
                    let _ = tx.send(VmResult::ActivityAux { futures, assets });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::ActivityError);
                }
            },
        );
    }

    // ── Futures screen (P5-B1-4, PLAN §7.2) ──────────────────────────────────

    /// The screen was entered: fetch the ledger's future locks (plus the tip
    /// and each lock's creating-tx net — the incoming/outgoing split) and
    /// sync. Idempotent — a re-entry refetches (local wallet queries, never
    /// network).
    pub fn enter_futures(&mut self) {
        self.issue_futures();
        self.sync_futures();
    }

    /// Apply the futures result (`VmResult::Futures`; the node-less UI tests
    /// call this directly as their seed): the locks, the tip and the
    /// creating-tx nets.
    pub fn apply_futures(
        &mut self,
        locks: Vec<FutureLock>,
        tip: u32,
        nets: std::collections::HashMap<Txid, i64>,
    ) {
        // 0 = no tip seen yet: keep the last real tip (a 0 would corrupt the
        // height countdown).
        if tip > 0 {
            self.futures.set_tip(tip);
        }
        self.futures.set_locks(locks, nets);
        if self.route() == Screen::Futures {
            self.sync_futures();
        }
    }

    /// The screen's wall-clock tick (the Timer fires while it is visible;
    /// decision 1): advance the time reference and re-sync the countdowns —
    /// only when the second actually changed and the screen is shown.
    pub fn on_futures_tick(&mut self) {
        if self.route() == Screen::Futures && self.futures.tick(home::unix_now()) {
            self.sync_futures();
        }
    }

    /// Issue the futures fetch on the command thread; the result lands
    /// through [`VmResult::Futures`]. A `None` handle (node-less UI tests)
    /// issues nothing — those tests seed rows through [`Self::apply_futures`].
    fn issue_futures(&mut self) {
        let Some(h) = self.handle.clone() else {
            return;
        };
        let tx = self.results_tx.clone();
        h.call(
            move |core, rt| {
                let locks = rt.block_on(core.futures());
                // `snapshot` is the cheap cached read (sync — no runtime hop).
                let tip = core.snapshot().tip_height;
                // The direction (decision 1): each lock's creating-tx net —
                // our own send (net < 0) is an outgoing lock we created;
                // anything else pays this wallet → incoming.
                let mut nets = std::collections::HashMap::new();
                for l in &locks {
                    if let Some(d) = rt.block_on(core.tx_detail(l.txid)) {
                        nets.insert(l.txid, d.summary.net_sats);
                    }
                }
                (locks, tip, nets)
            },
            move |res| match res {
                Ok((locks, tip, nets)) => {
                    let _ = tx.send(VmResult::Futures { locks, tip, nets });
                }
                Err(_) => {
                    let _ = tx.send(VmResult::FuturesError);
                }
            },
        );
    }

    // ── Settings screens (P5-B3-1, PLAN §7.2) ───────────────────────────────

    /// The loaded `gui.toml` handed over by `main` (the screens seed their
    /// fields from it; the settings saves write it back).
    pub fn apply_gui_config(&mut self, cfg: GuiConfig) {
        self.settings.apply_gui_config(cfg);
        if self.route() == Screen::Settings {
            self.sync_settings();
        }
        if self.route() == Screen::SettingsNetwork {
            self.sync_network();
        }
    }

    /// A currency chip fired (decision 2): the chip index is by definition
    /// in the fixed list; the persist is a read-modify-write of
    /// `Core::set_settings` on `ServicesSettings::fiat_currency`, and the
    /// result lands through [`VmResult::Currency`] (a failure reverts).
    /// An out-of-range choice changes nothing (the UI never sends one —
    /// the callback carries no argument, so the index comes from the
    /// `Settings` global the chip set before firing).
    pub fn on_currency_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_currency_choice();
        let Some(code) = settings::CURRENCIES.get(usize::try_from(i).unwrap_or(usize::MAX)) else {
            self.sync_settings();
            return;
        };
        let prev = match self.settings.propose_currency(code) {
            Some(prev) => prev,
            None => {
                // The VM refused it (the error shows under the chips).
                self.sync_settings();
                return;
            }
        };
        if let Some(h) = self.handle.clone() {
            self.settings.mark_currency_pending(prev);
            let tx = self.results_tx.clone();
            h.call(
                move |core, rt| match rt.block_on(core.settings()) {
                    Ok(mut s) => {
                        s.services.fiat_currency = code.to_string();
                        rt.block_on(core.set_settings(s))
                    }
                    Err(e) => Err(e),
                },
                move |res| {
                    let _ = tx.send(VmResult::Currency(flatten_result(res)));
                },
            );
        }
        self.sync_settings();
    }

    /// The explorer-links toggle changed (decision 2: persists to
    /// `gui.toml` at once; a write failure toasts and the toggle reverts —
    /// the VM keeps its last saved value on an `Err`).
    pub fn on_explorer_links(&mut self) {
        self.note_activity();
        let on = self.app.global::<SettingsGlobal>().get_explorer_links();
        if let Err(e) = self.settings.set_explorer_links(on) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: e.to_string(),
                sticky: false,
            });
        }
        self.sync_settings();
    }

    /// A theme row fired (decision 2: applied at once — the `Theme` global's
    /// `dark` flag follows `theme.is_dark()` on the sync; `gui.toml`
    /// persists the choice). An out-of-range index means light (the default
    /// — the UI never sends one; the choice comes from the `Settings`
    /// global the row set before firing).
    pub fn on_theme_selected(&mut self) {
        self.note_activity();
        let i = self.app.global::<SettingsGlobal>().get_theme_choice();
        let theme = settings::theme_from_choice(i);
        if let Err(e) = self.settings.set_theme(theme) {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: e.to_string(),
                sticky: false,
            });
        }
        self.sync_settings();
    }

    /// The SOCKS5 field edited (live validation; the error shows under the
    /// field as the user types).
    pub fn on_socks5_edited(&mut self) {
        self.note_activity();
        let v = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_socks5_value();
        self.settings.set_socks5(&v);
        self.sync_network();
    }

    /// The Electrum server field edited (live validation: comma-separated
    /// `host:port` entries).
    pub fn on_electrum_edited(&mut self) {
        self.note_activity();
        let v = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_electrum_value();
        self.settings.set_electrum_servers(&v);
        self.sync_network();
    }

    /// The Electrum toggle changed (mirrored; the save writes it).
    pub fn on_electrum_changed(&mut self) {
        self.note_activity();
        let on = self
            .app
            .global::<SettingsNetworkGlobal>()
            .get_electrum_enabled();
        self.settings.set_electrum_enabled(on);
        self.sync_network();
    }

    /// Save pressed on the network screen (decision 1): validate → write
    /// `gui.toml` → `CoreHandle::restart` with the new `CoreConfig`;
    /// "Reconnecting…" shows until the first `Sync` event after the restart
    /// (Fable 043). A validation refusal toasts and changes nothing; a
    /// `None` handle (node-less UI tests) records the config without
    /// restarting — the tests assert on `SettingsVm::restart_config`.
    pub fn on_save_network(&mut self) {
        self.note_activity();
        let cfg = match self.settings.save_network() {
            Ok(cfg) => cfg,
            Err(e) => {
                self.push_toast(Toast {
                    kind: ToastKind::Error,
                    message: e.to_string(),
                    sticky: false,
                });
                self.sync_network();
                return;
            }
        };
        self.sync_network();
        let Some(h) = self.handle.clone() else {
            // Node-less UI tests: there is no core to restart — the VM keeps
            // the config recorded (the test seam asserts on it) and
            // "Reconnecting…" up; the first `Sync` flush clears it, exactly
            // as the real restart does (Fable 043).
            return;
        };
        let tx = self.results_tx.clone();
        h.restart(cfg, move |res| {
            let _ = tx.send(VmResult::NetworkRestart(res));
        });
    }

    /// The `CoreConfig` the last network save handed to `CoreHandle::restart`
    /// (P5-B3-1 decision 1; `None` = no save yet — the node-less UI test
    /// seam, the real app asserts nothing against it).
    #[must_use]
    pub fn restart_config(&self) -> Option<&CoreConfig> {
        self.settings.restart_config()
    }

    /// Write the `Futures` global from the futures VM (P5-B1-4): the rows of
    /// both sections (only while its screen is shown, like activity).
    fn sync_futures(&mut self) {
        futures::sync_to_global(&self.app, &mut self.futures);
    }

    /// Write the `Settings` global from the settings VM (P5-B3-1): the
    /// currency picker choice + error, explorer links, the theme choice and
    /// the `Theme` global's `dark` flag (decision 2: applied at once).
    fn sync_settings(&self) {
        settings::sync_to_global(&self.app, &self.settings);
    }

    /// Write the `SettingsNetwork` global from the settings VM (P5-B3-1):
    /// the read-only peers line, the SOCKS5 field (+ error), Electrum
    /// (+ error) and the "Reconnecting…" state (decision 1).
    fn sync_network(&self) {
        settings::sync_network_to_global(&self.app, &self.settings);
    }

    /// Write every global from the VM state (route, can-go-back, lock, toast,
    /// home — and activity, but only while its screen is shown: formatting
    /// every visible row on an unrelated navigation would stall large
    /// histories).
    fn sync_all(&mut self) {
        self.app
            .global::<RouterGlobal>()
            .set_route(self.router.current() as i32);
        self.app
            .global::<RouterGlobal>()
            .set_can_go_back(self.router.can_go_back());
        let g = self.app.global::<LockGlobal>();
        g.set_error(self.lock.error().into());
        g.set_unlock_in_flight(self.lock.unlock_in_flight());
        self.sync_toast();
        self.sync_home();
        if self.router.current() == Screen::Activity {
            self.sync_activity();
        }
        if self.router.current() == Screen::TxDetail {
            self.sync_tx_detail();
        }
        if self.router.current() == Screen::Futures {
            self.sync_futures();
        }
        if self.router.current() == Screen::Settings {
            self.sync_settings();
        }
        if self.router.current() == Screen::SettingsNetwork {
            self.sync_network();
        }
    }

    /// Write the `Home` global from the home VM (P5-B1-1): the balances card,
    /// the fiat line, the sync pill and the recent-activity model.
    fn sync_home(&self) {
        home::sync_to_global(&self.app, &self.home, home::unix_now());
    }

    /// Write the `Activity` global from the activity VM (P5-B1-2): the rows
    /// model, the filter/search mirrors, the load-more guard and the
    /// first-sight note (PLAN §7.1).
    fn sync_activity(&mut self) {
        let now = home::unix_now();
        let note = self.activity.take_note(now);
        activity::sync_to_global(&self.app, &self.activity, now, note);
    }

    /// Write the `TxDetail` global from the tx detail VM (P5-B1-3): the badge
    /// and the "n of 6" line, the amount/time, the fee lines, the label, the
    /// input/output models and the explorer link.
    fn sync_tx_detail(&self) {
        tx_detail::sync_to_global(&self.app, &self.tx_detail);
    }

    /// Write the toast global: the message, and the dwell (sticky = never).
    fn sync_toast(&self) {
        match self.toasts.current() {
            Some(t) => {
                self.app
                    .set_toast_ticks(if t.sticky { i32::MAX } else { TOAST_TICKS });
                self.app.invoke_toast_show(t.message.as_str().into());
            }
            None => {
                self.app.invoke_toast_hide();
            }
        }
    }
}

/// Non-sticky toast dwell: 20 ticks × `Theme.m-normal` (200 ms) = 4 s
/// (decision 2). The `toast-ticks` property in ui/app.slint mirrors this.
const TOAST_TICKS: i32 = 20;

/// Hook the app's globals to the VM (main and the UI tests share this).
///
/// The closures capture only the shared VM — never the window — so the
/// callback table does not pin the app (cookbook pattern 3/4 wiring).
pub fn wire(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let v = vm.clone();
    app.global::<RouterGlobal>().on_escape(move || {
        with_vm(&v, |vm| vm.escape());
    });
    let v = vm.clone();
    app.global::<Toasts>().on_dismissed(move || {
        with_vm(&v, |vm| vm.on_toast_dismissed());
    });
    let v = vm.clone();
    app.global::<LockGlobal>().on_unlock_requested(move || {
        with_vm(&v, |vm| vm.request_unlock());
    });
    let v = vm.clone();
    app.global::<AutoLock>().on_tick(move || {
        with_vm(&v, |vm| vm.on_auto_lock_tick());
    });
    // Home Send / Receive (P5-B1-1 decision 5): forward navigation — the
    // screen's own action pushes the route (Escape pops back to Home).
    let v = vm.clone();
    app.global::<HomeGlobal>().on_send_requested(move || {
        with_vm(&v, |vm| vm.navigate(Screen::Send));
    });
    let v = vm.clone();
    app.global::<HomeGlobal>().on_receive_requested(move || {
        with_vm(&v, |vm| vm.navigate(Screen::Receive));
    });
    // Activity (P5-B1-2): the chips, the label search and the scroll-to-end
    // load-more all land here — every one re-plans paging in the VM.
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_filter_selected(move |d| {
        with_vm(&v, |vm| vm.on_activity_filter(d));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_label_changed(move |q| {
        with_vm(&v, |vm| vm.on_activity_label(q.to_string()));
    });
    let v = vm.clone();
    app.global::<ActivityGlobal>()
        .on_load_more_requested(move || {
            with_vm(&v, |vm| vm.on_activity_load_more());
        });
    // Tx detail (P5-B1-3): an activity row tap opens the tx (the VM issues
    // the `Core::tx_detail` fetch and pushes the route), and the screen's
    // "Open in explorer" button hands its URL to the system browser.
    let v = vm.clone();
    app.global::<ActivityGlobal>().on_row_clicked(move |txid| {
        with_vm(&v, |vm| vm.open_tx_detail(txid.to_string()));
    });
    let v = vm.clone();
    app.global::<TxDetailGlobal>().on_explorer_clicked(move || {
        with_vm(&v, |vm| vm.on_explorer_clicked());
    });
    let v = vm.clone();
    app.global::<FuturesGlobal>().on_ticked(move || {
        with_vm(&v, |vm| vm.on_futures_tick());
    });
    // Settings (P5-B3-1): the currency chips (persist through
    // `Core::set_settings`), the explorer-links toggle and the theme rows
    // (both persist to gui.toml at once).
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_currency_selected(move || {
            with_vm(&v, |vm| vm.on_currency_selected());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>()
        .on_explorer_links_changed(move || {
            with_vm(&v, |vm| vm.on_explorer_links());
        });
    let v = vm.clone();
    app.global::<SettingsGlobal>().on_theme_selected(move || {
        with_vm(&v, |vm| vm.on_theme_selected());
    });
    // Network & peers (P5-B3-1): the live field edits, the Electrum toggle
    // and save (validate → gui.toml → `CoreHandle::restart`).
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_socks5_edited(move || {
            with_vm(&v, |vm| vm.on_socks5_edited());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_electrum_edited(move || {
            with_vm(&v, |vm| vm.on_electrum_edited());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_electrum_changed(move || {
            with_vm(&v, |vm| vm.on_electrum_changed());
        });
    let v = vm.clone();
    app.global::<SettingsNetworkGlobal>()
        .on_save_network(move || {
            with_vm(&v, |vm| vm.on_save_network());
        });
}

/// Take the VM (poison recovery: a panicked holder is replaced, the state
/// lives in plain data — no locks across it) and run `f`.
fn with_vm(vm: &Rc<Mutex<AppVm>>, f: impl FnOnce(&mut AppVm)) {
    let mut guard = vm.lock().unwrap_or_else(|p| p.into_inner());
    f(&mut guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_toast_maps_every_variant() {
        let t = warning_toast(&CoreWarning::LowPeers(2));
        assert_eq!(t.kind, ToastKind::Info);
        assert!(!t.sticky);
        assert_eq!(t.message, "Few peers connected (2)");

        let t = warning_toast(&CoreWarning::Rescan(
            "re-scanned blocks 100..110".to_owned(),
        ));
        assert_eq!(t.kind, ToastKind::Warning);
        assert!(!t.sticky);
        assert_eq!(t.message, "re-scanned blocks 100..110");

        let t = warning_toast(&CoreWarning::ElectrumDisagreement(
            "electrum vs p2p mismatch".to_owned(),
        ));
        assert_eq!(t.kind, ToastKind::Error);
        assert!(t.sticky, "ElectrumDisagreement is sticky until dismissed");

        let t = warning_toast(&CoreWarning::Message("note".to_owned()));
        assert_eq!(t.kind, ToastKind::Info);
        assert!(!t.sticky);
        assert_eq!(t.message, "note");
    }

    #[test]
    fn toast_queue_one_visible_at_a_time() {
        let mut q = ToastQueue::new();
        assert!(q.is_empty());

        q.push(Toast {
            kind: ToastKind::Info,
            message: "a".into(),
            sticky: false,
        });
        q.push(Toast {
            kind: ToastKind::Error,
            message: "b".into(),
            sticky: true,
        });
        assert_eq!(q.len(), 2);
        assert!(q.current().is_none(), "nothing shows until promoted");

        assert_eq!(q.promote().map(|t| t.message.clone()), Some("a".to_owned()));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("a"));
        assert_eq!(q.len(), 2);

        assert_eq!(q.dismiss().map(|t| t.message.clone()), Some("a".to_owned()));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("b"));
        assert!(!q.is_empty());

        assert_eq!(q.dismiss().map(|t| t.message.clone()), Some("b".to_owned()));
        assert!(q.is_empty());
        assert_eq!(q.promote(), None);
    }

    #[test]
    fn sticky_toast_does_not_auto_promote_over_manual_dismissal_order() {
        // Sticky vs non-sticky ordering is pure queue discipline here: the
        // KIND decides dwell (the VM sets the ticks), the QUEUE decides order.
        let mut q = ToastQueue::new();
        q.push(Toast {
            kind: ToastKind::Error,
            message: "sticky".into(),
            sticky: true,
        });
        q.push(Toast {
            kind: ToastKind::Info,
            message: "plain".into(),
            sticky: false,
        });
        let _ = q.promote();
        // The sticky one is on screen; dismissing it manually promotes the next.
        assert_eq!(q.dismiss().map(|t| t.sticky), Some(true));
        assert_eq!(q.current().map(|t| t.message.as_str()), Some("plain"));
    }
}
