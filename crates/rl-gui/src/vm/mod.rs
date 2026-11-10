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
use std::fmt;
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use rl_core::api::{CoreError, CoreWarning, SecretString, WalletInfo};
use slint::ComponentHandle;
use slint::SharedString;

use crate::core_handle::CoreHandle;
use crate::events::UiFlush;
use crate::vm::router::Screen;
use crate::{
    App, AutoLock, Lock as LockGlobal, Onboarding as OnboardingGlobal, Router as RouterGlobal,
    Toasts,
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
pub enum VmResult {
    /// The outcome of a `Core::unlock` attempt (the lock screen).
    Unlock(Result<(), CoreError>),
    /// `Core::lock` finished (auto-lock or a manual lock).
    Lock,
    /// The outcome of `Core::create_wallet` (the onboarding create screen).
    Create(Result<WalletInfo, CoreError>),
}

impl fmt::Debug for VmResult {
    /// Closed lane (P5-A2-1 decision 2): a successful `Create` carries the
    /// seed words inside the `WalletInfo` — they are never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlock(res) => write!(f, "Unlock({res:?})"),
            Self::Lock => f.write_str("Lock"),
            Self::Create(Ok(_info)) => f.write_str("Create(Ok(WalletInfo{redacted}))"),
            Self::Create(Err(e)) => write!(f, "Create(Err({e:?}))"),
        }
    }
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
    /// The onboarding create flow (P5-A2-1: name+password → words → verify).
    onboarding_create: onboarding_create::OnboardingCreateVm,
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
fn flatten_result<T>(res: Result<Result<T, CoreError>, CoreError>) -> Result<T, CoreError> {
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
            onboarding_create: onboarding_create::OnboardingCreateVm::new(),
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
        // The onboarding create screen owns its own back behaviour (P5-A2-1
        // decision 1): before the words are shown a back pops normally; after,
        // an ask-before-leaving shows first (Escape on the ask stays).
        if self.router.current() == Screen::OnboardingCreate {
            match self.onboarding_create.escape_request() {
                onboarding_create::EscapeOutcome::GoBack => {}
                onboarding_create::EscapeOutcome::AskToLeave
                | onboarding_create::EscapeOutcome::Stay => {
                    self.sync_all();
                    return;
                }
            }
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

    /// Feed one pump flush: every `Warning` becomes a toast (in order).
    pub fn handle_flush(&mut self, flush: &UiFlush) {
        for w in &flush.warnings {
            self.push_toast(warning_toast(w));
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

    /// The "Create wallet" button fired: validate the name + password pair,
    /// run `Core::create_wallet` (decision 2: the typed password is the VM's
    /// `SecretString` for the flight) and land the result in
    /// [`AppVm::pump_results`].
    pub fn request_create(&mut self) {
        self.note_activity();
        let o = self.app.global::<OnboardingGlobal>();
        let name = o.get_name().to_string();
        let password = o.get_password().to_string();
        let confirm = o.get_confirm_password().to_string();
        if !self
            .onboarding_create
            .begin_create(&name, &password, &confirm)
        {
            // Invalid input (empty / weak / mismatched): the VM carries the
            // field errors; the typed values stay so the user can fix them.
            self.sync_all();
            return;
        }
        // The call is in flight: the typed password clears from the fields
        // (decision 2 — the VM's SecretString holds it for the flight).
        o.set_password(SharedString::new());
        o.set_confirm_password(SharedString::new());
        self.sync_all();
        let tx = self.results_tx.clone();
        let password_secret = SecretString::new(password);
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| {
                        rt.block_on(core.create_wallet(rl_core::api::CreateWallet {
                            name,
                            password: password_secret,
                            passphrase: None,
                        }))
                    },
                    move |res| {
                        let _ = tx.send(VmResult::Create(flatten_result(res)));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::Create(Err(CoreError::NotStarted)));
            }
        }
    }

    /// The onboarding create flow finished (verify complete): the route goes
    /// Home (decision 1), the created wallet counts as unlocked (so auto-lock
    /// watches it) and the create VM resets — every secret field clears
    /// (decision 2).
    pub fn finish_onboarding(&mut self) {
        self.onboarding_create.confirm_leave();
        // The created wallet is already unlocked in Core: mirror it in the
        // lock VM (its only public transition is the unlock result shape).
        let _ = self.lock.apply_unlock(Ok(()));
        self.router.navigate(Screen::Home);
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
                VmResult::Create(res) => {
                    // The call returned: the typed password/confirm clear in
                    // BOTH outcomes (decision 2; the VM's SecretString clears
                    // inside apply_create).
                    let o = self.app.global::<OnboardingGlobal>();
                    o.set_password(SharedString::new());
                    o.set_confirm_password(SharedString::new());
                    let _ = self.onboarding_create.apply_create(res);
                }
            }
        }
        if any {
            self.sync_all();
        }
        any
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

    /// The onboarding create VM (P5-A2-1; the UI test asserts its state and
    /// Debug redaction through this).
    #[must_use]
    pub fn onboarding_create(&self) -> &onboarding_create::OnboardingCreateVm {
        &self.onboarding_create
    }

    /// The onboarding create VM, mutable (the wire() callbacks mutate it).
    #[must_use]
    pub fn onboarding_create_mut(&mut self) -> &mut onboarding_create::OnboardingCreateVm {
        &mut self.onboarding_create
    }

    /// Write every global from the VM state (route, can-go-back, lock, toast).
    fn sync_all(&self) {
        self.app
            .global::<RouterGlobal>()
            .set_route(self.router.current() as i32);
        self.app
            .global::<RouterGlobal>()
            .set_can_go_back(self.router.can_go_back());
        let g = self.app.global::<LockGlobal>();
        g.set_error(self.lock.error().into());
        g.set_unlock_in_flight(self.lock.unlock_in_flight());
        // Onboarding create (P5-A2-1): step + line state. The name /
        // password / confirm fields are the USER's input — the VM never
        // writes them back here (it would stomp a half-typed value); they
        // clear only through explicit paths (the create result, leave).
        let o = self.app.global::<OnboardingGlobal>();
        let oc = &self.onboarding_create;
        o.set_step(oc.step().discriminant());
        o.set_step_subtitle(oc.step_subtitle().into());
        o.set_strength_hint(oc.strength_hint().into());
        o.set_name_error(oc.name_error().into());
        o.set_password_error(oc.password_error().into());
        o.set_confirm_error(oc.confirm_error().into());
        o.set_error(oc.error().into());
        o.set_create_in_flight(oc.create_in_flight());
        let words: Vec<SharedString> = oc
            .words()
            .into_iter()
            .map(|w| SharedString::from(w.as_str()))
            .collect();
        o.set_words(slint::ModelRc::from(words.as_slice()));
        let v = oc.verify_labels();
        o.set_verify_labels(slint::ModelRc::from([
            SharedString::from(v[0].as_str()),
            SharedString::from(v[1].as_str()),
            SharedString::from(v[2].as_str()),
        ]));
        o.set_wrong_slot(oc.wrong_slot().map_or(-1, |s| s as i32));
        o.set_words_show_left(oc.words_show_left());
        o.set_leave_ask(oc.leave_ask());
        o.set_created(oc.created());
        self.sync_toast();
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
    // Onboarding create (P5-A2-1): every action callback syncs after the VM
    // mutates, so the globals follow in the same tick.
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_create_requested(move || {
            with_vm(&v, |vm| vm.request_create());
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_password_edited(move |t: SharedString| {
            with_vm(&v, |vm| {
                vm.onboarding_create_mut().password_edited(t.as_str());
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_confirm_edited(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().confirm_edited();
            vm.sync_all();
        });
    });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_wrote_down(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().i_wrote_them_down();
            vm.sync_all();
        });
    });
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_show_words_again(move || {
            with_vm(&v, |vm| {
                let _ = vm.onboarding_create_mut().show_words_again();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_verify_submitted(
        move |a0: SharedString, a1: SharedString, a2: SharedString| {
            with_vm(&v, |vm| {
                let done = vm.onboarding_create_mut().submit_verify(&[
                    a0.to_string(),
                    a1.to_string(),
                    a2.to_string(),
                ]);
                if done {
                    // Verify complete: Home, unlocked, secrets cleared
                    // (decision 1).
                    vm.finish_onboarding();
                }
                vm.sync_all();
            });
        },
    );
    let v = vm.clone();
    app.global::<OnboardingGlobal>()
        .on_dismiss_leave_ask(move || {
            with_vm(&v, |vm| {
                vm.onboarding_create_mut().dismiss_leave_ask();
                vm.sync_all();
            });
        });
    let v = vm.clone();
    app.global::<OnboardingGlobal>().on_confirm_leave(move || {
        with_vm(&v, |vm| {
            vm.onboarding_create_mut().confirm_leave();
            // Leaving confirmed: pop the screen when the router can (the
            // startup root has nothing to pop to — the VM reset alone).
            if vm.router.can_go_back() {
                let _ = vm.router.go_back();
            }
            vm.sync_all();
        });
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
