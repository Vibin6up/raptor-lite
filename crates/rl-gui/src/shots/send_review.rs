//! Send review sheet (`send-review` in the P5-T2 registry) — through the bootstrap
//! (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, the send flow (home's Send button), then the review route the
//! form's Next reaches. A draft CANNOT be created offline (no coins to spend), so the
//! sheet sits in its closed/empty state — the honest state of route 10 for a zero-balance
//! wallet.
//!
//! Visible difference vs main's PNG: main seeded a completed plain draft (payment +
//! labelled change, the miner fee, the total leaving the wallet) and pushed the sheet
//! open; the offline product reaches route 10 with the sheet fully hidden (`SendReview
//! .sheet-open` false — no `Core::draft_send` result), so the route renders only the
//! flat background.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send review sheet (closed/empty) at `(width, height)` in `dark` mode.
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
            .navigate(Screen::SendReview);
    }
    ctx.pump("review route", 10, |v| v.route() == Screen::SendReview)?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
