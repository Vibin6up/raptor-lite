//! Two-step unlock (2FA) enforcement (Fable 066, card P6-V17b; the owner's
//! decisions 11-22).
//!
//! **What it is.** A rule this app enforces *after* the password has opened
//! the vault: the authenticator secret has to rest where the app can read
//! it, so it sits inside the vault, and the password alone decrypts the
//! file. The code stops a person at this computer who knows or watched the
//! password. It does not stop a copy of the wallet file plus the password,
//! malware, or the recovery words. The GUI says so under the title, always.
//!
//! **When a code is asked.** At every unlock; to open each spending window
//! (the code alone, no password); and always, even inside an open window,
//! for showing the words, changing the password, a backup or export,
//! turning "ask again" off and turning two-step unlock off.
//!
//! **The order of every check.** (1) The password — a wrong one is
//! `WrongPassword` and says nothing about the code. (2) No code given:
//! `SecondFactorRequired`, no strike. (3) A wait is running:
//! `SecondFactorWait`. (4) The code is checked: every candidate time step
//! is compared in constant time ([`crate::totp`]); a code works once, for
//! every purpose (one saved "last step").
//!
//! **Wrong codes** are counted on disk ([`rl_store::second_factor`]): four
//! are free, the fifth starts a 30-second wait that doubles to 15 minutes.
//! The strike is saved before the answer goes out, so restarting the app
//! does not reset it. A valid code that was already used is not a strike:
//! it answers `SecondFactorWait` with the seconds until the next code.
//!
//! **Losing the authenticator.** No list of recovery codes. A wallet with
//! recovery words turns two-step unlock off with the password and those
//! words (they must give the vault's own seed). A wallet made only from
//! imported keys has no words: its setup shows one reset code, and only
//! that code's hash is stored, inside the vault. Either reset counts
//! failures like wrong codes and never says which input was wrong.
//!
//! Nothing here logs, and no error carries a code, a key or a hash.

use std::time::Duration;

use bitcoin::hashes::{Hash, HashEngine, sha256};
use rand::TryRng;
use rand::rngs::SysRng;
use rl_store::second_factor::{CODE_WAIT_MAX_SECS, code_wait_secs};
use rl_store::{StoreError, VaultError, VaultSecrets, WalletDb};
use rl_wallet::keys::Mnemonic;
use zeroize::Zeroizing;

use crate::api::{CoreError, SyncPhase};
use crate::core::map_store;
use crate::lock_state::{LockNow, LockStatus, ResetKind, SPEND_WINDOW_SECS, now};
use crate::totp::{self, STEP_SECS, TotpSecret};
use crate::wallet_runtime::CoreRuntime;

/// A started setup is kept this long (seconds); the setup page closes with it.
pub(crate) const SETUP_TIMEOUT_SECS: u64 = SPEND_WINDOW_SECS;
/// The reset code: 15 random bytes = 120 bits = 24 Base32 characters.
const RESET_CODE_BYTES: usize = 15;
/// Domain separation for the reset-code hash.
const RESET_HASH_DOMAIN: &[u8] = b"rl-2fa-reset-v1";
/// How far ahead of the newest block the PC clock may be before a wrong
/// code is blamed on the clock. A block's age is normal (RTM blocks can
/// take 20 minutes), so the allowance is an hour, and it only applies
/// while the wallet is synced to the network's tip.
const CLOCK_AHEAD_ALLOWANCE_SECS: u64 = 3_600;
/// The settings row where the ledger keeps recent header times
/// (`height:time`, comma-joined, the newest height always kept).
const HEADER_TIMES_KEY: &str = "ledger.header_times";

/// What [`crate::api::Core::begin_second_factor_setup`] hands the setup
/// page. Shown once; nothing of it is stored until the setup is confirmed.
#[derive(Clone)]
pub struct SecondFactorSetup {
    /// The setup key to type into the authenticator: Base32 in groups of
    /// four.
    pub setup_key: Zeroizing<String>,
    /// The QR code's content (`otpauth://totp/…`).
    pub otpauth_uri: Zeroizing<String>,
    /// The one reset code (24 characters in groups of four) — only for a
    /// wallet without recovery words; `None` when the words do the reset.
    pub reset_code: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for SecondFactorSetup {
    /// Never the key, the QR text or the reset code (rule 8).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecondFactorSetup")
            .field("reset_code", &self.reset_code.is_some())
            .finish_non_exhaustive()
    }
}

/// A setup that was started and not yet confirmed: held in memory only.
pub(crate) struct PendingSetup {
    secret: TotpSecret,
    reset_hash: Option<[u8; 32]>,
    started: LockNow,
}

impl PendingSetup {
    /// More than [`SETUP_TIMEOUT_SECS`] have passed on either clock.
    fn expired(&self, at: LockNow) -> bool {
        let mono = at.mono.saturating_sub(self.started.mono).as_secs();
        let wall = at.wall.saturating_sub(self.started.wall);
        mono.max(wall) >= SETUP_TIMEOUT_SECS
    }
}

/// What a code check needs besides the secret and the code.
pub(crate) struct CodeEnv {
    /// Both clocks, read once for the whole check.
    pub(crate) now: LockNow,
    /// The newest stored block header's time, if one is known.
    pub(crate) tip_time: Option<u64>,
    /// The wallet is synced to the network's tip.
    pub(crate) synced: bool,
    /// The in-memory copy of a running wait, as a monotonic deadline: a
    /// wall clock set forward must not shorten a wait within one run.
    pub(crate) mono_wait_until: Option<Duration>,
    /// This run's last known count of wrong codes in a row (P6-V17-F1,
    /// review C): the file's count after each strike, kept in memory so a
    /// strike that cannot be written still counts.
    pub(crate) failed: u32,
}

/// Equal without a data-dependent branch or early exit. A length mismatch
/// is not secret (every caller compares fixed-size values).
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    core::hint::black_box(diff) == 0
}

/// The clock rule (spec D6). Called only after a code failed: is the PC
/// clock the likely reason? One-sided on purpose — a tip is normally
/// minutes old, so "more than two minutes from the newest block" would
/// blame the clock for almost every mistyped code.
///
/// - PC **behind** the newest block by more than two minutes: yes (a block
///   from the PC's future).
/// - PC **ahead**: only when synced, and by more than an hour.
/// - No block time known: no claim.
pub(crate) fn clock_looks_off(pc: u64, tip_time: Option<u64>, synced: bool) -> bool {
    let Some(tip) = tip_time else {
        return false;
    };
    if pc < tip {
        return totp::clock_off(pc, tip);
    }
    synced && pc - tip > CLOCK_AHEAD_ALLOWANCE_SECS
}

/// Seconds a caller must still wait before a code is looked at (0 = none):
/// the saved wait, never more than the 15-minute cap whatever the wall
/// clock says, and never less than this run's monotonic copy.
fn wait_left(db: &WalletDb, env: &CodeEnv) -> Result<u64, CoreError> {
    let state = db.second_factor_state().map_err(map_store)?;
    let disk = state
        .wait_until
        .saturating_sub(env.now.wall)
        .min(CODE_WAIT_MAX_SECS);
    let memory = env.mono_wait_until.map_or(0, |until| {
        let left = until.saturating_sub(env.now.mono);
        left.as_secs() + u64::from(left.subsec_nanos() > 0)
    });
    Ok(disk.max(memory))
}

/// Count one failure (a wrong code or a failed reset) on disk and answer
/// with the error to return: the wait it started, or `otherwise`.
///
/// P6-V17-F1 (review C): when the count cannot be written (a read-only
/// file, a full disk), the failure still counts in this run's memory, from
/// the last known count (the file's or this run's, whichever is higher)
/// plus one; the wait then runs on the monotonic copy alone. The answer is
/// still the code's own error, never the store error.
fn strike(db: &WalletDb, env: &mut CodeEnv, otherwise: CoreError) -> CoreError {
    let failed = match db.record_code_fail(env.now.wall) {
        Ok(state) => state.failed,
        Err(e) => {
            eprintln!("raptor-lite: could not save a failed code try: {e}");
            let on_disk = db.second_factor_state().map_or(0, |s| s.failed);
            on_disk.max(env.failed).saturating_add(1)
        }
    };
    env.failed = failed;
    let wait = code_wait_secs(failed);
    if wait == 0 {
        return otherwise;
    }
    env.mono_wait_until = Some(env.now.mono + Duration::from_secs(wait));
    CoreError::SecondFactorWait { seconds: wait }
}

/// What a code check decided. Nothing has been written yet: deciding
/// ([`judge_code`]) and bookkeeping ([`settle_verdict`]) are two steps,
/// because a check often runs inside a vault transaction — and a strike
/// written inside a transaction that then rolls back would be lost.
pub(crate) enum Verdict {
    /// The code is right and fresh; this time step is to be saved as used.
    Accepted(u64),
    /// Refused without a strike: no code given, a wait is running, or the
    /// code was right but already used.
    Refused(CoreError),
    /// A wrong code: a strike is due. `clock_off` = the block time points
    /// at this computer's clock.
    Wrong {
        /// Answer `ClockOff` instead of `SecondFactorWrong`.
        clock_off: bool,
    },
}

/// Decide about an authenticator code (steps 2–4 of the order in the
/// module docs; the caller has checked the password). Reads the saved
/// state, writes nothing.
pub(crate) fn judge_code(
    db: &WalletDb,
    secret: &[u8; totp::SECRET_LEN],
    code: Option<&str>,
    env: &CodeEnv,
) -> Result<Verdict, CoreError> {
    let code = code.map(str::trim).filter(|c| !c.is_empty());
    let Some(code) = code else {
        return Ok(Verdict::Refused(CoreError::SecondFactorRequired));
    };
    let wait = wait_left(db, env)?;
    if wait > 0 {
        return Ok(Verdict::Refused(CoreError::SecondFactorWait {
            seconds: wait,
        }));
    }
    let last = db.second_factor_state().map_err(map_store)?.last_step;
    let secret = TotpSecret::from_bytes(*secret);
    if let Some(step) = totp::verify_after(&secret, code, env.now.wall, last) {
        return Ok(Verdict::Accepted(step));
    }
    if totp::verify(&secret, code, env.now.wall).is_some() {
        // Right, but already used: wait for the next code. Not a strike —
        // whoever typed it already knows it was valid.
        let next = last.map_or(0, |l| l.saturating_add(1).saturating_mul(STEP_SECS));
        let seconds = next.saturating_sub(env.now.wall).clamp(1, 2 * STEP_SECS);
        return Ok(Verdict::Refused(CoreError::SecondFactorWait { seconds }));
    }
    Ok(Verdict::Wrong {
        clock_off: clock_looks_off(env.now.wall, env.tip_time, env.synced),
    })
}

/// The bookkeeping for a verdict, and its answer. Must run OUTSIDE any
/// database transaction: an accepted code saves its step and clears the
/// strikes; a wrong one is counted on disk before the error goes out.
pub(crate) fn settle_verdict(
    db: &WalletDb,
    verdict: Verdict,
    env: &mut CodeEnv,
) -> Result<(), CoreError> {
    match verdict {
        Verdict::Accepted(step) => {
            db.record_code_ok(Some(step)).map_err(map_store)?;
            env.mono_wait_until = None;
            env.failed = 0;
            Ok(())
        }
        Verdict::Refused(e) => Err(e),
        Verdict::Wrong { clock_off } => {
            let otherwise = if clock_off {
                CoreError::ClockOff
            } else {
                CoreError::SecondFactorWrong
            };
            Err(strike(db, env, otherwise))
        }
    }
}

/// Check an authenticator code against `secret`: decide and do the
/// bookkeeping in one go. Only for callers outside a transaction.
pub(crate) fn check_code(
    db: &WalletDb,
    secret: &[u8; totp::SECRET_LEN],
    code: Option<&str>,
    env: &mut CodeEnv,
) -> Result<(), CoreError> {
    let verdict = judge_code(db, secret, code, env)?;
    settle_verdict(db, verdict, env)
}

/// The code check for use INSIDE a vault transaction: it decides there,
/// remembers the verdict, and does the bookkeeping after the transaction
/// has ended ([`CodeJudge::settle`]).
pub(crate) struct CodeJudge<'a> {
    db: &'a WalletDb,
    env: CodeEnv,
    verdict: Option<Verdict>,
}

impl<'a> CodeJudge<'a> {
    fn new(db: &'a WalletDb, env: CodeEnv) -> Self {
        Self {
            db,
            env,
            verdict: None,
        }
    }

    /// Inside the transaction: is the code accepted? Writes nothing.
    fn accepts(&mut self, secret: &[u8; totp::SECRET_LEN], code: Option<&str>) -> bool {
        let verdict = match judge_code(self.db, secret, code, &self.env) {
            Ok(v) => v,
            Err(e) => Verdict::Refused(e),
        };
        let accepted = matches!(verdict, Verdict::Accepted(_));
        self.verdict = Some(verdict);
        accepted
    }

    /// After the vault change: the bookkeeping for whatever was decided
    /// (`Ok` when no code was judged), and this run's copy of it (the wait
    /// and the count). `wrote`: the change the code allowed was committed.
    /// P6-V17-F1 (review A): an accepted code is used up only then; when
    /// the write failed nothing happened, so the code stays unused. A wrong
    /// code's strike is saved either way.
    fn settle(mut self, wrote: bool) -> (Result<(), CoreError>, CodeEnv) {
        let res = match self.verdict.take() {
            Some(Verdict::Accepted(_)) if !wrote => Ok(()),
            Some(verdict) => settle_verdict(self.db, verdict, &mut self.env),
            None => Ok(()),
        };
        (res, self.env)
    }
}

/// A fresh reset code: the text to show once (24 Base32 characters in
/// groups of four) and the hash to store in the vault.
fn new_reset_code() -> Result<(Zeroizing<String>, [u8; 32]), CoreError> {
    let mut bytes = Zeroizing::new([0u8; RESET_CODE_BYTES]);
    SysRng
        .try_fill_bytes(&mut bytes[..])
        .map_err(|_| CoreError::Other("the system random generator failed".into()))?;
    let shown = totp::group_fours(&totp::base32_encode(&bytes[..]));
    Ok((shown, hash_reset_bytes(&bytes[..])))
}

fn hash_reset_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut engine = sha256::Hash::engine();
    engine.input(RESET_HASH_DOMAIN);
    engine.input(bytes);
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// The hash of a reset code as typed (spaces, hyphens and lower case are
/// fine). `None` when it is not 24 Base32 characters.
fn reset_code_hash(typed: &str) -> Option<[u8; 32]> {
    let cleaned: Zeroizing<String> = Zeroizing::new(
        typed
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect(),
    );
    let bytes = totp::base32_decode(&cleaned)?;
    (bytes.len() == RESET_CODE_BYTES).then(|| hash_reset_bytes(&bytes))
}

/// The typed recovery words (and passphrase) give the vault's own seed.
/// `false` for a vault without words and for words that do not parse.
fn words_match(secrets: &VaultSecrets, words: &str, passphrase: &str) -> bool {
    if secrets.mnemonic().is_empty() {
        return false;
    }
    let (Ok(own_words), Ok(own_pass)) = (
        std::str::from_utf8(secrets.mnemonic()),
        std::str::from_utf8(secrets.bip39_passphrase()),
    ) else {
        return false;
    };
    let (Ok(own), Ok(typed)) = (Mnemonic::from_words(own_words), Mnemonic::from_words(words))
    else {
        return false;
    };
    ct_eq(&own.seed(own_pass)[..], &typed.seed(passphrase)[..])
}

/// The proof a reset presents besides the password.
enum ResetProof<'a> {
    Words { words: &'a str, passphrase: &'a str },
    Code(&'a str),
}

/// Why a vault update inside this module wrote nothing.
enum Refusal {
    /// Two-step unlock is not on (nothing to turn off or reset).
    NotOn,
    /// Two-step unlock is already on (setup).
    AlreadyOn,
    /// The reset proof did not match this wallet.
    NoMatch,
    /// The code was not accepted; the [`CodeJudge`] holds the verdict and
    /// answers for it.
    Code,
}

impl Refusal {
    fn into_error(self) -> CoreError {
        match self {
            Refusal::NotOn => not_on(),
            Refusal::AlreadyOn => already_on(),
            Refusal::NoMatch | Refusal::Code => CoreError::SecondFactorWrong,
        }
    }
}

fn not_on() -> CoreError {
    CoreError::Other("2FA is not on.".into())
}

fn already_on() -> CoreError {
    CoreError::Other("2FA is already on.".into())
}

impl CoreRuntime {
    /// Read what a code check needs: the clocks, the newest block time and
    /// this run's copy of a running wait.
    fn code_env(&self) -> CodeEnv {
        let (tip_time, synced) = self.clock_reference();
        CodeEnv {
            now: now(),
            tip_time,
            synced,
            mono_wait_until: self.code_wait_mono,
            failed: self.code_failed,
        }
    }

    /// Keep this run's copy of the code bookkeeping (the wait and the
    /// count) after a check.
    fn keep_code_env(&mut self, env: &CodeEnv) {
        self.code_wait_mono = env.mono_wait_until;
        self.code_failed = env.failed;
    }

    /// Two-step unlock was turned off or reset: this run's copy of the
    /// bookkeeping goes with the file's.
    pub(crate) fn clear_code_memory(&mut self) {
        self.code_wait_mono = None;
        self.code_failed = 0;
    }

    /// The newest stored block header's time and whether the wallet is
    /// synced to the network's tip. The time comes from the ledger's own
    /// record of recent header times; unreadable or absent = no reference.
    fn clock_reference(&self) -> (Option<u64>, bool) {
        #[cfg(test)]
        if let Some(fixed) = test_seam::clock_reference() {
            return fixed;
        }
        let tip_time = self
            .db
            .as_ref()
            .and_then(|db| db.settings_get(HEADER_TIMES_KEY).ok().flatten())
            .and_then(|raw| newest_header_time(&raw));
        let synced = self.events.snapshot().sync.phase == SyncPhase::SteadyState;
        (tip_time, synced)
    }

    /// Keep the lock-screen hints in step with the vault (they are only
    /// hints, but a deleted one should come back).
    fn heal_hint(&self, secrets: &VaultSecrets) {
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let on = secrets.totp_secret().is_some();
        let kind = on.then(|| reset_kind_of(secrets));
        let plain = db.second_factor_state().unwrap_or_default();
        if (plain.enabled != on || plain.reset_kind != kind)
            && let Err(e) = db.set_second_factor_hint(on, kind)
        {
            eprintln!("raptor-lite: could not save the 2FA hint: {e}");
        }
    }

    /// The code check for freshly opened `secrets`: nothing to check when
    /// two-step unlock is off.
    fn check_secrets_code(
        &mut self,
        secrets: &VaultSecrets,
        code: Option<&str>,
    ) -> Result<(), CoreError> {
        let Some(secret) = secrets.totp_secret() else {
            return Ok(());
        };
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let mut env = self.code_env();
        let res = check_code(db, secret, code, &mut env);
        self.keep_code_env(&env);
        res
    }

    /// The password, then the code when two-step unlock is on: the gate in
    /// front of everything that hands out or changes secrets (showing the
    /// words, a backup, an export). Returns the opened secrets; changes
    /// nothing but the code bookkeeping.
    pub(crate) fn authorize(
        &mut self,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<VaultSecrets, CoreError> {
        let secrets = self.open_vault(password)?;
        self.heal_hint(&secrets);
        self.check_secrets_code(&secrets, code)?;
        Ok(secrets)
    }

    /// Unlock with the password and, when two-step unlock is on, a code.
    pub(crate) fn unlock_with_code(
        &mut self,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<LockStatus, CoreError> {
        let secrets = self.authorize(password, code)?;
        self.enter_unlocked(secrets, password)?;
        Ok(self.lock_status())
    }

    /// The code that opens a spending window: checked against the unlocked
    /// vault's secret, no password and no KDF run.
    pub(crate) fn check_unlocked_code(&mut self, code: &str) -> Result<(), CoreError> {
        let secret = self
            .secrets()
            .and_then(|s| s.totp_secret())
            .map(|s| Zeroizing::new(*s))
            .ok_or(CoreError::WalletLocked)?;
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let mut env = self.code_env();
        let res = check_code(db, &secret, Some(code), &mut env);
        self.keep_code_env(&env);
        res
    }

    /// Bring the secrets held in memory in step with a vault update that
    /// was just written. Only the extension fields can have changed.
    fn mirror_secrets(&mut self, after: &VaultSecrets) {
        let Some(mine) = self.secrets_mut() else {
            return;
        };
        mine.set_account_xpub(after.account_xpub().map(str::to_owned));
        mine.set_ask_again(after.ask_again());
        match after.totp_secret() {
            Some(secret) => mine.set_second_factor(secret, after.reset_hash()),
            None => mine.clear_second_factor(),
        }
        mine.set_second_factor_reset(after.second_factor_reset());
    }

    /// One vault update whose closure may judge a code: the password opens
    /// the vault (one KDF run), `f` judges and changes the secrets, and
    /// when it is written the secrets held in memory follow.
    ///
    /// The code is only *judged* inside the vault update; its bookkeeping
    /// runs after the update has ended, so the strike for a wrong code is
    /// saved even though nothing is written, and an accepted code is used
    /// up only when the update was written (P6-V17-F1). A refused code
    /// answers before any other refusal. `f` runs again when the store
    /// starts the update again (the row changed under it, P6-V17-F1); the
    /// last run's verdict and secrets count.
    fn update_vault_checked(
        &mut self,
        password: &[u8],
        mut f: impl FnMut(&mut CodeJudge<'_>, &mut VaultSecrets) -> Result<(), Refusal>,
    ) -> Result<(), CoreError> {
        let env = self.code_env();
        let mut after: Option<VaultSecrets> = None;
        let (res, code_res, env) = {
            let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
            let mut judge = CodeJudge::new(db, env);
            let res: Result<Result<(), Refusal>, StoreError> = db.update_vault(password, |s| {
                after = None;
                f(&mut judge, s)?;
                after = Some(s.clone());
                Ok(())
            });
            let (code_res, env) = judge.settle(matches!(res, Ok(Ok(()))));
            (res, code_res, env)
        };
        self.keep_code_env(&env);
        code_res?;
        match res {
            Err(e) => Err(map_store(e)),
            Ok(Err(refusal)) => Err(refusal.into_error()),
            Ok(Ok(())) => {
                if let Some(after) = after {
                    self.mirror_secrets(&after);
                }
                Ok(())
            }
        }
    }

    /// "Ask again before sending": the vault half of
    /// [`Self::set_ask_again`]. Turning it off with two-step unlock on
    /// needs a code.
    pub(crate) fn write_ask_again(
        &mut self,
        on: bool,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<(), CoreError> {
        self.update_vault_checked(password, |judge, s| {
            if !on && let Some(secret) = s.totp_secret() {
                let secret = Zeroizing::new(*secret);
                if !judge.accepts(&secret, code) {
                    return Err(Refusal::Code);
                }
            }
            s.set_ask_again(on);
            Ok(())
        })
    }

    /// Show the recovery words: the password, and a code when two-step
    /// unlock is on — always, even inside an open spending window.
    pub(crate) fn export_words_with_code(
        &mut self,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<Zeroizing<Vec<String>>, CoreError> {
        let secrets = self.authorize(password, code)?;
        if secrets.mnemonic().is_empty() {
            return Err(CoreError::NoWords);
        }
        let words = std::str::from_utf8(secrets.mnemonic())
            .map_err(|_| CoreError::Other("stored mnemonic is not valid UTF-8".into()))?;
        Ok(Zeroizing::new(
            words.split_whitespace().map(str::to_owned).collect(),
        ))
    }

    /// Change the password; with two-step unlock on a code is checked
    /// between the old-password check and the commit, so a wrong old
    /// password says nothing about the code and a refused code writes
    /// nothing.
    ///
    /// P6-V09 + P6-V17c (findings 064, 066): the new password meets the
    /// rule first — `WeakPassword` before any KDF run and before the code
    /// is judged, so a weak new password never costs a code strike or uses
    /// a code up.
    pub(crate) fn change_password_with_code(
        &mut self,
        old_password: &[u8],
        new_password: &[u8],
        code: Option<&str>,
    ) -> Result<(), CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        // The API hands over a String's bytes, so this is always UTF-8.
        let new_text = std::str::from_utf8(new_password)
            .map_err(|_| CoreError::Other("the new password is not valid text".into()))?;
        crate::password_rule::enforce(new_text, self.wallet_name().unwrap_or_default())?;
        let env = self.code_env();
        let (res, code_res, env) = {
            let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
            // Judged inside the store's change, settled after it (see
            // `update_vault_checked`): a wrong code's strike is saved
            // although nothing is written, and an accepted code is used up
            // only when the new password was written.
            let mut judge = CodeJudge::new(db, env);
            let res = db.change_password_gated(old_password, new_password, &mut |s| match s
                .totp_secret()
            {
                None => true,
                Some(secret) => judge.accepts(secret, code),
            });
            let (code_res, env) = judge.settle(res.is_ok());
            (res, code_res, env)
        };
        self.keep_code_env(&env);
        code_res?;
        res.map_err(|e| match e {
            StoreError::Vault(VaultError::Refused) => CoreError::SecondFactorWrong,
            other => map_store(other),
        })
    }

    /// Start a setup: make the secret (and, for a wallet without recovery
    /// words, the one reset code) and hold them in memory only. Nothing is
    /// written until [`Self::confirm_second_factor_setup`]. The wallet must
    /// be unlocked and two-step unlock off. A second call replaces the
    /// first setup.
    pub(crate) fn begin_second_factor_setup(&mut self) -> Result<SecondFactorSetup, CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        let secrets = self.secrets().ok_or(CoreError::WalletLocked)?;
        if secrets.totp_secret().is_some() {
            return Err(already_on());
        }
        let has_words = !secrets.mnemonic().is_empty();
        let secret = TotpSecret::generate()
            .map_err(|_| CoreError::Other("the system random generator failed".into()))?;
        let (reset_code, reset_hash) = if has_words {
            (None, None)
        } else {
            let (shown, hash) = new_reset_code()?;
            (Some(shown), Some(hash))
        };
        let setup = SecondFactorSetup {
            setup_key: secret.display_key(),
            otpauth_uri: secret.otpauth_uri(self.wallet_name().unwrap_or("wallet")),
            reset_code,
        };
        self.pending_setup = Some(PendingSetup {
            secret,
            reset_hash,
            started: now(),
        });
        Ok(setup)
    }

    /// Finish a setup: only a correct code from the new secret turns
    /// two-step unlock on, and only the password writes it (one vault
    /// update). A wrong code here is no strike — the secret is on the
    /// screen. Abandoned, locked or timed out: nothing was written.
    pub(crate) fn confirm_second_factor_setup(
        &mut self,
        password: &[u8],
        code: &str,
    ) -> Result<LockStatus, CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        if !self.is_unlocked() {
            return Err(CoreError::WalletLocked);
        }
        let at = now();
        let Some(pending) = self.pending_setup.as_ref() else {
            return Err(CoreError::Other("Start the setup again.".into()));
        };
        let expired = pending.expired(at);
        let step = totp::verify(&pending.secret, code, at.wall);
        let secret = Zeroizing::new(*pending.secret.as_bytes());
        let reset_hash = pending.reset_hash;
        if expired {
            self.pending_setup = None;
            return Err(CoreError::Other(
                "The setup timed out. Start it again.".into(),
            ));
        }
        let Some(step) = step else {
            return Err(CoreError::SecondFactorWrong);
        };
        self.update_vault_checked(password, |_, s| {
            if s.totp_secret().is_some() {
                return Err(Refusal::AlreadyOn);
            }
            s.set_second_factor(&secret, reset_hash.as_ref());
            s.set_second_factor_reset(None);
            Ok(())
        })?;
        self.pending_setup = None;
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        // A stale last step from an earlier setup must not outlive it.
        db.clear_second_factor_state().map_err(map_store)?;
        db.record_code_ok(Some(step)).map_err(map_store)?;
        if let Some(s) = self.secrets() {
            self.heal_hint(s);
        }
        Ok(self.lock_status())
    }

    /// Turn two-step unlock off: the password and a current code.
    pub(crate) fn disable_second_factor(
        &mut self,
        password: &[u8],
        code: &str,
    ) -> Result<LockStatus, CoreError> {
        self.update_vault_checked(password, |judge, s| {
            let Some(secret) = s.totp_secret() else {
                return Err(Refusal::NotOn);
            };
            let secret = Zeroizing::new(*secret);
            if !judge.accepts(&secret, Some(code)) {
                return Err(Refusal::Code);
            }
            s.clear_second_factor();
            Ok(())
        })?;
        self.pending_setup = None;
        self.clear_code_memory();
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        db.clear_second_factor_state().map_err(map_store)?;
        Ok(self.lock_status())
    }

    /// Lost the authenticator: turn two-step unlock off with the password
    /// and the recovery words (plus the BIP39 passphrase, if the wallet has
    /// one). The words must give the vault's own seed. Works locked or
    /// unlocked and does not unlock. Any failure — wrong password, wrong
    /// words, a wallet without words — is one strike and the same error.
    pub(crate) fn reset_second_factor_with_words(
        &mut self,
        password: &[u8],
        words: &str,
        passphrase: &str,
    ) -> Result<(), CoreError> {
        self.reset_second_factor(password, ResetProof::Words { words, passphrase })
    }

    /// Lost the authenticator, a wallet without recovery words: turn
    /// two-step unlock off with the password and the one reset code shown
    /// at setup. Same rules as the words reset.
    pub(crate) fn reset_second_factor_with_code(
        &mut self,
        password: &[u8],
        reset_code: &str,
    ) -> Result<(), CoreError> {
        self.reset_second_factor(password, ResetProof::Code(reset_code))
    }

    fn reset_second_factor(
        &mut self,
        password: &[u8],
        proof: ResetProof<'_>,
    ) -> Result<(), CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let mut env = self.code_env();
        let wait = wait_left(db, &env)?;
        if wait > 0 {
            return Err(CoreError::SecondFactorWait { seconds: wait });
        }
        let (kind, at) = match proof {
            ResetProof::Words { .. } => (ResetKind::Words, env.now.wall),
            ResetProof::Code(_) => (ResetKind::Code, env.now.wall),
        };
        let mut after: Option<VaultSecrets> = None;
        let res = db.update_vault(password, |s| {
            if s.totp_secret().is_none() {
                return Err(Refusal::NotOn);
            }
            let matches = match &proof {
                ResetProof::Words { words, passphrase } => words_match(s, words, passphrase),
                ResetProof::Code(typed) => match (s.reset_hash(), reset_code_hash(typed)) {
                    (Some(stored), Some(typed)) => ct_eq(stored, &typed),
                    _ => false,
                },
            };
            if !matches {
                return Err(Refusal::NoMatch);
            }
            s.clear_second_factor();
            s.set_second_factor_reset(Some((i64::try_from(at).unwrap_or(i64::MAX), kind)));
            after = Some(s.clone());
            Ok(())
        });
        match res {
            // A wrong password and a wrong proof are the same failure: one
            // strike (saved now, after the refused update rolled back),
            // one error, nothing about which input was wrong.
            Err(StoreError::Vault(VaultError::Authentication)) | Ok(Err(Refusal::NoMatch)) => {
                let e = strike(db, &mut env, CoreError::SecondFactorWrong);
                self.keep_code_env(&env);
                Err(e)
            }
            Err(e) => Err(map_store(e)),
            Ok(Err(refusal)) => Err(refusal.into_error()),
            Ok(Ok(())) => {
                db.clear_second_factor_state().map_err(map_store)?;
                self.pending_setup = None;
                self.clear_code_memory();
                if let Some(after) = after {
                    self.mirror_secrets(&after);
                }
                Ok(())
            }
        }
    }
}

/// Which reset a wallet uses: its recovery words when it has them, else
/// the one reset code.
fn reset_kind_of(secrets: &VaultSecrets) -> ResetKind {
    if secrets.mnemonic().is_empty() {
        ResetKind::Code
    } else {
        ResetKind::Words
    }
}

/// The time of the newest height in the ledger's `height:time,…` record.
/// Anything malformed is `None` (it is only a hint for an error message).
fn newest_header_time(raw: &str) -> Option<u64> {
    raw.split(',')
        .filter_map(|pair| {
            let (h, t) = pair.split_once(':')?;
            Some((h.parse::<u64>().ok()?, t.parse::<u64>().ok()?))
        })
        .max_by_key(|(h, _)| *h)
        .map(|(_, t)| t)
}

/// Test seam (in-crate tests only): fix what the clock rule sees as the
/// newest block time and the sync state.
#[cfg(test)]
pub(crate) mod test_seam {
    use std::sync::Mutex;

    static CLOCK_REFERENCE: Mutex<Option<(Option<u64>, bool)>> = Mutex::new(None);

    pub(super) fn clock_reference() -> Option<(Option<u64>, bool)> {
        *CLOCK_REFERENCE.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `Some((tip_time, synced))` fixes the reference; `None` restores the
    /// real one.
    pub(crate) fn set_clock_reference(fixed: Option<(Option<u64>, bool)>) {
        *CLOCK_REFERENCE.lock().unwrap_or_else(|p| p.into_inner()) = fixed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-X51 (X38-R C1): Core's own refusal texts say 2FA, as the app
    /// and the CLI do. Red: the old "Two-step unlock is …" texts.
    #[test]
    fn refusal_texts_say_2fa() {
        assert_eq!(not_on().to_string(), "2FA is not on.");
        assert_eq!(already_on().to_string(), "2FA is already on.");
    }

    #[test]
    fn ct_eq_compares_whole_slices() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(&[7u8; 64], &[7u8; 64]));
        let mut other = [7u8; 64];
        for i in 0..64 {
            other[i] ^= 1;
            assert!(!ct_eq(&[7u8; 64], &other), "a difference at byte {i}");
            other[i] ^= 1;
        }
        assert!(!ct_eq(b"abc", b"abcd"));
    }

    #[test]
    fn the_clock_rule_is_one_sided() {
        let tip = 1_800_000_000u64;
        // No reference: never the clock.
        assert!(!clock_looks_off(tip, None, true));
        assert!(!clock_looks_off(0, None, false));
        // PC behind the newest block: more than two minutes is off.
        assert!(!clock_looks_off(tip - 120, Some(tip), false));
        assert!(clock_looks_off(tip - 121, Some(tip), false));
        assert!(clock_looks_off(tip - 7_200, Some(tip), true));
        // PC ahead: a block's age is normal — 20 or 30 minutes, an hour.
        assert!(!clock_looks_off(tip + 1_200, Some(tip), true));
        assert!(!clock_looks_off(tip + 1_800, Some(tip), true));
        assert!(!clock_looks_off(tip + 3_600, Some(tip), true));
        // More than an hour ahead of the network's own tip is off...
        assert!(clock_looks_off(tip + 3_601, Some(tip), true));
        assert!(clock_looks_off(tip + 7_200, Some(tip), true));
        // ...but only when synced: an old tip says nothing.
        assert!(!clock_looks_off(tip + 7_200, Some(tip), false));
        assert!(!clock_looks_off(tip + 3 * 86_400, Some(tip), false));
    }

    #[test]
    fn a_reset_code_is_24_base32_characters_and_hashes_as_typed() {
        let (shown, hash) = new_reset_code().unwrap();
        assert_eq!(shown.len(), 24 + 5, "24 characters in six groups of four");
        assert_eq!(shown.split(' ').count(), 6);
        assert!(shown.split(' ').all(|g| g.len() == 4));
        assert_eq!(reset_code_hash(&shown), Some(hash));
        // Lower case, hyphens, no separators: the same code.
        assert_eq!(reset_code_hash(&shown.to_lowercase()), Some(hash));
        assert_eq!(reset_code_hash(&shown.replace(' ', "-")), Some(hash));
        assert_eq!(reset_code_hash(&shown.replace(' ', "")), Some(hash));
        // Anything else is not a reset code.
        assert_eq!(reset_code_hash(""), None);
        assert_eq!(reset_code_hash("ABCD EFGH"), None);
        assert_eq!(reset_code_hash(&format!("{} ABCD", &*shown)), None);
        assert_eq!(reset_code_hash("0000 0000 0000 0000 0000 0000"), None);
        // Two codes differ, and so do their hashes.
        let (other, other_hash) = new_reset_code().unwrap();
        assert_ne!(*shown, *other);
        assert_ne!(hash, other_hash);
        // The hash is not the bare SHA-256 of the bytes (domain-separated).
        let bytes = totp::base32_decode(&shown.replace(' ', "")).unwrap();
        assert_ne!(sha256::Hash::hash(&bytes).to_byte_array(), hash);
    }

    #[test]
    fn the_newest_header_time_is_read_leniently() {
        assert_eq!(newest_header_time("100:5,300:9,200:7"), Some(9));
        assert_eq!(newest_header_time("42:1800000000"), Some(1_800_000_000));
        assert_eq!(newest_header_time(""), None);
        assert_eq!(newest_header_time("garbage"), None);
        assert_eq!(newest_header_time("1:x,2:-5"), None);
        assert_eq!(newest_header_time("1:10,oops,3:30"), Some(30));
    }

    #[test]
    fn the_setup_debug_shows_no_secret() {
        let setup = SecondFactorSetup {
            setup_key: Zeroizing::new("ABCD EFGH".into()),
            otpauth_uri: Zeroizing::new("otpauth://totp/x?secret=ABCDEFGH".into()),
            reset_code: Some(Zeroizing::new("WXYZ 2345".into())),
        };
        let text = format!("{setup:?}");
        assert!(!text.contains("ABCD"), "{text}");
        assert!(!text.contains("otpauth"), "{text}");
        assert!(!text.contains("WXYZ"), "{text}");
    }
}
