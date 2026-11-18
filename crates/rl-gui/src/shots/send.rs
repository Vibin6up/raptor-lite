//! Send screen (`send` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! The form is filled through the product's own callbacks: a real regtest
//! recipient (a fresh harness faucet address), an amount within the funded
//! balance, and a label — so Next enables exactly as it does for a user, with
//! the spendable line showing the real confirmed balance. The sheet stays
//! CLOSED: this scene is the form state; the next scene presses Next.
//!
//! Idempotent per scene re-render: the form is cleared and re-filled with the
//! same values each render (the VM keeps values across screen visits).
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the filled send form (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // Close whatever sheet a previous scene left open (the product's own cancel).
    ctx.rt_sheet_cancel()?;
    let faucet = ctx.rt_faucet_address()?;
    ctx.rt_fill_form(&faucet, 0.5)?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
