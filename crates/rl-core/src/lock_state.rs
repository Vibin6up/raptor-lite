//! The lock state machine: locked / unlocked, the 5-minute spending window
//! and the "Ask again before sending" switch (Fable 011, card P6-V17a;
//! Michael's decisions 11-22).
//!
//! ```text
//! Locked ──unlock──▶ Unlocked { window: Closed | Open }
//! Unlocked ──lock (manual, the GUI's idle timer, shutdown)──▶ Locked
//! ```
//!
//! - **Unlocked** means the vault's secrets are held in memory, as before.
//! - **Sending needs an open spending window** of [`SPEND_WINDOW_SECS`]
//!   (5 minutes). With two-step unlock on, a fresh authenticator code opens
//!   it; with it off, the password does. Inside the window a send needs
//!   nothing more. The window has its own timer: sends, activity and
//!   navigation never extend it. It closes when the time is up, on every
//!   lock, and when the switch below changes.
//! - **"Ask again before sending"** (on by default). Off = there is no
//!   window at all: an unlocked wallet sends until it locks. The switch
//!   lives inside the encrypted vault, so editing the wallet file cannot
//!   flip it; every change needs the password, and turning it off also
//!   needs the code when two-step unlock is on.
//!
//! The rule is enforced here, in rl-core: [`CoreRuntime::confirm_gate`] is
//! the one door every send goes through (the GUI, the CLI, and the
//! consolidation run all reach it), and it refuses with
//! [`CoreError::SpendingWindowClosed`] without consuming the draft.
//!
//! The window is not a thread or a timer callback: it is two timestamps
//! compared when someone asks. Both clocks are read (the monotonic one and
//! the wall clock) and the larger elapsed time counts, so a machine that
//! slept past the limit finds the window closed, and a wall clock moved
//! backwards cannot hold it open.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use rl_store::ResetKind;
use rl_store::StoreError;
use rl_store::second_factor::CODE_WAIT_MAX_SECS;

use crate::api::{CoreError, DraftId, SecretString};
use crate::broadcast::Broadcaster;
use crate::core::map_store;
use crate::wallet_runtime::CoreRuntime;
use rl_primitives::tx::RawTx;

/// How long the spending window stays open (seconds).
pub const SPEND_WINDOW_SECS: u64 = 300;

/// A successful unlock (and a create or a restore) also opens the spending
/// window: it presents exactly the proof that opens one — the password,
/// plus the code when two-step unlock is on. Without this a two-step user
/// would need two different codes, 30 seconds apart, to open the app and
/// send, and the session-less CLI could not send at all. Michael's call
/// (D1 in the spec); `false` makes every window need its own proof.
pub(crate) const UNLOCK_OPENS_WINDOW: bool = true;

/// What the lock screen, the review sheet and the lock icon need to know
/// ([`crate::api::Core::lock_status`]). Every call that changes the lock
/// state returns one; a caller keeps its own countdown from
/// `spend_secs_left` and never decides "a code is needed" by itself —
/// [`crate::api::Core::confirm_unlocked`] has the last word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockStatus {
    /// A wallet exists in this data dir.
    pub exists: bool,
    /// The vault is unlocked (the key material is held in memory).
    pub unlocked: bool,
    /// Two-step unlock (2FA) is on. Unlocked: read from the vault. Locked:
    /// the plain hint, good only for showing the code field — Core answers
    /// `SecondFactorRequired` from the vault whatever the hint says.
    pub second_factor: bool,
    /// Which "Lost your authenticator?" form applies (a hint while locked).
    pub reset_kind: ResetKind,
    /// Seconds until a code may be tried again (0 = now). Readable while
    /// locked: the wrong-code counter is saved on disk.
    pub code_wait_secs: u64,
    /// "Ask again before sending" is on. Always `true` while locked.
    pub ask_again: bool,
    /// `Some(1..=300)`: the spending window is open, with this many seconds
    /// left. `None`: closed — or there is no window (locked, or the switch
    /// is off).
    pub spend_secs_left: Option<u32>,
    /// Unlocked only: when (Unix seconds) and how two-step unlock was last
    /// turned off through a reset; kept until it is turned on again.
    pub second_factor_reset: Option<(i64, ResetKind)>,
}

impl Default for LockStatus {
    /// No wallet: nothing exists, nothing is unlocked.
    fn default() -> Self {
        Self {
            exists: false,
            unlocked: false,
            second_factor: false,
            reset_kind: ResetKind::Words,
            code_wait_secs: 0,
            ask_again: true,
            spend_secs_left: None,
            second_factor_reset: None,
        }
    }
}

/// The proof that opens the spending window
/// ([`crate::api::Core::open_spending_window`]): the authenticator code
/// when two-step unlock is on, the password when it is off.
#[derive(Clone)]
pub enum SpendProof {
    /// The wallet password (two-step unlock off).
    Password(SecretString),
    /// A current authenticator code (two-step unlock on).
    Code(SecretString),
}

impl std::fmt::Debug for SpendProof {
    /// Names the kind only — never the password or the code (rule 8).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SpendProof::Password(_) => "SpendProof::Password(..)",
            SpendProof::Code(_) => "SpendProof::Code(..)",
        })
    }
}

// ---------------------------------------------------------------------------
// the clock

/// One reading of both clocks.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LockNow {
    /// Monotonic time since the first reading in this process. It pauses
    /// while the machine sleeps (on Linux).
    pub(crate) mono: Duration,
    /// Wall-clock Unix seconds. It runs through sleep, and can be changed.
    pub(crate) wall: u64,
}

/// Read both clocks.
pub(crate) fn now() -> LockNow {
    static ANCHOR: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let anchor = *ANCHOR.get_or_init(Instant::now);
    let mono = anchor.elapsed();
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(test)]
    let (mono, wall) = test_clock::shift(mono, wall);
    LockNow { mono, wall }
}

/// Unit-test clock (in-crate tests only; nothing here is compiled into the
/// shipped library): the window is five minutes and the wrong-code wait up
/// to fifteen, which a test cannot sit through. A test also freezes the
/// clock, so that its exact-second checks do not depend on how fast the
/// machine happens to be: time then passes only when the test says so.
#[cfg(test)]
pub(crate) mod test_clock {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::time::Duration;

    static MONO_AHEAD_SECS: AtomicU64 = AtomicU64::new(0);
    static WALL_SHIFT_SECS: AtomicI64 = AtomicI64::new(0);
    /// The real readings at the moment of [`freeze`]; `None` = running.
    static FROZEN: Mutex<Option<(Duration, u64)>> = Mutex::new(None);

    pub(super) fn shift(mono: Duration, wall: u64) -> (Duration, u64) {
        let (mono, wall) = FROZEN
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or((mono, wall));
        let mono = mono + Duration::from_secs(MONO_AHEAD_SECS.load(Ordering::Relaxed));
        let wall = wall.saturating_add_signed(WALL_SHIFT_SECS.load(Ordering::Relaxed));
        (mono, wall)
    }

    /// Stop both clocks at their current readings: from now on time passes
    /// only through [`advance`] and [`shift_wall`].
    pub(crate) fn freeze() {
        let at = super::now();
        *FROZEN.lock().unwrap_or_else(|p| p.into_inner()) = Some((at.mono, at.wall));
        MONO_AHEAD_SECS.store(0, Ordering::Relaxed);
        WALL_SHIFT_SECS.store(0, Ordering::Relaxed);
    }

    /// Both clocks move forward: time passes.
    pub(crate) fn advance(secs: u64) {
        MONO_AHEAD_SECS.fetch_add(secs, Ordering::Relaxed);
        WALL_SHIFT_SECS.fetch_add(secs as i64, Ordering::Relaxed);
    }

    /// Only the wall clock moves (positive: the machine slept, or the clock
    /// was set forward; negative: it was set back).
    pub(crate) fn shift_wall(secs: i64) {
        WALL_SHIFT_SECS.fetch_add(secs, Ordering::Relaxed);
    }

    /// Back to the real, running clocks.
    pub(crate) fn reset() {
        *FROZEN.lock().unwrap_or_else(|p| p.into_inner()) = None;
        MONO_AHEAD_SECS.store(0, Ordering::Relaxed);
        WALL_SHIFT_SECS.store(0, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// the window

/// An opened spending window: when it was opened, on both clocks.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpendWindow {
    opened_mono: Duration,
    opened_wall: u64,
}

impl SpendWindow {
    /// A window opened at `at`.
    pub(crate) fn opened(at: LockNow) -> Self {
        Self {
            opened_mono: at.mono,
            opened_wall: at.wall,
        }
    }

    /// Seconds left at `at`; `None` once [`SPEND_WINDOW_SECS`] have passed
    /// on EITHER clock. A wall clock that went backwards reads as no time
    /// passed there, so the monotonic clock alone decides.
    pub(crate) fn secs_left(&self, at: LockNow) -> Option<u32> {
        let mono = at.mono.saturating_sub(self.opened_mono).as_secs();
        let wall = at.wall.saturating_sub(self.opened_wall);
        let elapsed = mono.max(wall);
        if elapsed >= SPEND_WINDOW_SECS {
            return None;
        }
        u32::try_from(SPEND_WINDOW_SECS - elapsed).ok()
    }
}

// ---------------------------------------------------------------------------
// the runtime's side

impl CoreRuntime {
    /// "Ask again before sending". Read from the unlocked vault; a locked
    /// wallet answers `true` (it cannot send anyway).
    pub(crate) fn ask_again(&self) -> bool {
        self.secrets().is_none_or(|s| s.ask_again())
    }

    /// Two-step unlock is on, by the unlocked vault (`false` while locked:
    /// ask [`Self::lock_status`] for the hint).
    pub(crate) fn second_factor_on(&self) -> bool {
        self.secrets().is_some_and(|s| s.totp_secret().is_some())
    }

    /// Seconds left in the spending window; `None` when it is closed, the
    /// wallet is locked, or the switch is off (no window exists).
    pub(crate) fn spend_secs_left(&self) -> Option<u32> {
        if !self.is_unlocked() || !self.ask_again() {
            return None;
        }
        self.spend_window.and_then(|w| w.secs_left(now()))
    }

    /// Open (or restart at 5:00) the spending window. Only a fresh proof
    /// may call this. With the switch off there is no window to open.
    pub(crate) fn open_window(&mut self) {
        self.spend_window = if self.is_unlocked() && self.ask_again() {
            Some(SpendWindow::opened(now()))
        } else {
            None
        };
    }

    /// The state for the lock screen, the review sheet and the lock icon.
    /// A slot read plus one small local row read; no network, no KDF.
    pub(crate) fn lock_status(&self) -> LockStatus {
        let Some(db) = self.db.as_ref() else {
            return LockStatus::default();
        };
        // The plain row is a hint store: an unreadable one reads as "off".
        let plain = db.second_factor_state().unwrap_or_default();
        let unlocked = self.is_unlocked();
        let secrets = self.secrets();
        let second_factor = match secrets {
            Some(s) => s.totp_secret().is_some(),
            None => plain.enabled,
        };
        // Which reset form: the hint written at setup; without one, a
        // wallet with recovery words resets with them, any other with its
        // reset code. While locked the vault is closed, so the presence of
        // an account-xpub row stands in for "has words".
        let reset_kind = plain.reset_kind.unwrap_or_else(|| {
            let has_words = match secrets {
                Some(s) => !s.mnemonic().is_empty(),
                None => self.watch_only.is_some(),
            };
            if has_words {
                ResetKind::Words
            } else {
                ResetKind::Code
            }
        });
        LockStatus {
            exists: true,
            unlocked,
            second_factor,
            reset_kind,
            code_wait_secs: plain
                .wait_until
                .saturating_sub(now().wall)
                .min(CODE_WAIT_MAX_SECS),
            ask_again: self.ask_again(),
            spend_secs_left: self.spend_secs_left(),
            second_factor_reset: secrets.and_then(|s| s.second_factor_reset()),
        }
    }

    /// Open the spending window with a proof
    /// ([`crate::api::Core::open_spending_window`]).
    ///
    /// The wallet must be unlocked. With the switch off there is nothing
    /// to open (`Ok`, nothing checked). Two-step unlock off: the password
    /// opens it (one KDF run; a wrong one is `WrongPassword`). Two-step
    /// unlock on: only a code does — the password never opens a window
    /// then (`SecondFactorRequired`).
    pub(crate) fn open_spending_window(
        &mut self,
        proof: &SpendProof,
    ) -> Result<LockStatus, CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        if !self.is_unlocked() {
            return Err(CoreError::WalletLocked);
        }
        if !self.ask_again() {
            return Ok(self.lock_status());
        }
        if self.second_factor_on() {
            // Card P6-V17b wires the code check here. Until it lands no
            // vault can hold a two-step secret, and this fails closed.
            return Err(CoreError::SecondFactorRequired);
        } else {
            match proof {
                SpendProof::Password(password) => {
                    // The password is checked against the vault itself; the
                    // loaded copy is dropped (and wiped) at once.
                    drop(self.open_vault(password.as_bytes())?);
                }
                SpendProof::Code(_) => {
                    return Err(CoreError::Other(
                        "Two-step unlock is off: the password opens sending.".into(),
                    ));
                }
            }
        }
        self.open_window();
        Ok(self.lock_status())
    }

    /// The legacy `confirm(draft, password)` entry: check the password and
    /// bring the wallet into the state the confirm rule then judges.
    ///
    /// The password comes first, as it always did (`WrongPassword` before
    /// anything else). Two-step unlock off: exactly the old behaviour — the
    /// vault is re-opened and the keys re-made — and, because the password
    /// is what opens the window then, the window opens. Two-step unlock on:
    /// the password alone must neither unlock a locked wallet
    /// (`SecondFactorRequired`) nor open a window; a wallet already
    /// unlocked goes on to the confirm rule as it stands.
    pub(crate) fn authorize_legacy_confirm(&mut self, password: &[u8]) -> Result<(), CoreError> {
        let secrets = self.open_vault(password)?;
        if secrets.totp_secret().is_some() {
            if !self.is_unlocked() {
                return Err(CoreError::SecondFactorRequired);
            }
            return Ok(());
        }
        self.enter_unlocked(secrets, password)?;
        self.open_window();
        Ok(())
    }

    /// The confirm rule — the one door every send goes through:
    ///
    /// 1. the wallet is unlocked, else `WalletLocked`;
    /// 2. expired drafts are purged; the draft is known, else `UnknownDraft`;
    /// 3. "Ask again before sending" is off, or the spending window is
    ///    open — else `SpendingWindowClosed`, and **the draft is kept**;
    /// 4. a broadcaster is wired (fail closed before signing);
    /// 5. sign (this consumes the draft).
    ///
    /// The window is looked at once, here, before signing: a send that
    /// started inside it finishes even if the broadcast outlasts it.
    pub(crate) fn confirm_gate(
        &mut self,
        draft: DraftId,
    ) -> Result<(RawTx, Arc<dyn Broadcaster>), CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        if !self.is_unlocked() {
            return Err(CoreError::WalletLocked);
        }
        // Fable F13: expired drafts are purged before the lookup — an
        // expired id keeps its `UnknownDraft` error and releases its
        // reserved change index.
        crate::send::purge_expired_drafts(self);
        if !self.drafts.contains_key(&draft) {
            return Err(CoreError::UnknownDraft);
        }
        if self.ask_again() && self.spend_secs_left().is_none() {
            return Err(CoreError::SpendingWindowClosed);
        }
        // Broadcaster before signing (P3-G-F2): fail closed on the missing
        // broadcaster instead of consuming the draft.
        let b = crate::send::broadcaster_of(self).ok_or_else(|| {
            CoreError::Other(
                "no broadcaster wired (pass --connect, or call rl_core::set_broadcaster)".into(),
            )
        })?;
        let tx = crate::send::prepare_confirm(self, draft)?;
        Ok((tx, b))
    }

    /// Change "Ask again before sending"
    /// ([`crate::api::Core::set_ask_again`]). The switch is stored in the
    /// vault, so either direction is one vault update under the password
    /// (`WrongPassword` writes nothing). Turning it **off** is the security
    /// change: with two-step unlock on it also needs a code. Whatever the
    /// direction, the window is closed afterwards — turning the switch back
    /// on does not hand out a window; the next send asks.
    pub(crate) fn set_ask_again(
        &mut self,
        on: bool,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<LockStatus, CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        if !self.is_unlocked() {
            return Err(CoreError::WalletLocked);
        }
        // One vault update: the password opens it (it never says anything
        // about the code), the code is judged where one is needed, then the
        // one write.
        let _ = code; // card P6-V17b checks it; see below
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let written: Result<Result<(), CoreError>, StoreError> = db.update_vault(password, |s| {
            if !on && s.totp_secret().is_some() {
                // Card P6-V17b wires the code check here. Until it lands
                // no vault can hold a two-step secret: fail closed.
                return Err(CoreError::SecondFactorRequired);
            }
            s.set_ask_again(on);
            Ok(())
        });
        written.map_err(map_store)??;
        if let Some(s) = self.secrets_mut() {
            s.set_ask_again(on);
        }
        self.spend_window = None;
        Ok(self.lock_status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(mono_secs: u64, wall: u64) -> LockNow {
        LockNow {
            mono: Duration::from_secs(mono_secs),
            wall,
        }
    }

    #[test]
    fn the_window_lasts_five_minutes_on_either_clock() {
        let w = SpendWindow::opened(at(10, 1_000));
        assert_eq!(w.secs_left(at(10, 1_000)), Some(300));
        assert_eq!(w.secs_left(at(11, 1_001)), Some(299));
        assert_eq!(w.secs_left(at(309, 1_299)), Some(1));
        assert_eq!(w.secs_left(at(310, 1_300)), None);
        assert_eq!(w.secs_left(at(5_000, 9_000)), None);
        // The machine slept: only the wall clock moved.
        assert_eq!(w.secs_left(at(12, 1_299)), Some(1));
        assert_eq!(w.secs_left(at(12, 1_300)), None);
        // The wall clock stalled or went back: the monotonic one decides.
        assert_eq!(w.secs_left(at(309, 1_000)), Some(1));
        assert_eq!(w.secs_left(at(310, 1_000)), None);
        assert_eq!(w.secs_left(at(310, 500)), None);
        assert_eq!(w.secs_left(at(100, 0)), Some(210));
        // A monotonic reading before the opening (cannot happen) is 0 elapsed.
        assert_eq!(w.secs_left(at(0, 1_000)), Some(300));
    }

    /// Michael's D1, pinned at compile time: an unlock opens the window.
    const _: () = assert!(UNLOCK_OPENS_WINDOW);

    #[test]
    fn the_window_is_five_minutes() {
        assert_eq!(SPEND_WINDOW_SECS, 300);
    }

    #[test]
    fn a_proof_never_prints_its_secret() {
        let p = SpendProof::Password(SecretString::new("hunter2-secret".into()));
        let c = SpendProof::Code(SecretString::new("123456".into()));
        assert_eq!(format!("{p:?}"), "SpendProof::Password(..)");
        assert_eq!(format!("{c:?}"), "SpendProof::Code(..)");
    }

    #[test]
    fn the_default_status_is_no_wallet() {
        let s = LockStatus::default();
        assert!(!s.exists && !s.unlocked && !s.second_factor);
        assert!(s.ask_again);
        assert_eq!(s.spend_secs_left, None);
        assert_eq!(s.code_wait_secs, 0);
    }
}
