//! Send screen (`send` in the P5-T2 registry) — through the bootstrap (P6-W6a, Fable
//! 030).
//!
//! `ShotCtx::stage_home`, back to Home (rail), then the home screen's Send button (its
//! `send-requested` callback — the product path). The form opens empty: zero balance, no
//! recipient, no amount, the fee preset at its default, Next disabled (nothing to draft
//! with).
//!
//! Visible difference vs main's PNG: main pre-filled the form (address, an RTM amount,
//! a label, the rate line, the balance line and an enabled fiat toggle); the product
//! shows the fresh form.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send screen (fresh empty form) at `(width, height)` in `dark` mode.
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
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
