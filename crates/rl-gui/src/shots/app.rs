//! The app shell (window + theme tokens; P5-B0-1) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! This screen IS the shell of the live product, so it renders exactly what the product
//! launches into: `ShotCtx::stage_welcome` boots the real `rl_gui::bootstrap` on a temp
//! data dir (the scripted fake Core — one dead `connect` entry), and a never-opened
//! wallet's first route is the welcome screen (P5-FX-001) — the shell's real fresh-launch
//! state.
//!
//! Visible difference vs main's PNG: main rendered the component's DEFAULT route (an
//! empty onboarding-create shell — the `App` fallback `route`), which the product never
//! boots to; this shot shows the welcome screen.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the app shell at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_welcome()?;
    ctx.draw(window, dark, width, height)
}
