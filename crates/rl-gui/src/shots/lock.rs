//! Lock screen (`lock` in the P5-T2 registry) — through the bootstrap (P6-W6a, Fable
//! 030).
//!
//! `ShotCtx::stage_locked`: stop the app and bootstrap AGAIN on the same data dir. The
//! wallet exists now (the product's onboarding created it), so the bootstrap's
//! first-route pick is the lock screen (P5-FX-001) — the relaunch the product shows a
//! returning user. The password field is empty (closed lane: nothing secret is
//! rendered).
//!
//! Visible difference vs main's PNG: none expected — the same screen, now reached by a
//! real second bootstrap instead of a forced route.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the lock screen (a real relaunch on a wallet-holding dir) at
/// `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_locked()?;
    ctx.draw(window, dark, width, height)
}
