//! The spending window on the review sheet and in the lock tooltip (P6-V19b,
//! findings 011 cards 4-6 and 066 card 5; lock-2fa spec §1, §5 V19).
//!
//! Core's [`LockStatus`] is the only source. The app VM reads it through
//! the review door ([`ReviewDoor::lock_status`]) when the Send form or a
//! review sheet opens, when the lock tooltip appears, when the local
//! countdown reaches zero and when Core refuses a confirm for the window.
//! Between reads it keeps a local deadline from `spend_secs_left` (the
//! spec's "keeps a local deadline … never decides 'needs a code' from its
//! own flag"); `Core::confirm_unlocked` still has the last word.
//!
//! P6-V47: the Tools page's consolidation review sheet follows the same
//! state (`AppVm::tools_follow_spend`): the same three modes, the same row
//! text, read when it opens and re-read when Core refuses its confirm for
//! the window.
//!
//! - **The review sheet** ([`SheetAuth`]): the window open, or "Ask again
//!   before sending" off ⇒ the row "Unlocked mm:ss" and Lock now (window
//!   time, or the idle time left with the switch off) and Confirm calls
//!   `confirm_unlocked`; the window closed ⇒ the code box (2FA on) or the
//!   password box (2FA off). No status read yet (or a door that has none)
//!   ⇒ the password box and the legacy `Core::confirm(draft, password)`,
//!   exactly as before this card.
//! - **The lock tooltip** (`TopStrip.lock-detail`): "Locks in 12:40 ·
//!   Sending open for 3:10", "… · Sending needs your code", "… · Sending
//!   needs your password", or "Locks in 12:40" with the switch off.
//!
//! Both texts are pushed from the 200 ms tick only while the tooltip or
//! the sheet's row shows, and written only when they change — once a
//! second. Hovering is not activity (V34's rule): the tooltip handler
//! never touches the idle clock.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rl_core::api::{CoreError, LockStatus};
use slint::{ComponentHandle, SharedString};

use super::router::Screen;
use super::send::{self, ReviewDoor, ReviewVm};
use super::{AppVm, VmResult};
use crate::{SendReview, TopStrip as TopStripGlobal};

/// What the review sheet's Confirm needs (decided from Core's lock status
/// only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SheetAuth {
    /// The password box: two-step unlock off and the window closed — or no
    /// status read yet. Confirm is the legacy `Core::confirm(draft,
    /// password)` (it opens the window on a wallet without 2FA).
    #[default]
    Password,
    /// The code box: two-step unlock on and the window closed. Confirm is
    /// `open_spending_window(Code)` then `confirm_unlocked`.
    Code,
    /// The row "Unlocked mm:ss · Lock now": the window is open, or "Ask
    /// again before sending" is off. Confirm is `confirm_unlocked`.
    Unlocked,
}

/// The sending half of the lock tooltip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sending {
    /// No status read yet, or the wallet is locked: no sending half.
    Unknown,
    /// "Ask again before sending" is off: there is no window.
    Off,
    /// The window is open with this many seconds left.
    Open(u64),
    /// The window is closed and two-step unlock is on.
    NeedsCode,
    /// The window is closed and two-step unlock is off.
    NeedsPassword,
}

/// `m:ss` ("12:40", "3:10", "0:05"); the 60-minute auto-lock cap keeps it
/// under an hour.
#[must_use]
pub fn mmss(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Whole seconds, rounded up: a countdown never shows 0:00 while time is
/// left.
#[must_use]
pub fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// The lock tooltip's line (spec §5 V19): the idle countdown, then the
/// sending half after " · ". `locks_in` is `None` only with auto-lock off
/// (tests); "" = the button's plain state line.
#[must_use]
pub fn lock_detail(locks_in: Option<u64>, sending: Sending) -> String {
    let locks = locks_in.map(|s| crate::i18n::tr_args("Locks in {}", &[&mmss(s)]));
    let send = match sending {
        Sending::Open(s) => Some(crate::i18n::tr_args("Sending open for {}", &[&mmss(s)])),
        Sending::NeedsCode => Some(crate::i18n::tr("Sending needs your code").into_owned()),
        Sending::NeedsPassword => Some(crate::i18n::tr("Sending needs your password").into_owned()),
        Sending::Off | Sending::Unknown => None,
    };
    match (locks, send) {
        (Some(l), Some(s)) => crate::i18n::tr_args("{} · {}", &[&l, &s]),
        (Some(l), None) => l,
        (None, Some(s)) => s,
        (None, None) => String::new(),
    }
}

/// The review sheet's row text: "Unlocked 3:10" (the window time, or the
/// idle time left with the switch off); "Unlocked" with auto-lock off.
#[must_use]
pub fn unlocked_text(secs: Option<u64>) -> String {
    secs.map_or_else(
        || crate::i18n::tr("Unlocked").into_owned(),
        |s| crate::i18n::tr_args("Unlocked {}", &[&mmss(s)]),
    )
}

/// The app VM's spending-window state: Core's last lock status, when it
/// was read (the local deadline), and what is on screen.
#[derive(Default)]
pub struct SpendWindowVm {
    /// Core's last answer (`None` = not read yet, forgotten at a lock, or
    /// a door without the call).
    status: Option<LockStatus>,
    /// When `status` was read: `spend_secs_left` counts from here.
    read_at: Option<Instant>,
    /// A `lock_status` read is on the command thread.
    asking: bool,
    /// The lock tooltip is on screen (hover or keyboard focus, after its
    /// delay).
    tooltip_showing: bool,
    /// The review door (Core's `lock_status`) and the shared review VM —
    /// bound by `wire_send`.
    door: Option<Arc<dyn ReviewDoor>>,
    review: Option<Arc<Mutex<ReviewVm>>>,
    /// The texts last written (each is written only when it changes).
    detail_pushed: String,
    row_pushed: String,
    /// Text writes this run (a test hook: nothing is written while neither
    /// the tooltip nor the row shows).
    writes: u64,
}

impl SpendWindowVm {
    /// Core's answer landed (`Err` = the door has no status: the legacy
    /// password box).
    pub fn apply_status(&mut self, res: Result<LockStatus, CoreError>, now: Instant) {
        self.asking = false;
        match res {
            Ok(st) => {
                self.status = Some(st);
                self.read_at = Some(now);
            }
            Err(_) => {
                self.status = None;
                self.read_at = None;
            }
        }
    }

    /// The wallet locked: Core closed the window and dropped its drafts;
    /// the next read starts afresh.
    pub fn forget(&mut self) {
        self.status = None;
        self.read_at = None;
        self.tooltip_showing = false;
    }

    /// Core refused a confirm for the window (`SpendingWindowClosed`) or
    /// asked for the code (`SecondFactorRequired`): the window is closed
    /// whatever the local deadline said, until the re-read lands.
    pub fn window_shut(&mut self, code_required: bool) {
        let st = self.status.get_or_insert(LockStatus {
            exists: true,
            unlocked: true,
            ..LockStatus::default()
        });
        st.spend_secs_left = None;
        st.ask_again = true;
        if code_required {
            st.second_factor = true;
        }
    }

    /// Seconds left in the window by the local deadline (`None` = closed or
    /// no window).
    fn window_left(&self, now: Instant) -> Option<u64> {
        let secs = self.status?.spend_secs_left?;
        let deadline = self.read_at? + Duration::from_secs(u64::from(secs));
        let left = ceil_secs(deadline.saturating_duration_since(now));
        (left > 0).then_some(left)
    }

    /// The window's local countdown reached zero (Core said it was open):
    /// time to ask Core again.
    fn ran_out(&self, now: Instant) -> bool {
        self.status
            .is_some_and(|st| st.spend_secs_left.is_some_and(|s| s > 0))
            && self.window_left(now).is_none()
    }

    /// The sending half of the tooltip at `now`.
    #[must_use]
    pub fn sending(&self, now: Instant) -> Sending {
        let Some(st) = self.status else {
            return Sending::Unknown;
        };
        if !st.unlocked {
            return Sending::Unknown;
        }
        if !st.ask_again {
            return Sending::Off;
        }
        if let Some(left) = self.window_left(now) {
            return Sending::Open(left);
        }
        if st.second_factor {
            Sending::NeedsCode
        } else {
            Sending::NeedsPassword
        }
    }

    /// What the review sheet's Confirm needs at `now`.
    #[must_use]
    pub fn sheet_auth(&self, now: Instant) -> SheetAuth {
        match self.sending(now) {
            Sending::Off | Sending::Open(_) => SheetAuth::Unlocked,
            Sending::NeedsCode => SheetAuth::Code,
            Sending::NeedsPassword | Sending::Unknown => SheetAuth::Password,
        }
    }

    /// Two-step unlock is on (Core's last answer).
    fn second_factor(&self) -> bool {
        self.status.is_some_and(|st| st.second_factor)
    }
}

impl AppVm {
    /// Bind the review door and the shared review VM (`wire_send`): the
    /// sheet's status reads go through the same door as its confirm.
    pub fn set_spend_door(&mut self, door: Arc<dyn ReviewDoor>, review: Arc<Mutex<ReviewVm>>) {
        self.spend.door = Some(door);
        self.spend.review = Some(review);
    }

    /// Ask Core for its lock status (one read at a time); the answer lands
    /// as [`VmResult::SpendStatus`]. No-op without a door.
    pub(super) fn request_spend_status(&mut self) {
        if self.spend.asking {
            return;
        }
        let Some(door) = self.spend.door.clone() else {
            return;
        };
        self.spend.asking = true;
        let tx = self.results_tx.clone();
        door.lock_status(Box::new(move |res| {
            let _ = tx.send(VmResult::SpendStatus(res));
        }));
    }

    /// [`VmResult::SpendStatus`]: Core's answer landed — the sheet and the
    /// tooltip follow it at once.
    pub(super) fn apply_spend_status(&mut self, res: Result<LockStatus, CoreError>) {
        if !self.lock.is_unlocked() {
            // A read that landed after a lock: Core closed the window.
            self.spend.asking = false;
            return;
        }
        let now = Instant::now();
        self.spend.apply_status(res, now);
        self.push_spend(now, SystemTime::now());
    }

    /// [`VmResult::SpendWindowShut`]: a confirm was refused for the window
    /// (or for the code). The box shows at once and the status is read
    /// again (a read already in flight may predate the refusal).
    pub(super) fn spend_window_shut(&mut self, code_required: bool) {
        self.spend.window_shut(code_required);
        self.spend.asking = false;
        self.request_spend_status();
        self.push_spend(Instant::now(), SystemTime::now());
    }

    /// The lock covers the app (`show_lock`): an open review sheet is
    /// cancelled — with no password on it, the first click after an unlock
    /// could otherwise be Confirm (finding 011) — and the window state is
    /// forgotten (Core closed it). The tooltip falls back to its plain state
    /// line ("Wallet locked") and the next texts are written afresh.
    /// P6-X21: a sheet whose Confirm is still in flight goes too, but the
    /// send forms stay frozen until that send lands (`send_sheet_cancelled`).
    pub(super) fn spend_on_lock(&mut self) {
        if Self::sheet_route(self.router.current()) {
            self.send_sheet_cancelled();
        }
        self.spend.forget();
        if !self.spend.detail_pushed.is_empty() {
            self.app
                .global::<TopStripGlobal>()
                .set_lock_detail(SharedString::new());
            self.spend.detail_pushed.clear();
        }
        self.spend.row_pushed.clear();
    }

    /// The Send form or a review sheet opened (`enter_send`,
    /// `send_sheet_opened`, an asset draft): the sheet takes the mode Core
    /// last reported at once, and a fresh read goes out (an unlocked wallet
    /// only — a locked one has no window).
    pub(super) fn spend_sheet_opened(&mut self) {
        if !self.lock.is_unlocked() {
            return;
        }
        self.request_spend_status();
        self.push_spend(Instant::now(), SystemTime::now());
    }

    /// The sheet's "Lock now": the draft is cancelled (back to the form)
    /// and the wallet locks through the lock button's path.
    pub fn sheet_lock_now(&mut self) {
        if Self::sheet_route(self.router.current()) {
            self.send_sheet_cancelled();
        }
        self.lock_pressed();
    }

    /// The lock tooltip appeared or went (`TopStrip.lock-tooltip-changed`).
    /// Not activity: hovering never keeps the wallet unlocked.
    pub fn lock_tooltip_changed(&mut self, showing: bool) {
        self.spend.tooltip_showing = showing;
        if showing && self.lock.is_unlocked() {
            self.request_spend_status();
            self.push_spend(Instant::now(), SystemTime::now());
        }
    }

    /// One tick (from [`AppVm::on_auto_lock_tick_at`]): only while the
    /// tooltip or the sheet's row shows (P6-V47: the Tools review sheet's
    /// row too), the texts follow the clocks, and a window whose countdown
    /// reached zero is read again.
    pub(super) fn spend_tick(&mut self, now: Instant, now_wall: SystemTime) {
        if !self.spend.tooltip_showing && !self.sheet_row_shown() && !self.tools_row_shown() {
            return;
        }
        if self.spend.ran_out(now) {
            self.request_spend_status();
        }
        self.push_spend(now, now_wall);
    }

    /// Text writes so far (a test hook: the texts are written only while
    /// the tooltip or the sheet's row shows, and only when they change).
    #[must_use]
    pub fn spend_text_writes(&self) -> u64 {
        self.spend.writes
    }

    /// The idle clock's last activity at chosen instants (the clock seam
    /// the countdown tests drive, like [`AppVm::on_auto_lock_tick_at`]).
    pub fn set_last_activity_at(&mut self, at: Instant, at_wall: SystemTime) {
        self.last_activity = at;
        self.last_activity_wall = at_wall;
    }

    /// A send review sheet route (plain or future).
    fn sheet_route(s: Screen) -> bool {
        matches!(s, Screen::SendReview | Screen::SendReviewFuture)
    }

    /// The review sheet shows its "Unlocked" row.
    fn sheet_row_shown(&self) -> bool {
        Self::sheet_route(self.router.current())
            && self.spend.review.as_ref().is_some_and(|r| {
                r.lock().unwrap_or_else(|p| p.into_inner()).auth() == SheetAuth::Unlocked
            })
    }

    /// Seconds until auto-lock (the same two clocks as the idle timer);
    /// `None` with auto-lock off.
    fn idle_left(&self, now: Instant, now_wall: SystemTime) -> Option<u64> {
        if self.auto_lock.is_zero() {
            return None;
        }
        let mono = now.saturating_duration_since(self.last_activity);
        let wall = now_wall
            .duration_since(self.last_activity_wall)
            .unwrap_or(Duration::ZERO);
        Some(ceil_secs(self.auto_lock.saturating_sub(mono.max(wall))))
    }

    /// Write the tooltip line (while it shows) and the sheet's mode and row
    /// (while a sheet shows), each only when it changed.
    fn push_spend(&mut self, now: Instant, now_wall: SystemTime) {
        if !self.lock.is_unlocked() || self.router.current() == Screen::Lock {
            return;
        }
        let idle = self.idle_left(now, now_wall);
        let sending = self.spend.sending(now);
        if self.spend.tooltip_showing {
            let text = lock_detail(idle, sending);
            if text != self.spend.detail_pushed {
                self.app
                    .global::<TopStripGlobal>()
                    .set_lock_detail(SharedString::from(text.as_str()));
                self.spend.detail_pushed = text;
                self.spend.writes += 1;
            }
        }
        // P6-V47: the Tools review sheet asks for what the Send sheet asks
        // for — the same mode, the same row text.
        if self.router.current() == Screen::Tools {
            let secs = match sending {
                Sending::Open(left) => Some(left),
                _ => idle,
            };
            let auth = self.spend.sheet_auth(now);
            let second_factor = self.spend.second_factor();
            self.tools_follow_spend(auth, second_factor, unlocked_text(secs));
            return;
        }
        if !Self::sheet_route(self.router.current()) {
            return;
        }
        let Some(review) = self.spend.review.clone() else {
            return;
        };
        let auth = self.spend.sheet_auth(now);
        {
            let mut rg = review.lock().unwrap_or_else(|p| p.into_inner());
            // A confirm in flight keeps its mode (a send that began inside
            // the window finishes — Core checks it once, before signing).
            if !rg.confirming() && rg.auth() != auth {
                rg.set_auth(auth, self.spend.second_factor());
                send::sync_review(&self.app, &mut rg);
            }
            if rg.auth() != SheetAuth::Unlocked {
                return;
            }
        }
        let secs = match sending {
            Sending::Open(left) => Some(left),
            _ => idle,
        };
        let text = unlocked_text(secs);
        if text != self.spend.row_pushed {
            self.app
                .global::<SendReview>()
                .set_unlocked_text(SharedString::from(text.as_str()));
            self.spend.row_pushed = text;
            self.spend.writes += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(second_factor: bool, ask_again: bool, left: Option<u32>) -> LockStatus {
        LockStatus {
            exists: true,
            unlocked: true,
            second_factor,
            ask_again,
            spend_secs_left: left,
            ..LockStatus::default()
        }
    }

    #[test]
    fn texts_follow_the_spec() {
        assert_eq!(mmss(760), "12:40");
        assert_eq!(mmss(190), "3:10");
        assert_eq!(mmss(5), "0:05");
        assert_eq!(
            lock_detail(Some(760), Sending::Open(190)),
            "Locks in 12:40 · Sending open for 3:10"
        );
        assert_eq!(
            lock_detail(Some(760), Sending::NeedsCode),
            "Locks in 12:40 · Sending needs your code"
        );
        assert_eq!(
            lock_detail(Some(760), Sending::NeedsPassword),
            "Locks in 12:40 · Sending needs your password"
        );
        assert_eq!(lock_detail(Some(760), Sending::Off), "Locks in 12:40");
        assert_eq!(lock_detail(None, Sending::Unknown), "");
        assert_eq!(unlocked_text(Some(190)), "Unlocked 3:10");
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
        assert_eq!(ceil_secs(Duration::ZERO), 0);
    }

    #[test]
    fn the_mode_comes_from_the_status_and_the_local_deadline() {
        let t0 = Instant::now();
        let mut w = SpendWindowVm::default();
        assert_eq!(w.sheet_auth(t0), SheetAuth::Password, "no read: legacy box");
        w.apply_status(Ok(status(true, true, Some(190))), t0);
        assert_eq!(w.sheet_auth(t0), SheetAuth::Unlocked);
        assert_eq!(w.sending(t0 + Duration::from_secs(80)), Sending::Open(110));
        let end = t0 + Duration::from_secs(190);
        assert!(w.ran_out(end));
        assert_eq!(w.sheet_auth(end), SheetAuth::Code, "2FA: the code box");
        w.apply_status(Ok(status(false, true, None)), end);
        assert!(!w.ran_out(end));
        assert_eq!(w.sheet_auth(end), SheetAuth::Password);
        w.apply_status(Ok(status(false, false, None)), end);
        assert_eq!(
            w.sheet_auth(end),
            SheetAuth::Unlocked,
            "switch off: the row"
        );
        w.window_shut(true);
        assert_eq!(w.sheet_auth(end), SheetAuth::Code);
        w.apply_status(Err(CoreError::NotStarted), end);
        assert_eq!(w.sheet_auth(end), SheetAuth::Password);
        w.apply_status(Ok(status(true, true, Some(100))), end);
        w.forget();
        assert_eq!(w.sending(end), Sending::Unknown);
    }
}
