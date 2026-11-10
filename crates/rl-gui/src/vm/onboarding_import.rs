//! Onboarding — import screen (P5-A1-2 router stub; the onboarding card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/onboarding_import.slint`).

use crate::vm::router::Screen;

/// The Onboarding — import screen view model (stub).
#[derive(Default)]
pub struct OnboardingImportVm;

impl OnboardingImportVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::OnboardingImport;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
