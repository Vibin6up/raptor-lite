//! Futures screen (P5-A1-2 router stub; the futures card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/futures.slint`).

use crate::vm::router::Screen;

/// The Futures screen view model (stub).
#[derive(Default)]
pub struct FuturesVm;

impl FuturesVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Futures;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
