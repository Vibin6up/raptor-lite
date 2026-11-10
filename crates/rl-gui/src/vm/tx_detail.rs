//! Transaction detail screen (P5-A1-2 router stub; the activity card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/tx_detail.slint`).

use crate::vm::router::Screen;

/// The Transaction detail screen view model (stub).
#[derive(Default)]
pub struct TxDetailVm;

impl TxDetailVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::TxDetail;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
