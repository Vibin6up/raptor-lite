//! Send screen with Send all on (`send-all` in the P5-T2 registry) — the
//! live regtest world (P6-V05, Fable 002).
//!
//! The form is filled like the `send` scene (a fresh harness faucet address,
//! through the product's own callbacks), then Send all goes on through the
//! switch's own callback: the product fires its Send-all preview draft
//! (`SendAmount::Max`; a draft — nothing is broadcast) and the scene waits for
//! it to land, so the shot shows the read-only box with the after-fee amount,
//! the Fee and Total rows directly under it, and Fee included locked on.
//!
//! After drawing, Send all goes off again: the next scene (`send-review`)
//! drafts a plain send from the same form.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send form with Send all on (regtest) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // The `send` scene's preroll: flush queued product events before the
    // sheet/form mutations (P6-W6a-F2).
    ctx.pump_ticks(30);
    ctx.rt_sheet_cancel()?;
    let faucet = ctx.rt_faucet_address()?;
    ctx.rt_fill_form(&faucet, 0.5, "shots", 1)?;
    println!("send-all: step send all on");
    ctx.rt_send_all(true)?;
    ctx.pump_ticks(10);
    let shot = ctx.draw(window, dark, width, height);
    println!("send-all: step send all off");
    ctx.rt_send_all(false)?;
    shot
}
