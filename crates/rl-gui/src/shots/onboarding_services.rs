//! Onboarding: outbound services screen (`onboarding-services` in the P5-T2 registry) —
//! through the bootstrap (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_services` runs the WHOLE create flow through the product's own
//! callbacks (back to Create, name + password, the words step, verify three) and lands on
//! this screen with the wallet's local settings loaded (`Core::settings` — a local read,
//! so it works offline: the PLAN §6.10 defaults — prices on, update check on, the asset
//! name check on (P6-AS9b), IPFS previews "ask"). The load lands the name-check switch
//! on the `OnboardingServices` global (the `SettingsLoad` read), so the fourth card shows
//! without any hand-seeded property.
//!
//! Visible difference vs main's PNG: the fourth card (the asset-name check, on) sits
//! between the update card and the IPFS card.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding services screen (loaded, defaults) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_services()?;
    ctx.draw(window, dark, width, height)
}
