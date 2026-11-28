//! Asset review sheet (`asset-review-sheet` + `asset-review-sheet-unique` in the
//! P5-T2 registry) — the live regtest world (P6-W6a-F1).
//!
//! Both sheets come from real `Core::draft_asset_send` drafts on the real asset
//! the harness issued (the previous scenes):
//!
//! * Fungible: the asset detail's own send form (a real faucet recipient and an
//!   amount in the asset's decimals) filled, the send fired, and the sheet opens
//!   with its asset row (fee lines, total, confirm row). P6-X85: the runner
//!   starts the harness's regtest Electrum server, so the asset becomes
//!   Verified (the ladder's only `Verified` writer is the Electrum rung) and the
//!   real sheet renders; a gate that never opens fails the scene. Without that
//!   server (`RL_SHOTS_REGTEST_ELECTRUM` unset) the asset can never verify, so
//!   the scene renders the detail with the form filled and prints the reason
//!   (Michael 11-21, option B).
//! * Unique (NFT): the NFT unit held by the wallet, its unique id filled through
//!   the detail's own callback (send-ready), the send fired, the sheet opens in
//!   its unique variant. When the harness cannot issue/send the unit, the scene
//!   keeps the Assets list on screen and prints why.
//!
//! Idempotent per scene re-render: each entry is a no-op when its sheet is
//! already open; when the route moved off the detail (an unrelated send's
//! confirm resets the router to Home — P5-FX-010) the fungible entry re-rails
//! through `rt_asset_select` first, so the form is never filled into a screen
//! that is not rendered.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the fungible asset review sheet (regtest) at `(width, height)` in
/// `dark` mode. P6-X85: with the harness's regtest Electrum server the asset
/// verifies and the real sheet renders. Without it (PLAN §6.8 — the ladder's
/// only `Verified` writer is the Electrum rung) the product shows the selected
/// asset as unverified with sending disabled, and the scene leaves the asset
/// detail on screen with the form filled, prints the reason and renders that
/// (Michael 11-21, option B).
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rt_asset_sheet()?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}

/// Render the unique (NFT) asset review sheet (regtest) at `(width, height)` in
/// `dark` mode. When the product/harness could not reach the state, the Assets
/// list is rendered instead (the reason is printed on stdout).
pub fn render_unique(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    let drafted = ctx.rt_asset_unique_sheet()?;
    if !drafted {
        println!(
            "asset-review-sheet-unique: rendered the Assets list instead \
             (the unique sheet could not be drafted — see the reason above)"
        );
    }
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
