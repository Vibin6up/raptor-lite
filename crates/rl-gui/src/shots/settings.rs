//! Settings screen (`settings` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, then the nav rail's Settings pick. The page shows the wallet's
//! local settings (the gui config + the services section re-loaded by the shared VM on
//! every visit — PLAN §6.10 defaults); the theme chip mirrors the flag this shot renders
//! in (P5-B3-F1 finding 2).
//!
//! Visible difference vs main's PNG: none expected — the same settings, now the real
//! wallet's.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the settings screen at `(width, height)` in `dark` mode.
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
    // Each shot shows the theme it renders: the chip mirrors the dark flag
    // (P5-B3-F1 finding 2) — the product's own choice, driven here like a user.
    app.global::<rl_gui::Settings>()
        .set_theme_choice(if dark { 1 } else { 0 });
    // P6-THEMES: and the colour-scheme chip mirrors the scheme the run renders.
    app.global::<rl_gui::Settings>()
        .set_scheme_choice(super::scheme().index());
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}
