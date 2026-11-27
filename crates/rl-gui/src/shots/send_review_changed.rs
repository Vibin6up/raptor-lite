//! Send review WITH A CHANGE (`send-review-changed` in the P6-W6b registry) —
//! the live regtest world (P6-W6b).
//!
//! The plain review sheet (`send-review`) shows the draft at its default fee;
//! this scene shows the CHANGED case: the send form's fee-preset chip switched
//! off its default (Minimum → Priority, P6-V06) before Next, so the sheet's miner-fee
//! line shows the changed rate instead of the "Wallet default" wording. The flow
//! is the same real one: close whatever sheet the previous scene left open (the
//! product's own cancel) → clear + fill the form (address + amount + label,
//! preset = Priority) → Next → the draft builds against the funded wallet with
//! the priority fee → the sheet opens.
//!
//! After the draw the sheet is closed again (the product's own cancel) so the
//! downstream scenes (`futures`, `send-review-future`) start from the same
//! closed-sheet state they always had — a draft only reserves, so closing is
//! free.
//!
//! Idempotent per scene re-render: every render rebuilds the changed draft (the
//! sheet is closed at the end of the previous render).

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the review sheet with the changed (Priority) fee at `(width, height)`
/// in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // P6-W6a-F2: flush the product's queued door-result events before this
    // scene's sheet operations (see send.rs — the run-9/10/11 wedge).
    ctx.pump_ticks(30);
    // Close the plain sheet the `send-review` scene left open.
    ctx.rt_sheet_cancel()?;
    let faucet = ctx.rt_faucet_address()?;
    // Preset 1 = Priority (the form's row since P6-V06: 0 Minimum · 1 Priority ·
    // 2 Custom): the fee line moves off its default. P6-X55: this was 2 (the
    // pre-V06 "priority"), which now picks Custom with an empty rate, so Next
    // only showed the rate error and no draft was made.
    ctx.rt_plain_send(&faucet, 0.5, "shots", 1)?;
    ctx.pump_ticks(10);
    let px = ctx.draw(window, dark, width, height)?;
    // Restore the closed-sheet state for the downstream scenes.
    ctx.rt_sheet_cancel()?;
    Ok(px)
}
