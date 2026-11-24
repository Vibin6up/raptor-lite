//! Settings — network screen (P5-A1-2 router stub; the settings card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/settings_network.slint`).
//!
//! P6-V31 (Michael 11-22): [`CertPinVm`], the refused-certificate line and
//! its "Trust the new certificate" confirm step.

use std::path::PathBuf;

use rl_core::electrum_pins::{self, CertRefused, PinStoreError, Refusal};

use crate::vm::router::Screen;

/// The Settings — network screen view model (stub).
#[derive(Default)]
pub struct SettingsNetworkVm;

impl SettingsNetworkVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::SettingsNetwork;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}

/// P6-V31: a refused Electrum server on Settings → Network. The state is
/// read from rl-core's pin store (`<data_dir>/electrum-pins.txt`): the
/// first refused server's plain sentence (the same words the CLI prints),
/// and "Trust the new certificate", which first opens a confirm step with
/// the old and new short fingerprints — the pin is replaced only on
/// Confirm, never on the first click.
#[derive(Debug, Default)]
pub struct CertPinVm {
    data_dir: Option<PathBuf>,
    /// The first refused server (by name), if any.
    refusal: Option<Refusal>,
    /// The pin file is damaged (P6-G16 rule: never overwritten; shown as
    /// one sentence, with no trust action).
    damaged: bool,
    /// The confirm step is open for this refusal.
    confirming: Option<Refusal>,
}

impl CertPinVm {
    /// The data dir whose pin file this screen reads (from `gui.toml`'s
    /// load); reads it at once.
    pub fn set_data_dir(&mut self, data_dir: PathBuf) {
        self.data_dir = Some(data_dir);
        self.refresh();
    }

    /// Re-read the pin file (screen entry, a refusal warning, after a
    /// trust). An open confirm step closes when its refusal is gone.
    pub fn refresh(&mut self) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        match electrum_pins::load(dir) {
            Ok(file) => {
                self.damaged = false;
                self.refusal = file.refusals().into_iter().next();
            }
            Err(_) => {
                self.damaged = true;
                self.refusal = None;
            }
        }
        if self.confirming.is_some() && self.confirming != self.refusal {
            self.confirming = None;
        }
    }

    /// The plain sentence for the refused server ("" = nothing refused).
    #[must_use]
    pub fn refused_text(&self) -> String {
        if self.damaged {
            return electrum_pins::DAMAGED_SENTENCE.to_owned();
        }
        self.refusal.as_ref().map_or_else(String::new, |r| {
            electrum_pins::refusal_sentence(&CertRefused::Changed {
                server: r.server.clone(),
                pinned: r.old.clone(),
                seen: r.new.clone(),
            })
        })
    }

    /// Whether "Trust the new certificate" is offered (a changed key; not
    /// for a damaged file).
    #[must_use]
    pub fn can_trust(&self) -> bool {
        !self.damaged && self.refusal.is_some()
    }

    /// "Trust the new certificate" clicked: open the confirm step (nothing
    /// is written yet).
    pub fn open_confirm(&mut self) {
        self.refresh();
        self.confirming = self.refusal.clone();
    }

    /// Cancel: close the confirm step; the old pin stays.
    pub fn cancel(&mut self) {
        self.confirming = None;
    }

    /// Confirm: replace the pin with the key the confirm step showed.
    /// `Ok(false)` when there was nothing to confirm (or the refusal went
    /// meanwhile).
    pub fn confirm(&mut self) -> Result<bool, PinStoreError> {
        let Some(r) = self.confirming.take() else {
            return Ok(false);
        };
        let Some(dir) = &self.data_dir else {
            return Ok(false);
        };
        let res = electrum_pins::trust_new(dir, &r.server, &r.new);
        self.refresh();
        res
    }

    /// Whether the confirm step is open.
    #[must_use]
    pub fn confirm_open(&self) -> bool {
        self.confirming.is_some()
    }

    /// The confirm step's question.
    #[must_use]
    pub fn confirm_question(&self) -> String {
        self.confirming.as_ref().map_or_else(String::new, |r| {
            format!(
                "Only trust the new certificate of {} if you know the server changed its key. If you're not sure, cancel: the wallet keeps using its other servers",
                r.server
            )
        })
    }

    /// The pinned key's short fingerprint ("" when closed).
    #[must_use]
    pub fn old_short(&self) -> String {
        self.confirming
            .as_ref()
            .map_or_else(String::new, |r| electrum_pins::short_fingerprint(&r.old))
    }

    /// The offered key's short fingerprint ("" when closed).
    #[must_use]
    pub fn new_short(&self) -> String {
        self.confirming
            .as_ref()
            .map_or_else(String::new, |r| electrum_pins::short_fingerprint(&r.new))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    const OLD: &str = "f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659";
    const NEW: &str = "9a66a77eb6d7338f5f81d8d140eb8b6c0fb6d4c5f044ec7766978b1f30a9184a";

    fn dir_with(tag: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rl-gui-certpin-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(electrum_pins::pin_path(&dir), text).unwrap();
        dir
    }

    #[test]
    fn nothing_refused_shows_nothing() {
        let dir = dir_with("none", &format!("pin a.example:50002 {OLD} 2026-11-01\n"));
        let mut vm = CertPinVm::default();
        vm.set_data_dir(dir.clone());
        assert_eq!(vm.refused_text(), "");
        assert!(!vm.can_trust());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_file_shows_its_sentence_without_a_trust_action() {
        let dir = dir_with("damaged", "pin nonsense\n");
        let mut vm = CertPinVm::default();
        vm.set_data_dir(dir.clone());
        assert_eq!(vm.refused_text(), electrum_pins::DAMAGED_SENTENCE);
        assert!(!vm.can_trust());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_asks_first_and_cancel_keeps_the_pin() {
        let dir = dir_with(
            "flow",
            &format!(
                "pin a.example:50002 {OLD} 2026-11-01\nrefused a.example:50002 {NEW} 2026-11-24\n"
            ),
        );
        let mut vm = CertPinVm::default();
        vm.set_data_dir(dir.clone());
        assert!(vm.can_trust());
        assert!(
            vm.refused_text()
                .starts_with("The certificate of a.example:50002 changed")
        );
        vm.open_confirm();
        assert!(vm.confirm_open());
        assert_eq!(vm.old_short(), "f2dd 0d6e bc5d 8a0d");
        assert_eq!(vm.new_short(), "9a66 a77e b6d7 338f");
        vm.cancel();
        assert!(!vm.confirm_open());
        let file = electrum_pins::load(&dir).unwrap();
        assert_eq!(file.effective_pin("a.example:50002").as_deref(), Some(OLD));
        vm.open_confirm();
        assert!(vm.confirm().unwrap());
        let file = electrum_pins::load(&dir).unwrap();
        assert_eq!(file.effective_pin("a.example:50002").as_deref(), Some(NEW));
        assert!(file.refused.is_empty());
        assert_eq!(vm.refused_text(), "");
        assert!(!vm.confirm().unwrap(), "nothing left to confirm");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
