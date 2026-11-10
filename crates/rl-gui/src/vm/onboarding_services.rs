//! Onboarding — outbound services screen (P5-A1-2 router stub; the onboarding card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/onboarding_services.slint`).

use crate::vm::router::Screen;

/// The Onboarding — outbound services screen view model (stub).
#[derive(Default)]
pub struct OnboardingServicesVm;

impl OnboardingServicesVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::OnboardingServices;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
