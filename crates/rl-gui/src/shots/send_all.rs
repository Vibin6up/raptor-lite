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
//! P6-X68 (screenshot review): the form overflows the window fold — the
//! rc.1 shot caught the "Next" button below it. The scene now lays the screen
//! out at this size first (the window still holds the previous scene's size,
//! where the press point may land on a control), scrolls the form to its end
//! (`scroll_to_bottom`, whose loud check fails if it never scrolls) and draws
//! the settled bottom: the read-only box, the Fee and Total rows and Next.
//!
//! After drawing, Send all goes off again: the next scene (`send-review`)
//! drafts a plain send from the same form.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::LogicalPosition;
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
    ctx.rt_fill_form(&faucet, 0.5, "shots", 0)?;
    println!("send-all: step send all on");
    ctx.rt_send_all(true)?;
    ctx.pump_ticks(10);
    // P6-X68: lay the screen out at THIS size first — the press point must
    // not land on a previous-size control (the tools.rs pattern).
    ctx.draw(window, dark, width, height)?;
    // The press point: in the gap between the rail and the form column at
    // 1024 (right of the 672 px column), and just inside the content edge at
    // 480 — the same shape the tools scene drags from at these sizes.
    let rail = if width >= 720 { 144.0 } else { 0.0 };
    let half = f32::from(u16::try_from(height).unwrap_or(u16::MAX)) / 2.0;
    let pos = LogicalPosition::new(rail + 16.0 + 6.0, half);
    // The form overflows the fold at every size: scroll to its end so the
    // Fee and Total rows and the Next button all show (the loud check).
    ctx.scroll_to_bottom(window, dark, width, height, pos)?;
    ctx.pump_ticks(5);
    let shot = ctx.draw(window, dark, width, height);
    println!("send-all: step send all off");
    ctx.rt_send_all(false)?;
    shot
}
