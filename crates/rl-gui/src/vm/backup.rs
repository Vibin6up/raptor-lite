//! The encrypted wallet-file backup and its restore (P6-V26b, finding 065
//! part A; the Core calls are P6-V23's `backup_wallet` / `restore_backup`).
//!
//! Two pieces:
//! - **Tools → "Back up the wallet file (encrypted)"** ([`BackupVm`], the
//!   `ToolsBackup` global): a path field prefilled with a suggested file in
//!   the home folder, the password box, the code box when two-step unlock
//!   is on (or Core asked for the code), one Back up button.
//! - **Welcome → "Restore from a backup file"** ([`RestoreBackupVm`], the
//!   `OnboardingRestoreBackup` global, `Screen::OnboardingRestoreBackup`):
//!   the backup's path, the wallet name, the backup's password. Success
//!   opens the wallet LOCKED on the lock screen.
//!
//! Secrets (008/009): each press reads the password (and code) into a
//! `SecretString` and clears the global at once, so the box is empty on
//! every outcome; the lock (`AppVm::clear_secret_globals`) and leaving
//! the screen (`wipe_left_route_secrets`) clear them too. Never (065): no
//! path, password or code in a log line, a toast or an error text — the
//! path shows only in the success line. Nothing here backs up on its own.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{BackupInfo, CoreError, SecretString, WalletInfo};
use slint::{ComponentHandle, SharedString};
use zeroize::Zeroizing;

use super::format::{TimeZone, civil_from_days, display_zone, local_days};
use super::lock::unlock_error_message;
use super::router::Screen;
use super::{AppVm, VmResult, flatten_result, with_vm};
use crate::{
    App, OnboardingRestoreBackup as RestoreBackupGlobal, OnboardingWelcome as WelcomeGlobal,
    ToolsBackup as ToolsBackupGlobal,
};

/// The backup file's extension (PLAN §4.7 names none; Core's tests use it).
pub const BACKUP_EXTENSION: &str = "rlbackup";
/// The suggested file's name stem when the wallet's name is not known yet
/// (Core has no wallet-name getter; a finished backup tells it).
pub const DEFAULT_STEM: &str = "raptor-lite-wallet";

/// `BackupFileExists` (the brief's words).
pub const FILE_EXISTS: &str = "A file with that name is already there. Pick another name.";
/// An empty path field.
pub const ENTER_BACKUP_PATH: &str = "Enter where to save the backup file.";
/// Core: no file name in the path.
pub const ENTER_FILE_NAME: &str = "Enter a file name for the backup.";
/// The backup could not be written (no folder, no permission, disk full).
pub const WRITE_FAILED: &str = "Couldn't save the backup there. Check the folder and try again.";
/// Any other refusal of `backup_wallet`.
pub const BACKUP_FAILED: &str = "Couldn't back up the wallet. Try again.";
/// The password box is empty.
pub const ENTER_PASSWORD: &str = "Enter the wallet password.";

/// `BackupDamaged` (the brief's words).
pub const DAMAGED: &str = "This file isn't a Raptor Lite backup, or it is damaged.";
/// `BackupTooNew` (the brief's words).
pub const TOO_NEW: &str =
    "This backup is from a newer version of Raptor Lite. Update the app first.";
/// `WalletAlreadyHere` (the brief's words).
pub const ALREADY_HERE: &str = "This wallet is already on this computer.";
/// A wallet with the typed name exists.
pub const NAME_TAKEN: &str = "A wallet with this name is already here. Pick another name.";
/// The wallet password of the backup is wrong.
pub const WRONG_PASSWORD: &str = "Wrong password";
/// An empty path field on the restore screen.
pub const ENTER_RESTORE_PATH: &str = "Enter the backup file's path.";
/// An empty password box on the restore screen.
pub const ENTER_BACKUP_PASSWORD: &str = "Enter the password the backup was made with.";
/// The backup file could not be read.
pub const READ_FAILED: &str = "Couldn't read that file. Check the path and try again.";
/// Core's one-wallet-per-folder rule.
pub const ONE_WALLET: &str =
    "A wallet already exists in this folder. Restart Raptor Lite to open it.";
/// Any other refusal of `restore_backup`.
pub const RESTORE_FAILED: &str = "Couldn't restore the backup. Try again.";
/// The toast over the lock screen after a restore (no path in it).
pub const RESTORED_NOTICE: &str =
    "Backup restored. Unlock it with its password; it catches up from where the backup was made.";

/// A Core answer for this module (through [`VmResult::Backup`]).
pub enum BackupResult {
    /// `lock_status().second_factor` read on entering Tools.
    TwoStep(bool),
    /// `backup_wallet` finished.
    Backup(Result<BackupInfo, CoreError>),
    /// `restore_backup` finished.
    Restore(Result<WalletInfo, CoreError>),
}

impl std::fmt::Debug for BackupResult {
    // Redacted: a result never prints a name, a path or an xpub.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TwoStep(on) => write!(f, "TwoStep({on})"),
            Self::Backup(r) => write!(f, "Backup(ok: {})", r.is_ok()),
            Self::Restore(r) => write!(f, "Restore(ok: {})", r.is_ok()),
        }
    }
}

/// "1 second" / "N seconds" (lock.rs's wording).
fn seconds_words(n: u64) -> String {
    if n == 1 {
        "1 second".to_owned()
    } else {
        format!("{n} seconds")
    }
}

/// The user's home folder (`$HOME`; `%USERPROFILE%` on Windows).
fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The suggested backup file: `<home>/<stem>-<YYYY-MM-DD>.rlbackup` (the
/// local date of `unix_secs` in `zone` — P6-V30b; P6-V30d/V44: the
/// effective display zone, `format::display_zone`, in production); a bare
/// file name without a home folder.
#[must_use]
pub fn suggested_path(
    home: Option<PathBuf>,
    stem: &str,
    unix_secs: i64,
    zone: &TimeZone,
) -> PathBuf {
    let (y, m, d) = civil_from_days(local_days(unix_secs, zone));
    let file = format!("{stem}-{y:04}-{m:02}-{d:02}.{BACKUP_EXTENSION}");
    match home {
        Some(h) => h.join(file),
        None => PathBuf::from(file),
    }
}

/// A file size in plain words ("812 bytes", "48.2 KB", "1.5 MB").
#[must_use]
pub fn size_words(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    #[allow(clippy::cast_precision_loss)] // display only
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

/// The Tools backup section's state.
#[derive(Default)]
pub struct BackupVm {
    path_error: String,
    password_error: String,
    code_error: String,
    done_text: String,
    in_flight: bool,
    /// The user typed in the path field: entering Tools keeps their text.
    path_edited: bool,
    /// Core's `lock_status().second_factor` (the last one read).
    hint_code: bool,
    /// Core answered a backup with a two-step answer.
    core_asked_code: bool,
    /// Core's code wait: the button is disabled until then.
    wait_until: Option<Instant>,
    wait_secs: u64,
    /// The wallet's name, once a finished backup told it.
    wallet_name: Option<String>,
}

impl BackupVm {
    /// The code box shows.
    #[must_use]
    pub fn code_shown(&self) -> bool {
        self.hint_code || self.core_asked_code
    }

    /// A backup is being written or a code wait runs.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.in_flight || self.wait_secs > 0
    }

    /// The code box's line: the wait counts down in V19a's words.
    fn code_line(&self) -> String {
        if self.wait_secs > 0 {
            format!(
                "Wait {}, then enter a new code.",
                seconds_words(self.wait_secs)
            )
        } else {
            self.code_error.clone()
        }
    }

    /// Clear every line (a new press, leaving the page, the lock).
    fn clear_lines(&mut self) {
        self.path_error.clear();
        self.password_error.clear();
        self.code_error.clear();
        self.done_text.clear();
    }

    /// Apply a finished backup; `path` is the field's text at the press.
    fn apply(&mut self, res: Result<BackupInfo, CoreError>, path: &str, now: Instant) {
        self.in_flight = false;
        let e = match res {
            Ok(info) => {
                if !info.wallet_name.is_empty() {
                    self.wallet_name = Some(info.wallet_name);
                }
                self.done_text = format!("Backup saved ({}) to {path}", size_words(info.bytes));
                return;
            }
            Err(e) => e,
        };
        match e {
            CoreError::BackupFileExists => self.path_error = FILE_EXISTS.to_owned(),
            CoreError::WrongPassword => self.password_error = unlock_error_message(&e),
            CoreError::SecondFactorRequired
            | CoreError::SecondFactorWrong
            | CoreError::ClockOff => {
                self.core_asked_code = true;
                self.code_error = unlock_error_message(&e);
            }
            CoreError::SecondFactorWait { seconds } => {
                self.core_asked_code = true;
                if seconds > 0 {
                    self.wait_until = Some(now + Duration::from_secs(seconds));
                    self.wait_secs = seconds;
                }
            }
            CoreError::Other(m) if m.starts_with("Choose a file name") => {
                self.path_error = ENTER_FILE_NAME.to_owned();
            }
            CoreError::Io(_) => self.path_error = WRITE_FAILED.to_owned(),
            CoreError::NoWallet | CoreError::NotStarted | CoreError::WalletFileChanged => {
                self.password_error = unlock_error_message(&e);
            }
            _ => self.path_error = BACKUP_FAILED.to_owned(),
        }
    }

    /// The 200 ms tick: recount the code wait. `true` = the line changed.
    fn tick(&mut self, now: Instant) -> bool {
        let Some(until) = self.wait_until else {
            return false;
        };
        let left = until.saturating_duration_since(now);
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        if secs == 0 {
            self.wait_until = None;
        }
        let changed = secs != self.wait_secs;
        self.wait_secs = secs;
        changed
    }
}

/// The restore-from-backup screen's state.
#[derive(Default)]
pub struct RestoreBackupVm {
    path_error: String,
    name_error: String,
    password_error: String,
    form_error: String,
    in_flight: bool,
}

impl RestoreBackupVm {
    fn clear_lines(&mut self) {
        self.path_error.clear();
        self.name_error.clear();
        self.password_error.clear();
        self.form_error.clear();
    }

    /// Apply a refused restore (success is handled by the app VM).
    fn apply_error(&mut self, e: &CoreError) {
        match e {
            CoreError::BackupDamaged => self.path_error = DAMAGED.to_owned(),
            CoreError::BackupTooNew => self.path_error = TOO_NEW.to_owned(),
            CoreError::Io(_) => self.path_error = READ_FAILED.to_owned(),
            CoreError::WrongPassword => self.password_error = WRONG_PASSWORD.to_owned(),
            CoreError::WalletAlreadyHere => self.form_error = ALREADY_HERE.to_owned(),
            CoreError::Other(m) if m.starts_with("A wallet with this name") => {
                self.name_error = NAME_TAKEN.to_owned();
            }
            CoreError::Other(m) if m.starts_with("a wallet already exists") => {
                self.form_error = ONE_WALLET.to_owned();
            }
            _ => self.form_error = RESTORE_FAILED.to_owned(),
        }
    }
}

impl AppVm {
    /// The Tools backup section's state (a read-only test hook).
    #[must_use]
    pub fn backup(&self) -> &BackupVm {
        &self.backup
    }

    /// Push the backup section's state into the `ToolsBackup` global.
    pub(super) fn sync_backup(&self) {
        let g = self.app.global::<ToolsBackupGlobal>();
        let b = &self.backup;
        g.set_path_error(b.path_error.as_str().into());
        g.set_password_error(b.password_error.as_str().into());
        g.set_code_error(b.code_line().into());
        g.set_done_text(b.done_text.as_str().into());
        g.set_code_shown(b.code_shown());
        g.set_busy(b.busy());
    }

    /// Push the restore screen's state into its global.
    pub(super) fn sync_restore_backup(&self) {
        let g = self.app.global::<RestoreBackupGlobal>();
        let r = &self.restore_backup;
        g.set_path_error(r.path_error.as_str().into());
        g.set_name_error(r.name_error.as_str().into());
        g.set_password_error(r.password_error.as_str().into());
        g.set_form_error(r.form_error.as_str().into());
        g.set_busy(r.in_flight);
    }

    /// Entering Tools: suggest a file (unless the user typed one) and read
    /// whether two-step unlock is on (the code box).
    pub(super) fn enter_backup(&mut self) {
        if !self.backup.path_edited {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
            let stem = self.backup.wallet_name.as_deref().unwrap_or(DEFAULT_STEM);
            let path = suggested_path(home_dir(), stem, now, &display_zone());
            self.app
                .global::<ToolsBackupGlobal>()
                .set_path(path.to_string_lossy().as_ref().into());
        }
        self.sync_backup();
        let Some(h) = &self.handle else { return };
        let tx = self.results_tx.clone();
        h.clone().call(
            |core, _rt| core.lock_status(),
            move |res| {
                if let Ok(st) = res {
                    let _ = tx.send(VmResult::Backup(BackupResult::TwoStep(st.second_factor)));
                }
            },
        );
    }

    /// Leaving Tools or the lock: the boxes empty and the lines clear (the
    /// success line names the path).
    pub(super) fn backup_on_leave(&mut self) {
        let g = self.app.global::<ToolsBackupGlobal>();
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        self.backup.clear_lines();
        self.sync_backup();
    }

    /// Leaving the restore screen: the password box empties, the lines clear.
    pub(super) fn restore_backup_on_leave(&mut self) {
        self.app
            .global::<RestoreBackupGlobal>()
            .set_password(SharedString::new());
        self.restore_backup.clear_lines();
        self.sync_restore_backup();
    }

    fn backup_path_edited(&mut self) {
        self.note_activity();
        self.backup.path_edited = true;
        if !self.backup.path_error.is_empty() || !self.backup.done_text.is_empty() {
            self.backup.path_error.clear();
            self.backup.done_text.clear();
            self.sync_backup();
        }
    }

    /// Back up: read the boxes into secrets, clear them at once, call Core.
    fn backup_pressed(&mut self) {
        self.note_activity();
        if self.backup.busy() {
            return; // the button is disabled anyway
        }
        let g = self.app.global::<ToolsBackupGlobal>();
        let password: SecretString = Zeroizing::new(g.get_password().to_string());
        let code: Option<SecretString> = self
            .backup
            .code_shown()
            .then(|| Zeroizing::new(g.get_code().to_string()))
            .filter(|c| !c.is_empty());
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        let path = g.get_path().trim().to_owned();
        self.backup.clear_lines();
        if path.is_empty() {
            self.backup.path_error = ENTER_BACKUP_PATH.to_owned();
            self.sync_backup();
            return;
        }
        if password.is_empty() {
            self.backup.password_error = ENTER_PASSWORD.to_owned();
            self.sync_backup();
            return;
        }
        self.backup.in_flight = true;
        self.sync_backup();
        let tx = self.results_tx.clone();
        let Some(h) = &self.handle else {
            let _ = tx.send(VmResult::Backup(BackupResult::Backup(Err(
                CoreError::NotStarted,
            ))));
            return;
        };
        let dest = PathBuf::from(path);
        h.clone().call(
            move |core, rt| rt.block_on(core.backup_wallet(dest, password, code)),
            move |res| {
                let _ = tx.send(VmResult::Backup(BackupResult::Backup(flatten_result(res))));
            },
        );
    }

    fn restore_backup_edited(&mut self) {
        self.note_activity();
        let r = &mut self.restore_backup;
        if !r.path_error.is_empty() || !r.name_error.is_empty() || !r.form_error.is_empty() {
            r.path_error.clear();
            r.name_error.clear();
            r.form_error.clear();
            self.sync_restore_backup();
        }
    }

    /// Restore: check the fields, read the password, clear it, call Core.
    fn restore_backup_requested(&mut self) {
        self.note_activity();
        if self.restore_backup.in_flight {
            return;
        }
        let g = self.app.global::<RestoreBackupGlobal>();
        let password: SecretString = Zeroizing::new(g.get_password().to_string());
        g.set_password(SharedString::new());
        let path = g.get_path().trim().to_owned();
        let name = g.get_name().trim().to_owned();
        let r = &mut self.restore_backup;
        r.clear_lines();
        if path.is_empty() {
            r.path_error = ENTER_RESTORE_PATH.to_owned();
        }
        if let Some(ne) = rl_core::wallet_name_error(&name) {
            r.name_error = ne.message().to_owned();
        }
        if password.is_empty() {
            r.password_error = ENTER_BACKUP_PASSWORD.to_owned();
        }
        if !r.path_error.is_empty() || !r.name_error.is_empty() || !r.password_error.is_empty() {
            self.sync_restore_backup();
            return;
        }
        r.in_flight = true;
        self.sync_restore_backup();
        let tx = self.results_tx.clone();
        let Some(h) = &self.handle else {
            let _ = tx.send(VmResult::Backup(BackupResult::Restore(Err(
                CoreError::NotStarted,
            ))));
            return;
        };
        let src = PathBuf::from(path);
        h.clone().call(
            move |core, rt| rt.block_on(core.restore_backup(src, name, password)),
            move |res| {
                let _ = tx.send(VmResult::Backup(BackupResult::Restore(flatten_result(res))));
            },
        );
    }

    fn restore_backup_cancelled(&mut self) {
        self.note_activity();
        if self.restore_backup.in_flight {
            return;
        }
        // Leaving the screen wipes its password (wipe_left_route_secrets).
        if self.router.go_back().is_none() {
            self.router.reset_root(Screen::OnboardingWelcome);
        }
        self.sync_all();
    }

    /// A Core answer for this module (from `pump_results`).
    pub(super) fn apply_backup_result(&mut self, r: BackupResult) {
        match r {
            BackupResult::TwoStep(on) => {
                self.backup.hint_code = on;
                self.sync_backup();
            }
            BackupResult::Backup(res) => {
                // Both boxes empty on every outcome (008/009; they cleared
                // at the press too).
                let g = self.app.global::<ToolsBackupGlobal>();
                g.set_password(SharedString::new());
                g.set_code(SharedString::new());
                let path = g.get_path().to_string();
                self.backup.apply(res, &path, Instant::now());
                self.sync_backup();
            }
            BackupResult::Restore(res) => {
                self.restore_backup.in_flight = false;
                let g = self.app.global::<RestoreBackupGlobal>();
                g.set_password(SharedString::new());
                match res {
                    Ok(_info) => {
                        g.set_path(SharedString::new());
                        g.set_name(SharedString::new());
                        self.restore_backup.clear_lines();
                        self.sync_restore_backup();
                        // The wallet now exists (locked): the services load
                        // may go out (as the other onboarding ends do).
                        self.services_retry.reset();
                        // The lock screen is the new root: after the unlock
                        // there is nothing to go back to, and Home follows.
                        self.router.reset_root(Screen::Lock);
                        // TODO(P6-V21): the 2FA nudge after a backup restore (only when two-step unlock is off).
                        self.push_toast(super::Toast {
                            kind: super::ToastKind::Info,
                            message: RESTORED_NOTICE.to_owned(),
                            sticky: false,
                        });
                        self.show_lock();
                    }
                    Err(e) => {
                        self.restore_backup.apply_error(&e);
                        self.sync_restore_backup();
                    }
                }
            }
        }
    }

    /// The 200 ms tick: the code wait counts down.
    pub(super) fn backup_tick(&mut self, now: Instant) {
        if self.backup.tick(now) {
            self.sync_backup();
        }
    }
}

/// Wire the Tools backup section, the welcome screen's "Restore from a
/// backup file" and the restore screen to the app VM.
pub fn wire_backup(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<ToolsBackupGlobal>();
    let v = vm.clone();
    g.on_path_edited(move |_t| with_vm(&v, AppVm::backup_path_edited));
    let v = vm.clone();
    g.on_backup_pressed(move || with_vm(&v, AppVm::backup_pressed));

    let v = vm.clone();
    app.global::<WelcomeGlobal>()
        .on_restore_backup_selected(move || {
            with_vm(&v, |vm| vm.navigate(Screen::OnboardingRestoreBackup));
        });

    let r = app.global::<RestoreBackupGlobal>();
    let v = vm.clone();
    r.on_path_edited(move |_t| with_vm(&v, AppVm::restore_backup_edited));
    let v = vm.clone();
    r.on_name_edited(move |_t| with_vm(&v, AppVm::restore_backup_edited));
    let v = vm.clone();
    r.on_restore_requested(move || with_vm(&v, AppVm::restore_backup_requested));
    let v = vm.clone();
    r.on_cancel_requested(move || with_vm(&v, AppVm::restore_backup_cancelled));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suggested_file_is_in_home_with_the_date() {
        // 2026-11-24 00:00:00 UTC.
        let utc = &TimeZone::UTC;
        let p = suggested_path(Some(PathBuf::from("/home/u")), "alpha", 1_795_478_400, utc);
        assert_eq!(p, PathBuf::from("/home/u/alpha-2026-11-24.rlbackup"));
        // P6-V30b: the LOCAL date — still the 23rd in New York (UTC−5).
        let new_york = super::super::format::zone_by_id("America/New_York").expect("tzdb");
        let p = suggested_path(
            Some(PathBuf::from("/home/u")),
            "alpha",
            1_795_478_400,
            &new_york,
        );
        assert_eq!(p, PathBuf::from("/home/u/alpha-2026-11-23.rlbackup"));
        let bare = suggested_path(None, DEFAULT_STEM, 0, utc);
        assert_eq!(
            bare,
            PathBuf::from("raptor-lite-wallet-1970-01-01.rlbackup")
        );
    }

    #[test]
    fn sizes_read_in_plain_words() {
        assert_eq!(size_words(812), "812 bytes");
        assert_eq!(size_words(49_357), "48.2 KB");
        assert_eq!(size_words(1_572_864), "1.5 MB");
    }

    #[test]
    fn the_code_wait_counts_down_and_ends() {
        let mut b = BackupVm::default();
        let t0 = Instant::now();
        b.apply(Err(CoreError::SecondFactorWait { seconds: 2 }), "x", t0);
        assert!(b.code_shown() && b.busy());
        assert_eq!(b.code_line(), "Wait 2 seconds, then enter a new code.");
        assert!(b.tick(t0 + Duration::from_millis(1_100)));
        assert_eq!(b.code_line(), "Wait 1 second, then enter a new code.");
        b.tick(t0 + Duration::from_secs(2));
        assert!(!b.busy());
        assert_eq!(b.code_line(), "");
    }

    #[test]
    fn each_refusal_lands_on_its_box_without_the_path() {
        let mut b = BackupVm::default();
        b.apply(
            Err(CoreError::BackupFileExists),
            "/secret/place",
            Instant::now(),
        );
        assert_eq!(b.path_error, FILE_EXISTS);
        assert!(b.done_text.is_empty());
        let mut r = RestoreBackupVm::default();
        r.apply_error(&CoreError::BackupDamaged);
        assert_eq!(r.path_error, DAMAGED);
        r.apply_error(&CoreError::WalletAlreadyHere);
        assert_eq!(r.form_error, ALREADY_HERE);
    }
}
