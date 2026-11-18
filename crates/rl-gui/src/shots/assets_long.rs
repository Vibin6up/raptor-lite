//! Assets long-text scene (`assets-long` in the P6-W6b registry) — the live
//! regtest world (P6-W6b).
//!
//! A SECOND asset issued through the harness with a long (40-char) uppercase
//! root-asset name. The Assets row's symbol shows the name verbatim, so this is
//! the row's clipping check (the `assets` scene's SHOTS asset stays the short
//! first row). LAST of the data scenes that add rows: it runs after every
//! row-selecting scene (`asset-detail`, the review sheets), so those keep their
//! row-0 target.
//!
//! Idempotent per scene re-render: the guard counts the rows on the Assets
//! screen and only issues the second asset when it has not happened yet.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The 40-char root-asset name (uppercase, as a root asset name must be).
const ASSET_LONG: &str = "ULTRALONGROOTASSETNAMEFORCLIPPINGXXXXXXX";

/// Render the Assets list with the long-named row at `(width, height)` in `dark`
/// mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    let rows_now = {
        let app = ctx.app()?;
        app.global::<rl_gui::Assets>().get_rows().row_count()
    };
    if rows_now < 2 {
        // The second issuance: the same harness sequence with the long name.
        ctx.rt_asset_issue(ASSET_LONG, "5")?;
    } else {
        ctx.rail(Screen::Assets)?;
    }
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
