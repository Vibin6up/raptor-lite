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

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;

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

#[derive(Default)]
struct Script {
    answers: VecDeque<Option<PathBuf>>,
    asked: Vec<DialogAsk>,
}

/// The tests' dialog: each ask takes the next queued answer at once (`None`
/// = Cancel; an empty queue cancels too) and is logged. Clones share one
/// queue: the test keeps a clone and installs another with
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
        self.script.borrow_mut().answers.push_back(path);
    }

    /// Every ask so far, oldest first.
    #[must_use]
    pub fn asked(&self) -> Vec<DialogAsk> {
        self.script.borrow().asked.clone()
    }

    fn take(&self, ask: DialogAsk) -> Option<PathBuf> {
        let mut s = self.script.borrow_mut();
        s.asked.push(ask);
        s.answers.pop_front().flatten()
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
        let answer = self.take(DialogAsk::Save {
            suggested_name: suggested_name.to_owned(),
            filter,
        });
        done(answer);
    }

    fn open_file(&self, _: &slint::Window, filter: FileFilter, done: DialogDone) {
        let answer = self.take(DialogAsk::Open { filter });
        done(answer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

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
