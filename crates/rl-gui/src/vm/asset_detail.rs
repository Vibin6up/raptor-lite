//! Asset detail screen (P5-A1-2 router stub; the assets card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/asset_detail.slint`).

use crate::vm::router::Screen;

/// The Asset detail screen view model (stub).
#[derive(Default)]
pub struct AssetDetailVm;

impl AssetDetailVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::AssetDetail;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}
