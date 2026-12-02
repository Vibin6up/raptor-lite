//! The encrypted wallet-file backup and its restore (P6-V26b, finding 065
//! part A; the Core calls are P6-V23's `backup_wallet` / `restore_backup`).
//!
//! Two pieces:
//! - **Tools → "Back up the wallet file (encrypted)"** ([`BackupVm`], the
//!   `ToolsBackup` global): the password box, the code box when two-step
//!   unlock is on (or Core asked for the code), one "Save wallet file…"
//!   button. P6-V48 (the owner, 11-24): the button opens the system's Save
//!   dialog ([`super::file_dialog`]) on the suggested file name; the chosen
//!   file is then written. Cancel writes nothing and says nothing.
//! - **Welcome → "Import a Key or Wallet" → "Raptor Lite backup file"**
//!   ([`RestoreBackupVm`], the
//!   `OnboardingRestoreBackup` global, `Screen::OnboardingRestoreBackup`;
//!   P6-X165 moved the entry onto the chooser page):
//!   "Choose wallet file…" (the system's Open dialog, P6-V48), the wallet
//!   name, the backup's password. Success opens the wallet LOCKED on the
//!   lock screen.
//!
//! Overwriting (P6-V48): the Save dialog asks before it returns an existing
//! file, so that file is the user's to replace — unless it is inside the
//! app's data folder (P6-X13: [`in_data_folder`], refused before Core is
//! asked, so Core's live wallet file is never the target; Core refuses it
//! again, `BackupInDataFolder`, P6-X29). Core's `backup_wallet`
//! never replaces anything, so the backup goes to a new owner-only file
//! beside it and one rename puts it in place ([`replace_with_backup`]): the
//! old file stays whole until the new one is complete. Only a file that
//! was there when the dialog answered is replaced (P6-X29, delta a3 GPT
//! F1): a name the dialog returned free goes through Core's own
//! no-overwrite move, so a file that appears there meanwhile is kept.
//!
//! Secrets (008/009): when the dialog returns a file, the password (and
//! code) go into a `SecretString` and the global clears at once, so the box
//! is empty on every outcome of a backup — Cancel and "no dialog" included
//! (P6-X29, delta a3 GPT F4); the lock
//! (`AppVm::clear_secret_globals`) and leaving the screen
//! (`wipe_left_route_secrets`) clear them too. Never (065): no path,
//! password or code in a log line, a toast or an error text — the success
//! line names the file only, never its folder. Nothing here backs up on its
//! own.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{BackupInfo, CoreError, SecretString, WalletInfo};
use slint::{ComponentHandle, SharedString};
use zeroize::Zeroizing;

use super::file_dialog::{ALL_FILES, FileFilter, IN_DATA_FOLDER, NO_DIALOG, in_data_folder};
use super::format::{TimeZone, civil_from_days, display_zone, local_days};
use super::lock::unlock_error_message;
use super::router::Screen;
use super::{AppVm, VmResult, flatten_result, with_vm};
use crate::{
    App, OnboardingImportChoose as ImportChooseGlobal,
    OnboardingRestoreBackup as RestoreBackupGlobal, ToolsBackup as ToolsBackupGlobal,
};

/// The backup file's extension (PLAN §4.7 names none; Core's tests use it).
pub const BACKUP_EXTENSION: &str = "rlbackup";
/// The suggested file's name stem when the wallet's name is not known yet
/// (Core has no wallet-name getter; a finished backup tells it).
pub const DEFAULT_STEM: &str = "raptor-lite-wallet";
/// The Save and Open dialogs' file type (P6-V48).
pub const BACKUP_FILTER: FileFilter = FileFilter {
    name: "Raptor Lite backup",
    extensions: &[BACKUP_EXTENSION],
};
/// The restore's Open dialog (P6-X29, delta a3 F2): the backup filter
/// first (the view it opens on), then every file — a backup may carry any
/// name, and the screen has no typed path since V48.
pub const RESTORE_FILTERS: [FileFilter; 2] = [BACKUP_FILTER, ALL_FILES];

/// `BackupFileExists`: only for a name the dialog never asked about (the
/// `.rlbackup` the VM adds to a name without an extension).
pub const FILE_EXISTS: &str = "A file with that name is already there. Pick another name.";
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
/// `BackupOldFormat` (P6-X02: a version 1 file from a test build; Core's
/// own words).
pub const OLD_FORMAT: &str = "This backup was made by an early test version of Raptor Lite and can't be restored. Open the wallet in Raptor Lite and make a new backup.";
/// `WalletAlreadyHere` (the brief's words).
pub const ALREADY_HERE: &str = "This wallet is already on this computer.";
/// A wallet with the typed name exists.
pub const NAME_TAKEN: &str = "A wallet with this name is already here. Pick another name.";
/// The restore's `WrongPassword`: the password is wrong — or the file's
/// password-check header is damaged, which reads the same (the store
/// cannot tell the two apart there; P6-X29, delta a3 GPT F7).
pub const WRONG_PASSWORD: &str = "Wrong password, or the backup file is damaged.";
/// No backup file chosen yet on the restore screen (the line under the
/// "Choose wallet file…" button).
pub const NO_FILE_CHOSEN: &str = "No file chosen yet.";
/// Restore pressed before a file was chosen.
pub const CHOOSE_BACKUP_FILE: &str = "Choose the backup file.";
/// An empty password box on the restore screen.
pub const ENTER_BACKUP_PASSWORD: &str = "Enter the password the backup was made with.";
/// The backup file could not be read.
pub const READ_FAILED: &str = "Couldn't read that file. Try again or choose another file.";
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
    /// The Save dialog's answer (P6-V48): the file to write and whether a
    /// file was there when the dialog answered (read on the dialog's own
    /// thread, at once: only then did the dialog ask to replace it;
    /// P6-X29), or `None` (cancelled).
    SaveChosen(Option<(PathBuf, bool)>),
    /// The Open dialog's answer on the restore screen (P6-V48).
    OpenChosen(Option<PathBuf>),
}

impl std::fmt::Debug for BackupResult {
    // Redacted: a result never prints a name, a path or an xpub.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TwoStep(on) => write!(f, "TwoStep({on})"),
            Self::Backup(r) => write!(f, "Backup(ok: {})", r.is_ok()),
            Self::Restore(r) => write!(f, "Restore(ok: {})", r.is_ok()),
            Self::SaveChosen(p) => write!(f, "SaveChosen(chosen: {})", p.is_some()),
            Self::OpenChosen(p) => write!(f, "OpenChosen(chosen: {})", p.is_some()),
        }
    }
}

/// A path's file name for the screen (never its folder).
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where the backup of a chosen file goes (P6-V48), and whether a file
/// there may be replaced. The dialog's own path may, when a file was there
/// as it answered (`existed`): the Save dialog asked about that file. A
/// name it returned free was never asked about (P6-X29, delta a3 GPT F1),
/// and neither was a name without an extension, which gets `.rlbackup`
/// (the Open dialog's first filter): both are written only when free
/// (Core's no-overwrite rule), so a file that appears there after the
/// dialog answered is kept.
#[must_use]
pub fn backup_target(chosen: PathBuf, existed: bool) -> (PathBuf, bool) {
    if chosen.extension().is_some() {
        (chosen, existed)
    } else {
        let mut p = chosen.into_os_string();
        p.push(".");
        p.push(BACKUP_EXTENSION);
        (PathBuf::from(p), false)
    }
}

/// A temporary name beside the target, never reused in this process.
fn temp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(".rl-save-{}-{nanos:x}-{n}.tmp", std::process::id())
}

/// Write a backup to `dest`, replacing a file there atomically (P6-V48):
/// `write` (Core's `backup_wallet`) makes a NEW owner-only file under a
/// temporary name in the same folder — flushed, 0600 on Unix from creation
/// — then one rename puts it at `dest`. On any error the file at `dest`
/// stays as it was and no temporary file stays. Error texts carry no path.
///
/// # Errors
/// `write`'s error, or `CoreError::Io` when the rename fails.
pub fn replace_with_backup(
    dest: &Path,
    write: impl FnOnce(PathBuf) -> Result<BackupInfo, CoreError>,
) -> Result<BackupInfo, CoreError> {
    if dest.file_name().is_none() {
        return Err(CoreError::Other(
            "Choose a file name for the backup.".into(),
        ));
    }
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let temp = dir.join(temp_name());
    // Core leaves nothing at `temp` on an error.
    let info = write(temp.clone())?;
    if let Err(e) = std::fs::rename(&temp, dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(CoreError::Io(e.kind().to_string()));
    }
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        // The rename itself reaches the disk (best effort, as Core's own).
        let _ = d.sync_all();
    }
    Ok(info)
}

/// "1 second" / "N seconds" (lock.rs's wording).
fn seconds_words(n: u64) -> String {
    if n == 1 {
        crate::i18n::tr("1 second").into_owned()
    } else {
        let n = n.to_string();
        crate::i18n::tr_args("{} seconds", &[&n])
    }
}

/// The suggested backup file: `<home>/<stem>-<YYYY-MM-DD>.rlbackup` (the
/// local date of `unix_secs` in `zone` — P6-V30b; P6-V30d/V44: the
/// effective display zone, `format::display_zone`, in production); a bare
/// file name without a home folder. The Save dialog gets the bare name
/// (P6-V48: the dialog picks the folder).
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
        let s = bytes.to_string();
        crate::i18n::tr_args("{} bytes", &[&s])
    } else if b < KB * KB {
        let s = format!("{:.1}", b / KB);
        crate::i18n::tr_args("{} KB", &[&s])
    } else {
        let s = format!("{:.1}", b / (KB * KB));
        crate::i18n::tr_args("{} MB", &[&s])
    }
}

/// The Tools backup section's state.
#[derive(Default)]
pub struct BackupVm {
    file_error: String,
    password_error: String,
    code_error: String,
    done_text: String,
    in_flight: bool,
    /// The Save dialog is open (its answer has not come back yet).
    dialog_open: bool,
    /// The page was left or locked while the dialog was open: its answer
    /// is dropped when it comes.
    dialog_dropped: bool,
    /// The file being written (its name only, for the success line).
    saving_name: String,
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

    /// The Save dialog is open (its answer has not come back yet).
    #[must_use]
    pub fn save_dialog_open(&self) -> bool {
        self.dialog_open
    }

    /// The Save dialog is open, a backup is being written or a code wait
    /// runs.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.in_flight || self.dialog_open || self.wait_secs > 0
    }

    /// The code box's line: the wait counts down in V19a's words.
    fn code_line(&self) -> String {
        if self.wait_secs > 0 {
            crate::i18n::tr_args(
                "Wait {}, then enter a new code.",
                &[&seconds_words(self.wait_secs)],
            )
        } else {
            self.code_error.clone()
        }
    }

    /// Clear every line (a new press, leaving the page, the lock).
    fn clear_lines(&mut self) {
        self.file_error.clear();
        self.password_error.clear();
        self.code_error.clear();
        self.done_text.clear();
    }

    /// The Save dialog's name: `<wallet>-<date>.rlbackup` (the default stem
    /// until a finished backup told the wallet's name); the date is the
    /// local day in `zone` (`format::display_zone` in production, V44 — P6-X13
    /// item 4 pins it with an injected zone).
    fn suggested_name(&self, unix_secs: i64, zone: &TimeZone) -> String {
        let stem = self.wallet_name.as_deref().unwrap_or(DEFAULT_STEM);
        suggested_path(None, stem, unix_secs, zone)
            .to_string_lossy()
            .into_owned()
    }

    /// Apply a finished backup; `name` is the written file's name (no
    /// folder: the success line names the file only).
    fn apply(&mut self, res: Result<BackupInfo, CoreError>, name: &str, now: Instant) {
        self.in_flight = false;
        let e = match res {
            Ok(info) => {
                if !info.wallet_name.is_empty() {
                    self.wallet_name = Some(info.wallet_name);
                }
                self.done_text = crate::i18n::tr_args(
                    "Backup saved ({}) as {}",
                    &[&size_words(info.bytes), name],
                );
                return;
            }
            Err(e) => e,
        };
        match e {
            CoreError::BackupFileExists => {
                self.file_error = crate::i18n::tr(FILE_EXISTS).into_owned()
            }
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
                self.file_error = crate::i18n::tr(ENTER_FILE_NAME).into_owned();
            }
            // P6-X13 / P6-X29: a target in the data folder (the VM's own
            // check or Core's).
            CoreError::BackupInDataFolder => {
                self.file_error = crate::i18n::tr(IN_DATA_FOLDER).into_owned()
            }
            CoreError::Io(_) => self.file_error = crate::i18n::tr(WRITE_FAILED).into_owned(),
            CoreError::NoWallet | CoreError::NotStarted | CoreError::WalletFileChanged => {
                self.password_error = unlock_error_message(&e);
            }
            _ => self.file_error = crate::i18n::tr(BACKUP_FAILED).into_owned(),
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
    /// The backup file the Open dialog returned (P6-V48).
    chosen: Option<PathBuf>,
    file_error: String,
    name_error: String,
    password_error: String,
    form_error: String,
    in_flight: bool,
    /// The Open dialog is open (its answer has not come back yet).
    dialog_open: bool,
    /// The screen was left while the dialog was open: its answer is
    /// dropped when it comes.
    dialog_dropped: bool,
}

impl RestoreBackupVm {
    /// The Open dialog is open or a restore runs: the form is disabled.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.in_flight || self.dialog_open
    }

    /// The chosen file's name (never its folder), or [`NO_FILE_CHOSEN`].
    fn file_text(&self) -> String {
        self.chosen.as_deref().map_or_else(
            || crate::i18n::tr(NO_FILE_CHOSEN).into_owned(),
            file_name_of,
        )
    }

    fn clear_lines(&mut self) {
        self.file_error.clear();
        self.name_error.clear();
        self.password_error.clear();
        self.form_error.clear();
    }

    /// Apply a refused restore (success is handled by the app VM).
    fn apply_error(&mut self, e: &CoreError) {
        match e {
            CoreError::BackupDamaged => self.file_error = crate::i18n::tr(DAMAGED).into_owned(),
            CoreError::BackupTooNew => self.file_error = crate::i18n::tr(TOO_NEW).into_owned(),
            CoreError::BackupOldFormat => {
                self.file_error = crate::i18n::tr(OLD_FORMAT).into_owned()
            }
            CoreError::Io(_) => self.file_error = crate::i18n::tr(READ_FAILED).into_owned(),
            CoreError::WrongPassword => {
                self.password_error = crate::i18n::tr(WRONG_PASSWORD).into_owned()
            }
            CoreError::WalletAlreadyHere => {
                self.form_error = crate::i18n::tr(ALREADY_HERE).into_owned()
            }
            CoreError::Other(m) if m.starts_with("A wallet with this name") => {
                self.name_error = crate::i18n::tr(NAME_TAKEN).into_owned();
            }
            CoreError::Other(m) if m.starts_with("a wallet already exists") => {
                self.form_error = crate::i18n::tr(ONE_WALLET).into_owned();
            }
            _ => self.form_error = crate::i18n::tr(RESTORE_FAILED).into_owned(),
        }
    }
}

impl AppVm {
    /// The Tools backup section's state (a read-only test hook).
    #[must_use]
    pub fn backup(&self) -> &BackupVm {
        &self.backup
    }

    /// The restore-from-backup screen's state (a read-only test hook).
    #[must_use]
    pub fn restore_backup(&self) -> &RestoreBackupVm {
        &self.restore_backup
    }

    /// Push the backup section's state into the `ToolsBackup` global.
    pub(super) fn sync_backup(&self) {
        let g = self.app.global::<ToolsBackupGlobal>();
        let b = &self.backup;
        g.set_file_error(crate::i18n::tr_dyn(&b.file_error).into());
        g.set_password_error(crate::i18n::tr_dyn(&b.password_error).into());
        g.set_code_error(crate::i18n::tr_dyn(&b.code_line()).into());
        g.set_done_text(b.done_text.as_str().into());
        g.set_code_shown(b.code_shown());
        g.set_busy(b.busy());
    }

    /// Push the restore screen's state into its global.
    pub(super) fn sync_restore_backup(&self) {
        let g = self.app.global::<RestoreBackupGlobal>();
        let r = &self.restore_backup;
        g.set_file_text(r.file_text().into());
        g.set_file_error(crate::i18n::tr_dyn(&r.file_error).into());
        g.set_name_error(crate::i18n::tr_dyn(&r.name_error).into());
        g.set_password_error(crate::i18n::tr_dyn(&r.password_error).into());
        g.set_form_error(crate::i18n::tr_dyn(&r.form_error).into());
        g.set_busy(r.busy());
    }

    /// Entering Tools: read whether two-step unlock is on (the code box).
    pub(super) fn enter_backup(&mut self) {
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

    /// Leaving Tools or the lock: the boxes empty and the lines clear; an
    /// open Save dialog's answer will be dropped (P6-V48).
    pub(super) fn backup_on_leave(&mut self) {
        let g = self.app.global::<ToolsBackupGlobal>();
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        self.backup.dialog_dropped = self.backup.dialog_open;
        self.backup.clear_lines();
        self.sync_backup();
    }

    /// Leaving the restore screen: the password box empties, the lines
    /// clear; an open Open dialog's answer will be dropped (P6-V48).
    pub(super) fn restore_backup_on_leave(&mut self) {
        self.app
            .global::<RestoreBackupGlobal>()
            .set_password(SharedString::new());
        self.restore_backup.dialog_dropped = self.restore_backup.dialog_open;
        self.restore_backup.clear_lines();
        self.sync_restore_backup();
    }

    /// "Save wallet file…" (or Enter in a box): an empty password box asks
    /// for the password; otherwise the system's Save dialog opens on the
    /// suggested name (P6-V48). The boxes keep their text until the dialog
    /// answers ([`Self::backup_file_chosen`]). The answer carries whether
    /// the file was there at that moment, read on the dialog's thread
    /// (P6-X29: only that file may be replaced).
    fn backup_pressed(&mut self) {
        self.note_activity();
        if self.backup.busy() {
            return; // the button is disabled anyway
        }
        self.backup.clear_lines();
        if self
            .app
            .global::<ToolsBackupGlobal>()
            .get_password()
            .is_empty()
        {
            self.backup.password_error = crate::i18n::tr(ENTER_PASSWORD).into_owned();
            self.sync_backup();
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
        let name = self.backup.suggested_name(now, &display_zone());
        self.backup.dialog_open = true;
        self.sync_backup();
        let tx = self.results_tx.clone();
        self.file_dialog.save_file(
            self.app.window(),
            &name,
            BACKUP_FILTER,
            Box::new(move |chosen| {
                // At once, while the dialog's own overwrite question is
                // still the latest look at that name.
                let picked = chosen.map(|p| {
                    let existed = std::fs::symlink_metadata(&p).is_ok();
                    (p, existed)
                });
                let _ = tx.send(VmResult::Backup(BackupResult::SaveChosen(picked)));
            }),
        );
    }

    /// The Save dialog answered. Cancel writes nothing and says nothing
    /// (P6-X13: unless no dialog could open — then [`NO_DIALOG`]), and both
    /// boxes empty (P6-X29, delta a3 GPT F4: no secret waits in the form
    /// after the try ended); a file: read the boxes into secrets, clear
    /// them at once, call Core.
    fn backup_file_chosen(&mut self, chosen: Option<(PathBuf, bool)>) {
        self.backup.dialog_open = false;
        if std::mem::take(&mut self.backup.dialog_dropped) {
            self.sync_backup();
            return;
        }
        let g = self.app.global::<ToolsBackupGlobal>();
        let Some((chosen, existed)) = chosen else {
            g.set_password(SharedString::new());
            g.set_code(SharedString::new());
            if !self.file_dialog.available() {
                self.backup.file_error = crate::i18n::tr(NO_DIALOG).into_owned();
            }
            self.sync_backup();
            return;
        };
        let password: SecretString = Zeroizing::new(g.get_password().to_string());
        let code: Option<SecretString> = self
            .backup
            .code_shown()
            .then(|| Zeroizing::new(g.get_code().to_string()))
            .filter(|c| !c.is_empty());
        g.set_password(SharedString::new());
        g.set_code(SharedString::new());
        self.backup.clear_lines();
        if password.is_empty() {
            self.backup.password_error = crate::i18n::tr(ENTER_PASSWORD).into_owned();
            self.sync_backup();
            return;
        }
        let (dest, replace) = backup_target(chosen, existed);
        self.backup.saving_name = file_name_of(&dest);
        self.backup.in_flight = true;
        self.sync_backup();
        let tx = self.results_tx.clone();
        let Some(h) = &self.handle else {
            let _ = tx.send(VmResult::Backup(BackupResult::Backup(Err(
                CoreError::NotStarted,
            ))));
            return;
        };
        let data_dir = self.save_guard_dir();
        h.clone().call(
            move |core, rt| {
                // P6-X13 item 1: never into the data folder (Core's live
                // wallet file is there), checked off the UI thread right
                // before the write; Core is not asked at all (and refuses
                // it itself too, P6-X29). P6-X51: the wallets / chain folder
                // count wherever a link puts them, and so does a wallet file
                // that is a link: a Replace never renames over it (Core sees
                // only the temporary name). Every chain's folders count
                // (P6-X51b), so no network is passed (P6-X84).
                if in_data_folder(&dest, data_dir.as_deref()) {
                    return Err(CoreError::BackupInDataFolder);
                }
                // A file there when the dialog answered: the user said
                // replace. Anything else goes through Core's no-overwrite
                // move (a file that appeared since is kept: FILE_EXISTS).
                if replace {
                    replace_with_backup(&dest, |temp| {
                        rt.block_on(core.backup_wallet(temp, password, code))
                    })
                } else {
                    rt.block_on(core.backup_wallet(dest, password, code))
                }
            },
            move |res| {
                let _ = tx.send(VmResult::Backup(BackupResult::Backup(flatten_result(res))));
            },
        );
    }

    fn restore_backup_edited(&mut self) {
        self.note_activity();
        let r = &mut self.restore_backup;
        if !r.file_error.is_empty() || !r.name_error.is_empty() || !r.form_error.is_empty() {
            r.file_error.clear();
            r.name_error.clear();
            r.form_error.clear();
            self.sync_restore_backup();
        }
    }

    /// "Choose wallet file…": the system's Open dialog, on backup files
    /// first (P6-V48), with "All files" second (P6-X29).
    fn restore_choose_requested(&mut self) {
        self.note_activity();
        if self.restore_backup.busy() {
            return;
        }
        self.restore_backup.dialog_open = true;
        self.sync_restore_backup();
        let tx = self.results_tx.clone();
        self.file_dialog.open_file(
            self.app.window(),
            &RESTORE_FILTERS,
            Box::new(move |chosen| {
                let _ = tx.send(VmResult::Backup(BackupResult::OpenChosen(chosen)));
            }),
        );
    }

    /// The Open dialog answered: a file becomes the chosen one (its lines
    /// clear, as an edit did); Cancel leaves the screen as it was (P6-X13:
    /// no dialog could open → [`NO_DIALOG`] on the file line).
    fn restore_file_chosen(&mut self, chosen: Option<PathBuf>) {
        let available = self.file_dialog.available();
        let r = &mut self.restore_backup;
        r.dialog_open = false;
        if !std::mem::take(&mut r.dialog_dropped) {
            match chosen {
                Some(p) => {
                    r.chosen = Some(p);
                    r.file_error.clear();
                    r.name_error.clear();
                    r.form_error.clear();
                }
                None if !available => r.file_error = crate::i18n::tr(NO_DIALOG).into_owned(),
                None => {}
            }
        }
        self.sync_restore_backup();
    }

    /// Restore: check the fields, read the password, clear it, call Core.
    fn restore_backup_requested(&mut self) {
        self.note_activity();
        if self.restore_backup.busy() {
            return;
        }
        let g = self.app.global::<RestoreBackupGlobal>();
        let password: SecretString = Zeroizing::new(g.get_password().to_string());
        g.set_password(SharedString::new());
        let name = g.get_name().trim().to_owned();
        let r = &mut self.restore_backup;
        r.clear_lines();
        let chosen = r.chosen.clone();
        if chosen.is_none() {
            r.file_error = crate::i18n::tr(CHOOSE_BACKUP_FILE).into_owned();
        }
        if let Some(ne) = rl_core::wallet_name_error(&name) {
            r.name_error = ne.message().to_owned();
        }
        if password.is_empty() {
            r.password_error = crate::i18n::tr(ENTER_BACKUP_PASSWORD).into_owned();
        }
        let Some(src) = chosen.filter(|_| r.name_error.is_empty() && r.password_error.is_empty())
        else {
            self.sync_restore_backup();
            return;
        };
        r.in_flight = true;
        self.sync_restore_backup();
        let tx = self.results_tx.clone();
        let Some(h) = &self.handle else {
            let _ = tx.send(VmResult::Backup(BackupResult::Restore(Err(
                CoreError::NotStarted,
            ))));
            return;
        };
        h.clone().call(
            move |core, rt| rt.block_on(core.restore_backup(src, name, password)),
            move |res| {
                let _ = tx.send(VmResult::Backup(BackupResult::Restore(flatten_result(res))));
            },
        );
    }

    fn restore_backup_cancelled(&mut self) {
        self.note_activity();
        if self.restore_backup.busy() {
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
            BackupResult::SaveChosen(chosen) => self.backup_file_chosen(chosen),
            BackupResult::OpenChosen(chosen) => self.restore_file_chosen(chosen),
            BackupResult::Backup(res) => {
                // Both boxes empty on every outcome (008/009; they cleared
                // when the dialog returned the file too).
                let g = self.app.global::<ToolsBackupGlobal>();
                g.set_password(SharedString::new());
                g.set_code(SharedString::new());
                let name = std::mem::take(&mut self.backup.saving_name);
                self.backup.apply(res, &name, Instant::now());
                self.sync_backup();
            }
            BackupResult::Restore(res) => {
                self.restore_backup.in_flight = false;
                let g = self.app.global::<RestoreBackupGlobal>();
                g.set_password(SharedString::new());
                match res {
                    Ok(_info) => {
                        self.restore_backup.chosen = None;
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
                            message: crate::i18n::tr(RESTORED_NOTICE).into_owned(),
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

/// Wire the Tools backup section, the import chooser's "Raptor Lite
/// backup file" row (P6-X165; before, the welcome screen's "Restore
/// from a backup file") and the restore screen to the app VM.
pub fn wire_backup(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<ToolsBackupGlobal>();
    let v = vm.clone();
    g.on_backup_pressed(move || with_vm(&v, AppVm::backup_pressed));

    let v = vm.clone();
    app.global::<ImportChooseGlobal>()
        .on_backup_selected(move || {
            with_vm(&v, |vm| vm.navigate(Screen::OnboardingRestoreBackup));
        });

    let r = app.global::<RestoreBackupGlobal>();
    let v = vm.clone();
    r.on_choose_requested(move || with_vm(&v, AppVm::restore_choose_requested));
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

    /// P6-X13 item 4: the Save dialog's name carries the LOCAL date of the
    /// zone it is given — at 00:00 UTC on Nov 24 it is still the 23rd in
    /// New York. Red: `suggested_name` passing `TimeZone::UTC` on (M1's
    /// `-2026-11-25` at 21:16 local on 11-24).
    #[test]
    fn the_save_dialogs_name_uses_the_local_date() {
        let new_york = super::super::format::zone_by_id("America/New_York").expect("tzdb");
        let mut b = BackupVm::default();
        assert_eq!(
            b.suggested_name(1_795_478_400, &new_york),
            "raptor-lite-wallet-2026-11-23.rlbackup"
        );
        assert_eq!(
            b.suggested_name(1_795_478_400, &TimeZone::UTC),
            "raptor-lite-wallet-2026-11-24.rlbackup"
        );
        b.wallet_name = Some("alpha".to_owned());
        assert_eq!(
            b.suggested_name(1_795_478_400, &new_york),
            "alpha-2026-11-23.rlbackup"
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
            "place.rlbackup",
            Instant::now(),
        );
        assert_eq!(b.file_error, FILE_EXISTS);
        assert!(b.done_text.is_empty());
        // P6-X29: Core's own data-folder refusal shows the same line.
        b.apply(
            Err(CoreError::BackupInDataFolder),
            "place.rlbackup",
            Instant::now(),
        );
        assert_eq!(b.file_error, IN_DATA_FOLDER);
        assert_eq!(IN_DATA_FOLDER, CoreError::BackupInDataFolder.to_string());
        let mut r = RestoreBackupVm::default();
        r.apply_error(&CoreError::BackupDamaged);
        assert_eq!(r.file_error, DAMAGED);
        r.apply_error(&CoreError::BackupOldFormat);
        assert_eq!(r.file_error, OLD_FORMAT);
        assert_eq!(OLD_FORMAT, CoreError::BackupOldFormat.to_string());
        r.apply_error(&CoreError::WalletAlreadyHere);
        assert_eq!(r.form_error, ALREADY_HERE);
    }

    /// P6-V48: the dialog's own path may be replaced; a name without an
    /// extension gets `.rlbackup` and is written only when free. P6-X29
    /// (delta a3 GPT F1): only a file that was there when the dialog
    /// answered may be replaced; a free name stays no-overwrite.
    #[test]
    fn a_name_without_an_extension_gets_one_and_is_never_replaced() {
        let (p, replace) = backup_target(PathBuf::from("/d/alpha.rlbackup"), true);
        assert_eq!((p, replace), (PathBuf::from("/d/alpha.rlbackup"), true));
        let (p, replace) = backup_target(PathBuf::from("/d/alpha.bak"), true);
        assert_eq!((p, replace), (PathBuf::from("/d/alpha.bak"), true));
        let (p, replace) = backup_target(PathBuf::from("/d/alpha"), true);
        assert_eq!((p, replace), (PathBuf::from("/d/alpha.rlbackup"), false));
        let (p, replace) = backup_target(PathBuf::from("/d/alpha"), false);
        assert_eq!((p, replace), (PathBuf::from("/d/alpha.rlbackup"), false));
        let (p, replace) = backup_target(PathBuf::from("/d/alpha.rlbackup"), false);
        assert_eq!((p, replace), (PathBuf::from("/d/alpha.rlbackup"), false));
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rl-gui-v48-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn info() -> BackupInfo {
        BackupInfo {
            bytes: 3,
            wallet_name: String::new(),
        }
    }

    /// P6-V48: the new file lands in one rename over the old one; a failed
    /// write leaves the old file byte-identical and no temporary file.
    #[test]
    fn a_replace_is_one_rename_and_a_failure_keeps_the_old_file() {
        let d = scratch_dir("replace");
        let dest = d.join("alpha.rlbackup");
        std::fs::write(&dest, b"old").expect("the old file");

        let res = replace_with_backup(&dest, |_temp| Err(CoreError::WrongPassword));
        assert!(matches!(res, Err(CoreError::WrongPassword)));
        assert_eq!(std::fs::read(&dest).expect("read"), b"old");
        assert_eq!(names(&d), vec!["alpha.rlbackup".to_owned()]);

        let res = replace_with_backup(&dest, |temp| {
            assert_eq!(temp.parent(), Some(d.as_path()), "beside the target");
            assert!(!temp.exists(), "a new name");
            std::fs::write(&temp, b"new").map_err(|e| CoreError::Io(e.to_string()))?;
            Ok(info())
        });
        assert!(res.is_ok());
        assert_eq!(std::fs::read(&dest).expect("read"), b"new");
        assert_eq!(names(&d), vec!["alpha.rlbackup".to_owned()]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
