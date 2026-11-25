//! The system's Save and Open file dialogs behind one small seam (P6-V48;
//! rfd, Michael 11-24). The wallet backup and its restore use it; the CSV
//! export (P6-V46) reuses it. Nothing else here: no file is read or written.
//!
//! - [`FileDialog`]: `save_file(window, suggested_name, filter, done)` and
//!   `open_file(window, filter, done)`. Both return at once; `done` gets the
//!   user's choice later, exactly once: `Some(path)`, or `None` when the
//!   user cancelled (or no dialog could open).
//! - [`RfdDialog`]: production. The native dialog (Windows' common item
//!   dialog; on Linux the XDG desktop portal, zenity as rfd's fallback),
//!   parented to the app window, runs on its own thread, so the Slint event
//!   loop never waits on it. The Save dialog asks the overwrite question
//!   itself: a path it returns may exist, and the user said to replace it.
//! - [`ScriptedDialog`]: the tests' fake. It answers from a queue at once and
//!   logs what it was asked; it never opens a window.
//! - [`NoDialog`]: [`super::AppVm`]'s default until the app installs
//!   [`RfdDialog`] (`bootstrap`), so a test that forgets the fake opens no
//!   window: every ask answers `None`.
//!
//! Using it from a VM: hand `done` a closure that sends the answer through
//! the VM's result channel (`results_tx`), and apply it in `pump_results`
//! like a Core answer. Never call back into the VM from `done`: it may run on
//! the dialog's thread. A path is private: never log it.
//!
//! The guards every Save through this seam keeps (P6-X13, V48-R notes):
//! - [`in_data_folder`]: a Save target inside the app's data folder (Core's
//!   live wallet file, its -wal/-shm, gui.toml, logs) is refused before
//!   anything is written — [`IN_DATA_FOLDER`]. Fail closed: a data folder
//!   (or target) that can't be resolved refuses too.
//! - [`FileDialog::available`]: an ask that answered `None` because no
//!   dialog could open (Linux with neither the desktop portal nor zenity)
//!   says [`NO_DIALOG`] instead of nothing.
//! - A lock while a Save dialog is open drops its answer (V48); the next
//!   unlock says so once — [`LOCKED_WHILE_SAVING`].

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// P6-X13 item 1: a Save target inside the app's data folder.
pub const IN_DATA_FOLDER: &str = "Choose a folder outside Raptor Lite's data folder.";
/// P6-X13 item 3: no dialog could open (Linux without a portal or zenity).
pub const NO_DIALOG: &str =
    "No file dialog is available. Install xdg-desktop-portal or zenity, then try again.";
/// P6-X13 item 2: the toast after the unlock that follows a lock with a
/// Save dialog open (its answer was dropped).
pub const LOCKED_WHILE_SAVING: &str =
    "The wallet locked while the Save dialog was open. Nothing was saved.";

/// One file-type filter: its name in the dialog and its extensions (no dot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFilter {
    /// The filter's name in the dialog's type list ("Raptor Lite backup").
    pub name: &'static str,
    /// The extensions it shows, without the dot (`["rlbackup"]`).
    pub extensions: &'static [&'static str],
}

/// The user's choice, delivered once: `Some(path)` or `None` (cancelled).
/// It may run on another thread, so it only sends the answer on.
pub type DialogDone = Box<dyn FnOnce(Option<PathBuf>) + Send + 'static>;

/// The native Save and Open dialogs (the seam the tests fake).
pub trait FileDialog {
    /// Ask where to save a file: the dialog opens on `suggested_name` (a file
    /// name, no folder) with `filter` on. The system dialog asks before an
    /// existing file is replaced, so a returned path may exist.
    fn save_file(
        &self,
        window: &slint::Window,
        suggested_name: &str,
        filter: FileFilter,
        done: DialogDone,
    );

    /// Ask which existing file to open, with `filter` on.
    fn open_file(&self, window: &slint::Window, filter: FileFilter, done: DialogDone);

    /// Whether a dialog can open at all (P6-X13 item 3). The VM asks only
    /// after an ask answered `None`: `false` turns that silent cancel into
    /// [`NO_DIALOG`]. Yes by default (Windows always has its dialog).
    fn available(&self) -> bool {
        true
    }
}

/// Resolve `p` to a canonical absolute path when it may not exist yet: the
/// longest existing ancestor canonicalized (symlinks resolved), the rest
/// appended; a dangling symlink is followed by hand. `None` when a part
/// can't be read (permission, a loop) — the caller then refuses.
fn resolve(p: &Path, depth: u8) -> Option<PathBuf> {
    if depth > 40 {
        return None;
    }
    match std::fs::canonicalize(p) {
        Ok(c) => Some(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = match p.parent() {
                Some(q) if !q.as_os_str().is_empty() => q,
                _ => Path::new("."),
            };
            // A dangling symlink: where it points may be created inside.
            if let Ok(to) = std::fs::read_link(p) {
                return resolve(&parent.join(to), depth + 1);
            }
            let name = p.file_name()?;
            Some(resolve(parent, depth + 1)?.join(name))
        }
        Err(_) => None,
    }
}

/// `child` is `parent` or inside it, component by component. `windows`:
/// case-insensitive, `/` and `\` alike, tolerant of the `\\?\` and
/// `\\?\UNC\` prefixes `canonicalize` adds there.
fn within(child: &Path, parent: &Path, windows: bool) -> bool {
    if !windows {
        return child.starts_with(parent);
    }
    let parts = |p: &Path| -> Vec<String> {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            s
        };
        s.split('\\')
            .filter(|c| !c.is_empty() && *c != ".")
            .map(str::to_lowercase)
            .collect()
    };
    let (c, p) = (parts(child), parts(parent));
    !p.is_empty() && c.len() >= p.len() && c[..p.len()] == p[..]
}

/// P6-X13 item 1: whether a Save to `target` (it may not exist yet) would
/// write inside the app's data folder `data_dir` — Core's live
/// `<wallet>.sqlite` and its -wal/-shm, gui.toml, the logs. Both sides are
/// compared canonical (symlinks resolved; on Windows case-insensitive and
/// `\\?\`-tolerant). Fail closed: no data folder, or a side that can't be
/// resolved, counts as inside.
#[must_use]
pub fn in_data_folder(target: &Path, data_dir: Option<&Path>) -> bool {
    let Some(data) = data_dir.and_then(|d| resolve(d, 0)) else {
        return true;
    };
    let Some(t) = resolve(target, 0) else {
        return true;
    };
    within(&t, &data, cfg!(windows))
}

/// P6-X13 item 3: whether rfd can show a dialog on this Linux desktop. rfd
/// asks the XDG desktop portal's FileChooser and falls back to `zenity`;
/// with neither, its ask answers `None` at once, like a cancel. The probe
/// reads the environment only (no process starts, no D-Bus call), and it
/// leans to "yes": a sandbox (Flatpak, Snap) has the portal, any `zenity`
/// on `PATH` counts, and so does the portal's service file next to a
/// backend that names the FileChooser interface.
#[cfg(target_os = "linux")]
mod linux_backend {
    use std::ffi::OsString;
    use std::path::PathBuf;

    /// What the probe reads.
    pub(super) struct DialogEnv {
        /// `$PATH`.
        pub path: Option<OsString>,
        /// `$XDG_DATA_HOME` (or `~/.local/share`), then `$XDG_DATA_DIRS`
        /// (or `/usr/local/share:/usr/share`).
        pub data_dirs: Vec<PathBuf>,
        /// Flatpak or Snap: the portal is always there.
        pub sandboxed: bool,
    }

    impl DialogEnv {
        /// This process's environment.
        pub(super) fn current() -> Self {
            let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
            let mut data_dirs = Vec::new();
            match var("XDG_DATA_HOME") {
                Some(h) => data_dirs.push(PathBuf::from(h)),
                None => {
                    if let Some(home) = var("HOME") {
                        data_dirs.push(PathBuf::from(home).join(".local").join("share"));
                    }
                }
            }
            let dirs = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
            data_dirs.extend(std::env::split_paths(&dirs));
            Self {
                path: var("PATH"),
                data_dirs,
                sandboxed: std::path::Path::new("/.flatpak-info").exists() || var("SNAP").is_some(),
            }
        }
    }

    /// An executable `zenity` in a `PATH` folder (rfd runs `zenity` by name).
    fn zenity_on(path: Option<&OsString>) -> bool {
        use std::os::unix::fs::PermissionsExt;
        path.is_some_and(|p| {
            std::env::split_paths(p).any(|d| {
                std::fs::metadata(d.join("zenity"))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        })
    }

    /// The portal's D-Bus service file and a backend `.portal` file that
    /// names `org.freedesktop.impl.portal.FileChooser` (xdg-desktop-portal-
    /// wlr, for one, has no FileChooser).
    fn portal_file_chooser(data_dirs: &[PathBuf]) -> bool {
        let service = data_dirs.iter().any(|d| {
            d.join("dbus-1/services/org.freedesktop.portal.Desktop.service")
                .is_file()
        });
        service
            && data_dirs.iter().any(|d| {
                std::fs::read_dir(d.join("xdg-desktop-portal/portals")).is_ok_and(|rd| {
                    rd.flatten().any(|e| {
                        e.path().extension().is_some_and(|x| x == "portal")
                            && std::fs::read_to_string(e.path()).is_ok_and(|t| {
                                t.contains("org.freedesktop.impl.portal.FileChooser")
                            })
                    })
                })
            })
    }

    /// A dialog backend is there (or may be).
    pub(super) fn present(env: &DialogEnv) -> bool {
        env.sandboxed || zenity_on(env.path.as_ref()) || portal_file_chooser(&env.data_dirs)
    }
}

/// Calls `done` exactly once: with the answer, or with `None` when it is
/// dropped unanswered (the dialog's thread could not start, or it panicked).
struct AnswerOnce(Option<DialogDone>);

impl AnswerOnce {
    fn answer(mut self, path: Option<PathBuf>) {
        if let Some(done) = self.0.take() {
            done(path);
        }
    }
}

impl Drop for AnswerOnce {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(None);
        }
    }
}

/// The production dialogs (rfd's blocking dialog on a thread of its own).
pub struct RfdDialog;

impl RfdDialog {
    /// A dialog with `filter`, parented to the app's winit window (none in a
    /// window-less backend; the dialog then opens on its own).
    fn dialog(window: &slint::Window, filter: FileFilter) -> rfd::FileDialog {
        use slint::winit_030::WinitWindowAccessor;
        let d = rfd::FileDialog::new().add_filter(filter.name, filter.extensions);
        match window.with_winit_window(|w| d.clone().set_parent(w)) {
            Some(parented) => parented,
            None => d,
        }
    }

    /// Run `ask` on its own thread; its answer goes to `done`.
    fn run(ask: impl FnOnce() -> Option<PathBuf> + Send + 'static, done: DialogDone) {
        let once = AnswerOnce(Some(done));
        // A failed spawn drops the closure, and with it `once`: `done(None)`.
        let _ = std::thread::Builder::new()
            .name("rl-file-dialog".into())
            .spawn(move || once.answer(ask()));
    }
}

impl FileDialog for RfdDialog {
    fn save_file(
        &self,
        window: &slint::Window,
        suggested_name: &str,
        filter: FileFilter,
        done: DialogDone,
    ) {
        let d = Self::dialog(window, filter).set_file_name(suggested_name);
        Self::run(move || d.save_file(), done);
    }

    fn open_file(&self, window: &slint::Window, filter: FileFilter, done: DialogDone) {
        let d = Self::dialog(window, filter);
        Self::run(move || d.pick_file(), done);
    }

    #[cfg(target_os = "linux")]
    fn available(&self) -> bool {
        linux_backend::present(&linux_backend::DialogEnv::current())
    }
}

/// No dialog: every ask answers `None` at once (the VM's default).
pub struct NoDialog;

impl FileDialog for NoDialog {
    fn save_file(&self, _: &slint::Window, _: &str, _: FileFilter, done: DialogDone) {
        done(None);
    }

    fn open_file(&self, _: &slint::Window, _: FileFilter, done: DialogDone) {
        done(None);
    }
}

/// What a [`ScriptedDialog`] was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAsk {
    /// A Save dialog, opened on this name with this filter.
    Save {
        /// The name the dialog opened on.
        suggested_name: String,
        /// The filter that was on.
        filter: FileFilter,
    },
    /// An Open dialog with this filter.
    Open {
        /// The filter that was on.
        filter: FileFilter,
    },
}

/// One queued reply of a [`ScriptedDialog`].
enum Reply {
    /// Answer at once.
    Now(Option<PathBuf>),
    /// Stay open until [`ScriptedDialog::release`].
    Hold,
}

#[derive(Default)]
struct Script {
    answers: VecDeque<Reply>,
    asked: Vec<DialogAsk>,
    /// The open (held) dialog's `done`.
    held: Option<DialogDone>,
    /// P6-X13: no dialog backend (every ask answers `None`).
    unavailable: bool,
}

/// The tests' dialog: each ask takes the next queued answer at once (`None`
/// = Cancel; an empty queue cancels too) and is logged; a queued
/// [`Self::hold`] keeps that dialog open until [`Self::release`] (P6-X13).
/// Clones share one queue: the test keeps a clone and installs another with
/// [`super::AppVm::set_file_dialog`].
#[derive(Clone, Default)]
pub struct ScriptedDialog {
    script: Rc<RefCell<Script>>,
}

impl ScriptedDialog {
    /// A fake with no answers queued.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue the answer to the next ask: `Some(path)` = the user chose
    /// `path` (and confirmed any overwrite); `None` = Cancel.
    pub fn answer(&self, path: Option<PathBuf>) {
        self.script.borrow_mut().answers.push_back(Reply::Now(path));
    }

    /// The next ask stays open (the user is still in the dialog) until
    /// [`Self::release`] answers it.
    pub fn hold(&self) {
        self.script.borrow_mut().answers.push_back(Reply::Hold);
    }

    /// Answer the held dialog now. `false` when no dialog is held open.
    pub fn release(&self, path: Option<PathBuf>) -> bool {
        let held = self.script.borrow_mut().held.take();
        match held {
            Some(done) => {
                done(path);
                true
            }
            None => false,
        }
    }

    /// P6-X13: `false` = no dialog backend (Linux without a portal or
    /// zenity): every ask answers `None` and [`FileDialog::available`] says
    /// no.
    pub fn set_available(&self, yes: bool) {
        self.script.borrow_mut().unavailable = !yes;
    }

    /// Every ask so far, oldest first.
    #[must_use]
    pub fn asked(&self) -> Vec<DialogAsk> {
        self.script.borrow().asked.clone()
    }

    fn ask(&self, ask: DialogAsk, done: DialogDone) {
        let mut s = self.script.borrow_mut();
        s.asked.push(ask);
        let reply = if s.unavailable {
            Reply::Now(None)
        } else {
            s.answers.pop_front().unwrap_or(Reply::Now(None))
        };
        match reply {
            Reply::Hold => s.held = Some(done),
            Reply::Now(answer) => {
                drop(s);
                done(answer);
            }
        }
    }
}

impl FileDialog for ScriptedDialog {
    fn save_file(
        &self,
        _: &slint::Window,
        suggested_name: &str,
        filter: FileFilter,
        done: DialogDone,
    ) {
        self.ask(
            DialogAsk::Save {
                suggested_name: suggested_name.to_owned(),
                filter,
            },
            done,
        );
    }

    fn open_file(&self, _: &slint::Window, filter: FileFilter, done: DialogDone) {
        self.ask(DialogAsk::Open { filter }, done);
    }

    fn available(&self) -> bool {
        !self.script.borrow().unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rl-gui-x13-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    /// P6-X13 item 1: the wallet file, a new name, a subfolder (there or
    /// not yet), a symlink into the data folder and a dangling one are all
    /// inside; a normal folder and a sibling sharing the name's prefix are
    /// not; no data folder refuses everything. Red: `in_data_folder`
    /// answering `false` (V48: no guard).
    #[test]
    fn a_target_in_the_data_folder_is_inside_and_a_normal_folder_is_not() {
        let root = scratch("guard");
        let data = root.join("raptor-lite");
        let wallets = data.join("regtest").join("wallets");
        std::fs::create_dir_all(&wallets).expect("wallets dir");
        let wallet = wallets.join("alpha.sqlite");
        std::fs::write(&wallet, b"db").expect("wallet file");
        let out = root.join("raptor-lite-backups");
        std::fs::create_dir_all(&out).expect("out dir");
        let d = Some(data.as_path());

        assert!(in_data_folder(&wallet, d), "the wallet file itself");
        assert!(in_data_folder(&wallets.join("alpha.sqlite-wal"), d));
        assert!(in_data_folder(&data.join("new.rlbackup"), d), "a new name");
        assert!(in_data_folder(&data.join("regtest").join("x.csv"), d));
        assert!(in_data_folder(&data.join("not-yet").join("x.csv"), d));
        assert!(in_data_folder(&data, d), "the folder itself");
        assert!(!in_data_folder(&out.join("alpha.rlbackup"), d), "outside");
        assert!(!in_data_folder(&root.join("x.rlbackup"), d), "its parent");
        #[cfg(unix)]
        {
            let link = out.join("into-data");
            std::os::unix::fs::symlink(&data, &link).expect("symlink");
            assert!(in_data_folder(&link.join("x.rlbackup"), d), "via a symlink");
            let dangling = out.join("later.rlbackup");
            std::os::unix::fs::symlink(data.join("later.sqlite"), &dangling).expect("symlink");
            assert!(in_data_folder(&dangling, d), "a dangling symlink into it");
            // The data folder named through a symlink resolves the same.
            assert!(in_data_folder(&wallet, Some(&link)));
        }
        assert!(in_data_folder(&out.join("x.rlbackup"), None), "fail closed");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P6-X13 item 1, Windows paths (checked on any host): case-insensitive,
    /// either slash, with or without `\\?\` / `\\?\UNC\`.
    #[test]
    fn windows_paths_compare_without_case_or_verbatim_prefix() {
        let data = Path::new(r"C:\Users\Me\AppData\Roaming\Raptor Lite");
        let yes = [
            r"\\?\C:\Users\Me\AppData\Roaming\Raptor Lite\wallets\a.sqlite",
            r"c:\users\me\appdata\roaming\raptor lite\x.csv",
            r"C:/Users/Me/AppData/Roaming/RAPTOR LITE",
        ];
        for p in yes {
            assert!(within(Path::new(p), data, true), "{p}");
        }
        let no = [
            r"C:\Users\Me\AppData\Roaming\Raptor Lite Backups\x.csv",
            r"C:\Users\Me\Documents\x.csv",
            r"D:\Users\Me\AppData\Roaming\Raptor Lite\x.csv",
        ];
        for p in no {
            assert!(!within(Path::new(p), data, true), "{p}");
        }
        let unc = Path::new(r"\\srv\share\RL");
        assert!(within(Path::new(r"\\?\UNC\srv\share\rl\x.csv"), unc, true));
        assert!(!within(Path::new(r"\\?\UNC\srv\other\rl\x.csv"), unc, true));
        assert!(
            !within(Path::new(r"C:\x"), Path::new(""), true),
            "no parent"
        );
    }

    /// P6-X13 item 3: the Linux probe. Nothing → no backend; an executable
    /// zenity on PATH, the portal with a FileChooser backend, or a sandbox
    /// → a backend; a portal whose only backend lacks FileChooser (wlr) or
    /// a zenity that isn't executable → none.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_probe_finds_zenity_or_a_file_chooser_portal() {
        use linux_backend::{DialogEnv, present};
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("probe");
        let bin = root.join("bin");
        let share = root.join("share");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(share.join("dbus-1/services")).expect("services");
        std::fs::create_dir_all(share.join("xdg-desktop-portal/portals")).expect("portals");
        let env = |path: bool, sandboxed: bool| DialogEnv {
            path: path.then(|| bin.clone().into_os_string()),
            data_dirs: vec![root.join("nothing-here"), share.clone()],
            sandboxed,
        };
        assert!(!present(&env(true, false)), "nothing installed");
        assert!(present(&env(false, true)), "a sandbox has the portal");

        let zenity = bin.join("zenity");
        std::fs::write(&zenity, b"#!/bin/sh\n").expect("zenity");
        assert!(!present(&env(true, false)), "zenity, not executable");
        std::fs::set_permissions(&zenity, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(present(&env(true, false)), "zenity on PATH");
        assert!(!present(&env(false, false)), "no PATH");

        std::fs::write(
            share.join("dbus-1/services/org.freedesktop.portal.Desktop.service"),
            b"[D-BUS Service]\n",
        )
        .expect("service");
        std::fs::write(
            share.join("xdg-desktop-portal/portals/wlr.portal"),
            b"[portal]\nInterfaces=org.freedesktop.impl.portal.Screenshot;\n",
        )
        .expect("wlr");
        assert!(!present(&env(false, false)), "a portal without FileChooser");
        std::fs::write(
            share.join("xdg-desktop-portal/portals/gtk.portal"),
            b"[portal]\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n",
        )
        .expect("gtk");
        assert!(present(&env(false, false)), "the portal with FileChooser");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fake's held dialog answers once, when released; an unavailable
    /// fake answers `None` and says so.
    #[test]
    fn a_held_scripted_dialog_answers_on_release() {
        let d = ScriptedDialog::new();
        let (tx, rx) = mpsc::channel();
        d.hold();
        let tx2 = tx.clone();
        d.ask(
            DialogAsk::Open {
                filter: FileFilter {
                    name: "x",
                    extensions: &["x"],
                },
            },
            Box::new(move |p| {
                let _ = tx2.send(p);
            }),
        );
        assert!(rx.try_recv().is_err(), "still open");
        assert!(d.release(Some(PathBuf::from("/a"))));
        assert_eq!(rx.try_recv().ok(), Some(Some(PathBuf::from("/a"))));
        assert!(!d.release(None), "nothing held now");
        assert!(d.available());
        d.set_available(false);
        d.answer(Some(PathBuf::from("/b")));
        d.ask(
            DialogAsk::Open {
                filter: FileFilter {
                    name: "x",
                    extensions: &["x"],
                },
            },
            Box::new(move |p| {
                let _ = tx.send(p);
            }),
        );
        assert_eq!(rx.try_recv().ok(), Some(None), "no backend: None");
        assert!(!d.available());
    }

    #[test]
    fn an_unanswered_ask_still_answers_none_once() {
        let (tx, rx) = mpsc::channel();
        let once = AnswerOnce(Some(Box::new(move |p| {
            let _ = tx.send(p);
        })));
        drop(once);
        assert_eq!(rx.try_recv().ok(), Some(None));
        assert!(rx.try_recv().is_err(), "exactly once");
    }
}
