//! About screen (`about` in the P5-T2 registry) — through the bootstrap (P6-W6a, Fable
//! 030).
//!
//! `ShotCtx::stage_home`, the rail's Settings pick, then the page's About segment. The
//! version line is THIS build's real version; the update check is the product's real
//! check — offline it settles on its failure line (on a machine with internet it shows
//! whatever the release feed reports: a product state either way).
//!
//! Visible difference vs main's PNG: main seeded a newer release tag (v0.9.1) with its
//! release-notes link; the product shows its real check result.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::LogicalPosition;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the About screen at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Settings)?;
    ctx.pump_ticks(20);
    let app = ctx.app()?;
    app.global::<rl_gui::Settings>().invoke_page_selected(2);
    // Wait for the route AND for the check to settle (whichever outcome it gets).
    ctx.pump("about page", 20, |v| {
        v.route() == Screen::About && !v.about().checking()
    })?;
    ctx.pump_ticks(5);
    // P6-X89: the column now ends with the source-and-releases line. At
    // 1024x700 the whole column fits — nothing to scroll (a press+drag would
    // move nothing and fail `scroll_to_bottom`'s loud check). At the 480x360
    // minimum it overflows: scroll through REAL window input so the last
    // element lands flush with the viewport's bottom edge. The press point
    // (400, 200) sits in the column's empty right half — the content is
    // left-aligned (the badge at its left edge), nothing interactive there at
    // any scroll position, and 40 px or more of flickable above it (the
    // first drag step must stay inside the flickable).
    if width < 1024 {
        ctx.scroll_to_bottom(
            window,
            dark,
            width,
            height,
            LogicalPosition::new(400.0, 200.0),
        )?;
        ctx.pump_ticks(5);
    }
    ctx.draw(window, dark, width, height)
}
