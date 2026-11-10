//! Home screen (P5-A1-2 router stub; the home card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/home.slint`).

use crate::vm::router::Screen;

/// The Home screen view model (stub).
#[derive(Default)]
pub struct HomeVm;

impl HomeVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Home;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
