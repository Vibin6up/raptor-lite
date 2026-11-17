//! Asset review sheets (P5-V-F3 N6: `asset-review-sheet` + `asset-review-sheet-unique`
//! in the P5-T2 registry) — through the bootstrap (P6-W6a, Fable 030).
//!
//! Both entries share the review sheet (route 10 — the same sheet + confirm path as the
//! send flow, `ui/screens/send-review.slint`). `ShotCtx::stage_home`, the send flow,
//! then the review route: an asset CANNOT be drafted offline (no assets exist), so the
//! sheet sits in its closed/empty state.
//!
//! Visible difference vs main's PNG: main seeded a FUNGIBLE draft (`50.25` of `GAMMA`)
//! and, for the unique entry, a named run (`PFP #5–#9 (5 NFTs)`); offline no draft
//! exists, so both entries render the sheet's empty state — the difference between them
//! is documentary only.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Drive the shared world to the review route (stage_home → home's Send button →
/// route 10) and settle the sheet's bindings.
fn to_review(ctx: &mut super::ShotCtx) -> Result<(), super::ShotError> {
    ctx.stage_home()?;
    let app = ctx.app()?;
    app.global::<rl_gui::Home>().invoke_send_requested();
    ctx.pump("send route", 10, |v| v.route() == Screen::Send)?;
    {
        let vm = ctx.vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .navigate(Screen::SendReview);
    }
    ctx.pump("review route", 10, |v| v.route() == Screen::SendReview)?;
    ctx.pump_ticks(10);
    Ok(())
}

/// Render the asset review sheet (the shared route 10, closed/empty) at
/// `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    to_review(ctx)?;
    ctx.draw(window, dark, width, height)
}

/// The unique-asset entry: the same shared sheet (no draft exists offline, so the
/// unique variant renders the same empty state — see the module docs).
pub fn render_unique(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    to_review(ctx)?;
    ctx.draw(window, dark, width, height)
}
