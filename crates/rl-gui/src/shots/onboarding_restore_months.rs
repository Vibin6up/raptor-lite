//! The restore screen with the birthday month list OPEN (`onboarding-restore-months`
//! in the P5-T2 registry) — P6-X136 item 3: the list grew from three rows to nine
//! (clamped to the window height) and gained a 1px `Theme.border` line; this scene
//! renders it open so the pair `onboarding-restore` (closed, the default) +
//! `onboarding-restore-months` (open) documents the popup both ways.
//!
//! Reached like `onboarding-restore` (the welcome screen's Restore choice,
//! `ShotCtx::stage_restore`): step 0 in the VM's defaults, no words (closed lane:
//! nothing secret is rendered). The popup is opened by setting the screen's
//! `OnboardingRestore.months-open` flag — the software renderer cannot click
//! the select button — and closed again after the draw, so later scenes see the
//! default (closed) state.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding restore screen (step 0, defaults) with the month list
/// open, at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_restore()?;
    // Open the list the way a shot can (the app opens it on bday-sel's click),
    // then let the popup settle (positioning + focus + the nine rows' layout).
    {
        let app = ctx.app()?;
        app.global::<rl_gui::OnboardingRestore>()
            .set_months_open(true);
    }
    ctx.pump_ticks(20);
    let pixels = ctx.draw(window, dark, width, height)?;
    // Close it again so the next scene does not inherit an open popup.
    {
        let app = ctx.app()?;
        app.global::<rl_gui::OnboardingRestore>()
            .set_months_open(false);
    }
    ctx.pump_ticks(2);
    Ok(pixels)
}
