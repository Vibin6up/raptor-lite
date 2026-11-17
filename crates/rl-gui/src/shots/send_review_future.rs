//! Send review future screen (`send-review-future` in the P5-T2 registry) — through the
//! bootstrap (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, the send flow (home's Send button), then the FUTURE review
//! route (11) — the sheet the form's "Make this a Future" expander reaches. Nothing can
//! be drafted offline (no coins), so the sheet is fully hidden and the route renders
//! only the flat background.
//!
//! Visible difference vs main's PNG: main seeded a drafted future send (one locked
//! output, miner + special fees, the lock line with an "about `<date>`" estimate, the
//! Core warning, the expander open with the drafted durations prefilled) and pushed the
//! sheet open; the offline product renders the closed state — flat background.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send review future screen (closed sheet) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    let app = ctx.app()?;
    app.global::<rl_gui::Home>().invoke_send_requested();
    ctx.pump("send route", 10, |v| v.route() == Screen::Send)?;
    {
        let vm = ctx.vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .navigate(Screen::SendReviewFuture);
    }
    ctx.pump("future review route", 10, |v| {
        v.route() == Screen::SendReviewFuture
    })?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
