//! The Onboarding — create wallet screen view model (P5-A2-1, PLAN §7.2/§4.7).
//!
//! Flow (decision 1): name + password (twice, strength hint) →
//! `Core::create_wallet` → the words grid, shown once → verify 3 words picked
//! at random positions → done (the route goes Home). Back works on every step
//! until the words are shown; after that, back ASKS before leaving — the
//! wallet already exists and its words can be shown again in Settings →
//! Security with the password (P5-C1-2). A wrong verify word shows which
//! position is wrong and lets the user retry or go back to the words once
//! (decision 3).
//!
//! Closed lane (seed words, passwords): on receipt the words move out of
//! `WalletInfo` into `Zeroizing<Vec<Zeroizing<String>>>` and the `WalletInfo`
//! is dropped (decision 2); the field is cleared when the step ends. Nothing
//! in rl-gui formats `WalletInfo` / `CreateWallet` / `RestoreWallet` with
//! `{:?}` — the manual `Debug` below prints step and counters only. The words
//! are never logged, toasted, selectable, or copied (paper backup only). The
//! password is held as a `SecretString` only while the call is in flight and
//! is cleared once it returns.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use zeroize::{Zeroize, Zeroizing};

use rl_core::api::{CoreError, SecretString, WalletInfo};

/// The verify slots (decision 1: verify 3 words).
pub const VERIFY_SLOTS: usize = 3;

/// The onboarding steps (decision 1). `Done` is a VM-side terminal state: the
/// app navigates to Home in the same sync, so the screen never renders it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// Step 1: name + password (twice, strength hint).
    NamePassword = 0,
    /// Step 2: the words grid with "I wrote them down".
    Words = 1,
    /// Step 3: verify 3 words picked at random positions.
    Verify = 2,
    /// Terminal: the wallet is created and verified; the route is Home.
    Done = 3,
}

impl Step {
    /// The UI discriminant (the `Onboarding.step` value).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        self as i32
    }
}

/// The password strength hint (decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Strength {
    /// Fewer than 8 characters.
    Weak,
    /// 8–15 characters.
    Medium,
    /// 16 or more characters.
    Strong,
}

impl Strength {
    /// Classify a password (`None` = empty → no hint line).
    #[must_use]
    pub fn of(password: &str) -> Option<Self> {
        match password.chars().count() {
            0 => None,
            1..=7 => Some(Self::Weak),
            8..=15 => Some(Self::Medium),
            _ => Some(Self::Strong),
        }
    }

    /// The hint line the screen shows under the password field.
    #[must_use]
    pub fn hint(self) -> &'static str {
        match self {
            Self::Weak => "Short — use at least 8 characters",
            Self::Medium => "OK — 16 or more characters is stronger",
            Self::Strong => "Strong",
        }
    }
}

/// What an Escape / Back press does on this screen (decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EscapeOutcome {
    /// Before the words are shown: pop normally.
    GoBack,
    /// The words are shown: show the ask-before-leaving first.
    AskToLeave,
    /// The ask is already on screen: close it and stay.
    Stay,
}

/// The create screen's state (see the module docs for the flow and the
/// closed-lane rules).
pub struct OnboardingCreateVm {
    step: Step,
    name: String,
    /// The vault password — held only between [`Self::begin_create`] and the
    /// result (decision 2: cleared once the call returns).
    password: SecretString,
    /// The created words (decision 2: moved out of `WalletInfo` on receipt).
    words: Zeroizing<Vec<Zeroizing<String>>>,
    /// The 3 verified positions (indices into `words`), picked at random when
    /// the words arrive.
    verify_positions: [usize; VERIFY_SLOTS],
    /// Decision 3: "go back to the words once" has been used.
    words_shown_again: bool,
    /// Decision 1: the ask-before-leaving overlay is on screen.
    leave_ask: bool,
    /// A wallet exists in this data dir (`Core::create_wallet` returned).
    created: bool,
    /// A `Core::create_wallet` call is in flight (the Create button disables).
    create_in_flight: bool,
    /// The step-level error line (empty = none).
    error: String,
    name_error: String,
    password_error: String,
    confirm_error: String,
    /// The live strength hint for the password field (empty = no hint).
    strength_hint: String,
    /// The wrong slot (0..`VERIFY_SLOTS`) from the last failed verify
    /// (decision 3), or none.
    wrong_slot: Option<usize>,
    /// P5-FX-014 (Fable 014): the words model in the UI global is rebuilt
    /// only when the words change. Set true whenever `words` changes (the
    /// create result, "show again", a clear); the sync consumes it once.
    /// Without this, every `sync_all` re-cloned the seeds into a fresh model.
    words_model_stale: bool,
    /// How many times the words model has been (re)built — a test counter so
    /// the dirty-flag can be asserted ("N unrelated sync_all calls leave the
    /// model unchanged" == the count stays put).
    words_model_writes: usize,
}

/// The user-facing name error. Delegates to Core's single validator
/// ([`rl_core::wallet_name_error`]) so the GUI and Core share one rule set and
/// can never drift (Fable 015): 1–64 chars, ≤ 200 bytes, no control char, no
/// `< > : " / \ | ? *`, no leading `.`, no trailing space/dot, not a Windows
/// device name. Shared with the restore and import screens.
pub fn name_error_for(name: &str) -> Option<&'static str> {
    rl_core::wallet_name_error(name).map(|e| e.message())
}

/// The user-facing message for a failed `Core::create_wallet` (the Core
/// messages are already user-safe — e.g. "a wallet already exists…"; the
/// password is never in them and never echoed here — PLAN §8).
#[must_use]
pub fn create_error_message(e: &CoreError) -> String {
    match e {
        CoreError::NotStarted => "The wallet runtime is not available".to_owned(),
        other => format!("Create failed: {other}"),
    }
}

/// Pick 3 distinct word positions out of `word_count` (decision 1: "picked at
/// random positions"). An xorshift64 seeded from the wall clock — no RNG crate
/// (deps-allowlist is closed); the positions are exposed to the UI and the
/// tests read them from the VM.
fn pick_positions(word_count: usize) -> [usize; VERIFY_SLOTS] {
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(u64::MAX);
    if seed == 0 {
        seed = u64::MAX;
    }
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let count = word_count.max(1);
    let mut positions = [0usize; VERIFY_SLOTS];
    if count < VERIFY_SLOTS {
        // Degenerate (Core creates 12- or 24-word mnemonics): no distinct set
        // exists — cycle instead.
        for (i, p) in positions.iter_mut().enumerate() {
            *p = i % count;
        }
        return positions;
    }
    // `filled` is the loop-local uniqueness source of truth: reading
    // `positions` inside the loop would fight the `iter_mut` borrow.
    let mut filled: Vec<usize> = Vec::with_capacity(VERIFY_SLOTS);
    for p in positions.iter_mut() {
        let mut candidate = (next() % count as u64) as usize;
        while filled.contains(&candidate) {
            candidate = (next() % count as u64) as usize;
        }
        filled.push(candidate);
        *p = candidate;
    }
    positions
}

impl OnboardingCreateVm {
    /// Fresh state: step 1, nothing created, no secrets held.
    #[must_use]
    pub fn new() -> Self {
        Self {
            step: Step::NamePassword,
            name: String::new(),
            password: SecretString::new(String::new()),
            words: Zeroizing::new(Vec::new()),
            verify_positions: [0; VERIFY_SLOTS],
            words_shown_again: false,
            leave_ask: false,
            created: false,
            create_in_flight: false,
            error: String::new(),
            name_error: String::new(),
            password_error: String::new(),
            confirm_error: String::new(),
            strength_hint: String::new(),
            wrong_slot: None,
            // No words yet (nothing created) — the model is empty and not
            // stale until a create result lands.
            words_model_stale: false,
            words_model_writes: 0,
        }
    }

    // ── Step 1: name + password (twice, strength hint) ────────────────────

    /// The current step.
    #[must_use]
    pub fn step(&self) -> Step {
        self.step
    }

    /// The subtitle line under the title (one per step).
    #[must_use]
    pub fn step_subtitle(&self) -> &'static str {
        match self.step {
            Step::NamePassword => "Step 1 of 3 — name and vault password.",
            Step::Words => "Step 2 of 3 — write down the words.",
            Step::Verify => "Step 3 of 3 — verify three words.",
            Step::Done => "",
        }
    }

    /// The labels for the three verify fields ("Word N" — the 1-based grid
    /// position, matching the wrong-position wording).
    #[must_use]
    pub fn verify_labels(&self) -> [String; VERIFY_SLOTS] {
        let mut out = std::array::from_fn(|_| String::new());
        for (slot, pos) in out.iter_mut().zip(self.verify_positions.iter()) {
            *slot = format!("Word {}", pos + 1);
        }
        out
    }

    /// The strength hint for the CURRENT password field content (live-updated
    /// by [`Self::password_edited`]).
    #[must_use]
    pub fn strength_hint(&self) -> &str {
        &self.strength_hint
    }

    /// The password field was edited: recompute the strength hint.
    pub fn password_edited(&mut self, password: &str) {
        self.strength_hint = Strength::of(password)
            .map(Strength::hint)
            .unwrap_or_default()
            .to_owned();
    }

    /// The confirm field was edited: a stale mismatch error is invalid.
    pub fn confirm_edited(&mut self) {
        self.confirm_error.clear();
    }

    /// Validate step 1 and, if clean, hold the password as a `SecretString`
    /// and mark the call in flight (the caller fires `Core::create_wallet`).
    /// Returns whether the call should be fired.
    #[must_use]
    pub fn begin_create(&mut self, name: &str, password: &str, confirm: &str) -> bool {
        if self.step != Step::NamePassword || self.create_in_flight {
            return false;
        }
        self.name_error = name_error_for(name).unwrap_or_default().to_owned();
        if password.is_empty() {
            self.password_error = "Choose a password".to_owned();
        } else {
            self.password_error.clear();
        }
        if confirm != password {
            self.confirm_error = "Passwords do not match".to_owned();
        } else {
            self.confirm_error.clear();
        }
        if self.name_error.is_empty()
            && self.password_error.is_empty()
            && self.confirm_error.is_empty()
        {
            self.name = name.to_owned();
            self.password = SecretString::new(password.to_owned());
            self.error.clear();
            self.create_in_flight = true;
            true
        } else {
            false
        }
    }

    // ── Step 2: the words grid (shown once) ───────────────────────────────

    /// The `Core::create_wallet` result landed.
    ///
    /// On success the words move OUT of the `WalletInfo` into the zeroizing
    /// field and the `WalletInfo` is dropped (decision 2 — nothing else in
    /// rl-gui sees it); the password is cleared in BOTH outcomes (the call
    /// returned). Returns whether the flow advanced to the words step.
    #[must_use]
    pub fn apply_create(&mut self, res: Result<WalletInfo, CoreError>) -> bool {
        self.create_in_flight = false;
        self.password.clear();
        match res {
            Ok(info) => {
                self.created = true;
                match info.words {
                    Some(words) => {
                        self.words = Zeroizing::new(
                            words.into_iter().map(Zeroizing::new).collect::<Vec<_>>(),
                        );
                        // The seeds just changed → rebuild the UI model once
                        // (P5-FX-014 dirty flag).
                        self.words_model_stale = true;
                        self.verify_positions = pick_positions(self.words.len());
                        self.error.clear();
                        self.leave_ask = false;
                        self.step = Step::Words;
                        true
                    }
                    // Core returns the words on create (PLAN §4.7); a missing
                    // list is surfaced, not swallowed.
                    None => {
                        self.error = "The wallet was created but no words were \
                                      returned — restart the app"
                            .to_owned();
                        false
                    }
                }
            }
            Err(e) => {
                self.error = create_error_message(&e);
                false
            }
        }
    }

    /// The words are readable while the grid is shown and for the verify
    /// comparison (decision 2's field; cleared when the step ends). The
    /// clones go straight to the screen's model — the VM's own field is
    /// the zeroised source of truth.
    #[must_use]
    pub fn words(&self) -> Vec<String> {
        self.words.iter().map(|w| w.as_str().to_owned()).collect()
    }

    /// The zeroised word storage, borrowed (P5-FX-014 / Fable 014): the sync
    /// builds the UI model straight from this, with no intermediate
    /// `Vec<String>` of the seeds. [`Self::words`] keeps returning an owned
    /// copy for the verify comparison and the tests.
    #[must_use]
    pub fn words_ref(&self) -> &[Zeroizing<String>] {
        self.words.as_slice()
    }

    /// Rebuild gate for the words model (P5-FX-014 / Fable 014): returns
    /// `true` exactly once per change — the first `sync_all` after the words
    /// changed — and `false` for every subsequent unchanged sync. This is
    /// what stops `sync_all` re-cloning the seeds into a fresh model on every
    /// pump/Escape/callback. The counter is exposed for the test.
    #[must_use]
    pub fn refresh_words_model(&mut self) -> bool {
        if !self.words_model_stale {
            return false;
        }
        self.words_model_stale = false;
        self.words_model_writes += 1;
        true
    }

    /// The number of times the words model has been (re)built since the VM was
    /// created — a test hook for the dirty-flag (assert it stays put across
    /// unrelated syncs).
    #[must_use]
    pub fn words_model_writes(&self) -> usize {
        self.words_model_writes
    }

    /// "I wrote them down" → the verify step.
    pub fn i_wrote_them_down(&mut self) {
        if self.step == Step::Words {
            self.wrong_slot = None;
            self.error.clear();
            self.step = Step::Verify;
        }
    }

    // ── Step 3: verify 3 words ────────────────────────────────────────────

    /// The 3 verified positions (indices into [`Self::words`]).
    #[must_use]
    pub fn verify_positions(&self) -> [usize; VERIFY_SLOTS] {
        self.verify_positions
    }

    /// "Go back to the words once" (decision 3): allowed exactly once after
    /// the first wrong-word retry. Returns whether it happened.
    #[must_use]
    pub fn show_words_again(&mut self) -> bool {
        if self.step == Step::Verify && !self.words_shown_again {
            self.words_shown_again = true;
            self.wrong_slot = None;
            self.error.clear();
            self.step = Step::Words;
            true
        } else {
            false
        }
    }

    /// Whether "go back to the words once" is still available (the button
    /// disables once used).
    #[must_use]
    pub fn words_show_left(&self) -> bool {
        !self.words_shown_again
    }

    /// Check the 3 typed answers against the stored words.
    ///
    /// A wrong word names WHICH POSITION is wrong (1-based, as shown) and
    /// leaves the step for a retry (decision 3). All correct → `Done` and the
    /// words field clears (the step ends — decision 2). Returns whether the
    /// flow finished.
    #[must_use]
    pub fn submit_verify(&mut self, answers: &[String]) -> bool {
        if self.step != Step::Verify || answers.len() != VERIFY_SLOTS {
            return false;
        }
        for (slot, answer) in answers.iter().enumerate() {
            let want = &self.words[self.verify_positions[slot]];
            if answer != want.as_str() {
                self.wrong_slot = Some(slot);
                let pos = self.verify_positions[slot] + 1;
                self.error = format!("Word {pos} is wrong — check your notes");
                return false;
            }
        }
        self.wrong_slot = None;
        self.error.clear();
        self.step = Step::Done;
        // The step ends: clear the words field (decision 2).
        self.words.zeroize();
        self.words.clear();
        // The model must drop the seeds too — mark it to rebuild once.
        self.words_model_stale = true;
        true
    }

    /// The slot (0..`VERIFY_SLOTS`) that failed the last verify, or none.
    #[must_use]
    pub fn wrong_slot(&self) -> Option<usize> {
        self.wrong_slot
    }

    // ── Back / leave (decision 1) ─────────────────────────────────────────

    /// A Back button or Escape press. Before the words are shown: pop. After:
    /// show the ask (or close it when it is already up — Escape on the ask
    /// stays, never leaves).
    #[must_use]
    pub fn escape_request(&mut self) -> EscapeOutcome {
        if self.leave_ask {
            self.leave_ask = false;
            return EscapeOutcome::Stay;
        }
        if self.step == Step::NamePassword || self.step == Step::Done {
            return EscapeOutcome::GoBack;
        }
        self.leave_ask = true;
        EscapeOutcome::AskToLeave
    }

    /// The ask is on screen (the screen binds this to the overlay's visible).
    #[must_use]
    pub fn leave_ask(&self) -> bool {
        self.leave_ask
    }

    /// "Stay" on the ask: close it, keep the flow where it was.
    pub fn dismiss_leave_ask(&mut self) {
        self.leave_ask = false;
    }

    /// "Leave" confirmed: the step ends — every secret field clears
    /// (decision 2) and the flow resets.
    pub fn confirm_leave(&mut self) {
        self.words.zeroize();
        self.words.clear();
        // The model drops the seeds on leave too (P5-FX-014 dirty flag).
        self.words_model_stale = true;
        self.password.clear();
        self.name.clear();
        self.error.clear();
        self.name_error.clear();
        self.password_error.clear();
        self.confirm_error.clear();
        self.strength_hint.clear();
        self.wrong_slot = None;
        self.leave_ask = false;
        self.words_shown_again = false;
        self.create_in_flight = false;
        self.created = false;
        self.step = Step::NamePassword;
    }

    /// Wipe the seeds on LOCK (P5-FX-014 / Fable 014 —
    /// `AppVm::clear_secret_globals` calls it): the zeroized storage clears
    /// and the UI model marks itself to rebuild to empty once on the next
    /// sync (the dirty flag). Unlike [`Self::confirm_leave`] the rest of
    /// the form (name, password) is untouched — the lock screen only
    /// covers it.
    pub fn clear_words(&mut self) {
        if self.words.is_empty() {
            return;
        }
        self.words.zeroize();
        self.words.clear();
        self.words_model_stale = true;
    }

    // ── Read access for the sync path / tests ─────────────────────────────

    /// The wallet name (step 1 input, held for the create call).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The step-level error line.
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// The name field's error line.
    #[must_use]
    pub fn name_error(&self) -> &str {
        &self.name_error
    }

    /// The password field's error line.
    #[must_use]
    pub fn password_error(&self) -> &str {
        &self.password_error
    }

    /// The confirm field's error line.
    #[must_use]
    pub fn confirm_error(&self) -> &str {
        &self.confirm_error
    }

    /// A `Core::create_wallet` call is in flight (the Create button stays
    /// disabled — the double-send guard, cookbook pattern 24).
    #[must_use]
    pub fn create_in_flight(&self) -> bool {
        self.create_in_flight
    }

    /// `Core::create_wallet` returned for this data dir (the ask-before-leaving
    /// wording: the wallet already exists).
    #[must_use]
    pub fn created(&self) -> bool {
        self.created
    }
}

impl Default for OnboardingCreateVm {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OnboardingCreateVm {
    /// Redacted (AGENTS rule 8, closed lane): the words, the password and the
    /// verify answers never appear — only the step and counters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnboardingCreateVm")
            .field("step", &self.step)
            .field("name", &self.name)
            .field("created", &self.created)
            .field("create_in_flight", &self.create_in_flight)
            .field("word_count", &self.words.len())
            .field("words_shown_again", &self.words_shown_again)
            .field("leave_ask", &self.leave_ask)
            .field("wrong_slot", &self.wrong_slot)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests with the official BIP39 128-bit zero-entropy vector
    //! (the closed-lane fixture — eleven "abandon" + "about").

    use super::*;

    const V12: &[&str] = &[
        "abandon", "abandon", "abandon", "abandon", "abandon", "abandon", "abandon", "abandon",
        "abandon", "abandon", "abandon", "about",
    ];

    fn info_with_words(words: &[&str]) -> WalletInfo {
        WalletInfo {
            name: "test".to_owned(),
            created_at: 1,
            words: Some(words.iter().map(|s| s.to_string()).collect()),
            xpub: Some("xpub-test".to_owned()),
            warnings: Vec::new(),
        }
    }

    fn vm_with_words() -> OnboardingCreateVm {
        let mut vm = OnboardingCreateVm::new();
        assert!(vm.apply_create(Ok(info_with_words(V12))));
        vm
    }

    #[test]
    fn strength_hint_boundaries() {
        assert_eq!(Strength::of(""), None, "empty → no hint");
        assert_eq!(Strength::of("x"), Some(Strength::Weak));
        assert_eq!(Strength::of("1234567"), Some(Strength::Weak));
        assert_eq!(Strength::of("12345678"), Some(Strength::Medium));
        assert_eq!(Strength::of("123456789012345"), Some(Strength::Medium));
        assert_eq!(Strength::of("1234567890123456"), Some(Strength::Strong));
        let mut vm = OnboardingCreateVm::new();
        vm.password_edited("short");
        assert_eq!(vm.strength_hint(), Strength::Weak.hint());
        vm.password_edited("a-16-char-password");
        assert_eq!(vm.strength_hint(), Strength::Strong.hint());
        vm.password_edited("");
        assert_eq!(vm.strength_hint(), "");
    }

    #[test]
    fn name_error_agrees_with_core_over_table() {
        // Fable 015 shared table: the GUI must agree with Core's single
        // validator (rl_core::wallet_name_error) — a second copy is forbidden,
        // so we assert both sides on every name, not just the GUI's output.
        let long65 = "a".repeat(65);
        let cjk64 = "我".repeat(64);
        let refused: Vec<&str> = vec![
            "a:b",           // ':'
            "a*b",           // '*'
            "con",           // Windows device name
            "CON.txt",       // Windows device name with an extension
            "x.",            // trailing dot
            "x ",            // trailing space
            "a\tb",          // control character (tab)
            long65.as_str(), // 65 characters
        ];
        for name in &refused {
            assert!(name_error_for(name).is_some(), "{name:?} refused by GUI");
            assert!(
                rl_core::wallet_name_error(name).is_some(),
                "{name:?} must also be refused by Core"
            );
        }
        let accepted: Vec<&str> = vec!["Ünïcödé wallet 1", cjk64.as_str()];
        for name in &accepted {
            assert!(name_error_for(name).is_none(), "{name:?} accepted by GUI");
            assert!(
                rl_core::wallet_name_error(name).is_none(),
                "{name:?} must also be accepted by Core"
            );
        }
        // A couple of exact user-facing messages (the rule is named).
        assert_eq!(name_error_for(""), Some("Choose a wallet name"));
        assert_eq!(
            name_error_for(".hidden"),
            Some("The name cannot start with '.'")
        );
    }

    #[test]
    fn mismatched_passwords_block_create() {
        let mut vm = OnboardingCreateVm::new();
        assert!(!vm.begin_create("w", "right-pw", "wrong-pw"));
        assert_eq!(vm.confirm_error(), "Passwords do not match");
        assert!(!vm.create_in_flight(), "no Core call on a mismatch");
        assert_eq!(vm.step(), Step::NamePassword);
        // Editing the confirm field clears the stale error.
        vm.confirm_edited();
        assert_eq!(vm.confirm_error(), "");
    }

    #[test]
    fn empty_password_blocks_create() {
        let mut vm = OnboardingCreateVm::new();
        assert!(!vm.begin_create("w", "", ""));
        assert_eq!(vm.password_error(), "Choose a password");
        assert!(!vm.create_in_flight());
    }

    #[test]
    fn bad_names_block_create() {
        for name in ["", ".dot", "a/b"] {
            let mut vm = OnboardingCreateVm::new();
            assert!(!vm.begin_create(name, "12345678", "12345678"), "{name:?}");
            assert!(!vm.name_error().is_empty(), "{name:?}");
        }
    }

    #[test]
    fn valid_begin_create_holds_secret_and_flags_flight() {
        let mut vm = OnboardingCreateVm::new();
        assert!(vm.begin_create("w", "12345678", "12345678"));
        assert!(vm.create_in_flight());
        assert_eq!(vm.name(), "w");
        assert_eq!(vm.password.as_str(), "12345678", "SecretString held");
        // A second create while in flight is refused (double-send guard).
        assert!(!vm.begin_create("w", "12345678", "12345678"));
    }

    #[test]
    fn apply_create_success_moves_words_out_of_wallet_info() {
        let mut vm = OnboardingCreateVm::new();
        let advanced = vm.apply_create(Ok(info_with_words(V12)));
        assert!(advanced);
        assert_eq!(vm.step(), Step::Words);
        assert!(vm.created());
        assert_eq!(vm.words().len(), 12);
        assert_eq!(vm.words()[11], "about");
        let pos = vm.verify_positions();
        assert!(pos.iter().all(|p| *p < 12), "{pos:?}");
        assert_eq!(
            pos.iter()
                .map(|p| (0..3).filter(|i| pos[*i] == *p).count())
                .filter(|c| *c == 1)
                .count(),
            3,
            "3 distinct positions: {pos:?}"
        );
    }

    #[test]
    fn apply_create_error_sets_line_and_clears_password() {
        let mut vm = OnboardingCreateVm::new();
        assert!(vm.begin_create("w", "12345678", "12345678"));
        assert_eq!(vm.password.as_str(), "12345678");
        let advanced = vm.apply_create(Err(CoreError::Other(
            "a wallet already exists in this data directory (v0: one wallet per data dir)".into(),
        )));
        assert!(!advanced);
        assert_eq!(vm.step(), Step::NamePassword);
        assert!(!vm.created());
        assert!(!vm.create_in_flight());
        assert!(vm.error().contains("a wallet already exists"));
        assert_eq!(vm.password.as_str(), "", "cleared once the call returns");
    }

    #[test]
    fn verify_wrong_word_names_position_and_allows_retry() {
        let mut vm = vm_with_words();
        vm.i_wrote_them_down();
        assert_eq!(vm.step(), Step::Verify);
        let pos = vm.verify_positions();
        // Slot 1 wrong: a word that is not the one at that position.
        let wrong = if vm.words()[pos[1]] == "about" {
            "abandon"
        } else {
            "about"
        };
        let answers = [
            vm.words()[pos[0]].to_string(),
            wrong.to_string(),
            vm.words()[pos[2]].to_string(),
        ];
        assert!(!vm.submit_verify(&answers));
        assert_eq!(vm.wrong_slot(), Some(1));
        assert_eq!(vm.step(), Step::Verify, "retry, not a dead end");
        assert_eq!(
            vm.error(),
            &format!("Word {} is wrong — check your notes", pos[1] + 1),
            "names the 1-based position: {:?}",
            vm.error()
        );
        // Retry with the right word → done.
        let answers = [
            vm.words()[pos[0]].to_string(),
            vm.words()[pos[1]].to_string(),
            vm.words()[pos[2]].to_string(),
        ];
        assert!(vm.submit_verify(&answers));
        assert_eq!(vm.step(), Step::Done);
        assert!(vm.wrong_slot().is_none());
    }

    #[test]
    fn after_done_the_words_field_is_empty_and_debug_is_redacted() {
        let mut vm = vm_with_words();
        vm.i_wrote_them_down();
        let pos = vm.verify_positions();
        let answers: Vec<String> = (0..3).map(|i| vm.words()[pos[i]].to_string()).collect();
        assert!(vm.submit_verify(&answers));
        assert!(vm.words().is_empty(), "words field cleared (decision 2)");
        let dbg = format!("{vm:?}");
        for w in V12 {
            assert!(!dbg.contains(w), "Debug leaks word {w:?}: {dbg}");
        }
    }

    #[test]
    fn show_words_again_is_allowed_once() {
        let mut vm = vm_with_words();
        assert!(!vm.show_words_again(), "not allowed before the verify step");
        vm.i_wrote_them_down();
        assert!(vm.show_words_again());
        assert_eq!(vm.step(), Step::Words);
        assert!(!vm.words_show_left(), "the second ask is refused");
        assert!(!vm.show_words_again());
        vm.i_wrote_them_down();
        assert_eq!(vm.step(), Step::Verify);
        assert!(
            !vm.show_words_again(),
            "still refused after going back once"
        );
    }

    #[test]
    fn escape_before_words_pops_after_words_asks() {
        let mut vm = OnboardingCreateVm::new();
        assert_eq!(vm.escape_request(), EscapeOutcome::GoBack);
        assert!(!vm.leave_ask());

        let _ = vm.apply_create(Ok(info_with_words(V12)));
        assert_eq!(vm.escape_request(), EscapeOutcome::AskToLeave);
        assert!(vm.leave_ask());
        // Escape on the ask stays (never leaves without a choice).
        assert_eq!(vm.escape_request(), EscapeOutcome::Stay);
        assert!(!vm.leave_ask());
        // "Stay" closes it the same way; a fresh press asks again.
        assert_eq!(vm.escape_request(), EscapeOutcome::AskToLeave);
        vm.dismiss_leave_ask();
        assert!(!vm.leave_ask());
        assert_eq!(vm.step(), Step::Words, "staying keeps the flow");
    }

    #[test]
    fn confirm_leave_clears_every_secret_field() {
        let mut vm = vm_with_words();
        vm.i_wrote_them_down();
        let _ = vm.escape_request();
        vm.confirm_leave();
        assert_eq!(vm.step(), Step::NamePassword);
        assert!(!vm.created());
        assert!(vm.words().is_empty());
        assert_eq!(vm.name(), "");
        assert!(vm.error().is_empty());
        let dbg = format!("{vm:?}");
        for w in V12 {
            assert!(
                !dbg.contains(w),
                "Debug leaks word {w:?} after leave: {dbg}"
            );
        }
    }

    #[test]
    fn create_error_messages_never_echo_the_password() {
        for e in [
            CoreError::NotStarted,
            CoreError::WrongPassword,
            CoreError::NoWallet,
            CoreError::WalletLocked,
            CoreError::Other("boom".to_owned()),
        ] {
            let m = create_error_message(&e);
            assert!(!m.is_empty(), "{e:?}");
            assert!(!m.contains("secret-password-42"), "{e:?} → {m}");
        }
        assert_eq!(
            create_error_message(&CoreError::NotStarted),
            "The wallet runtime is not available"
        );
    }

    #[test]
    fn pick_positions_are_distinct_and_in_range() {
        for n in [12usize, 24, 3, 2] {
            let pos = pick_positions(n);
            if n >= 3 {
                assert_eq!(
                    pos.iter()
                        .map(|p| (0..3).filter(|i| pos[*i] == *p).count())
                        .filter(|c| *c == 1)
                        .count(),
                    3,
                    "n={n}: {pos:?}"
                );
            }
            assert!(pos.iter().all(|p| *p < n.max(1)), "n={n}: {pos:?}");
        }
    }

    #[test]
    fn words_model_rebuilds_only_when_words_change() {
        // P5-FX-014 (Fable 014): the UI words model is rebuilt only when the
        // seeds change — an unrelated `sync_all` must not re-clone them.
        // `refresh_words_model` is the gate the sync calls; a rebuild is
        // exactly what the sync would do with a fresh model.
        let mut vm = OnboardingCreateVm::new();
        assert!(!vm.refresh_words_model(), "empty VM: nothing to build");
        assert_eq!(vm.words_model_writes(), 0);

        // The create result lands the seeds → the FIRST sync rebuilds once.
        assert!(vm.apply_create(Ok(info_with_words(V12))));
        assert!(
            vm.refresh_words_model(),
            "create result marks the model stale"
        );
        assert_eq!(vm.words_model_writes(), 1);

        // 10 unrelated syncs: the model is untouched (same instance — the
        // counter never moves, so the global keeps its first model).
        for _ in 0..10 {
            assert!(
                !vm.refresh_words_model(),
                "an unchanged sync must not rebuild the words model"
            );
        }
        assert_eq!(vm.words_model_writes(), 1, "model identity unchanged");

        // Leaving clears the seeds → the model rebuilds exactly once more
        // (to drop them), then is stable again.
        vm.confirm_leave();
        assert!(vm.refresh_words_model());
        assert_eq!(vm.words_model_writes(), 2);
        assert!(!vm.refresh_words_model());
        assert_eq!(vm.words_model_writes(), 2);
    }
}
