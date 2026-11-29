//! Activity screen with the status legend OPEN (`activity-legend` in the
//! P5-T2 registry) — P6-BADGE-2 item 2: the legend moved behind the header's
//! info button; this scene renders the revealed state (the card title, the
//! three legend lines, the Close button) so the pair `activity` (closed, the
//! default) + `activity-legend` (open) documents the toggle both ways.
//!
//! Runs after `activity` (registry order), so the two real rows already
//! exist; the idempotent guard is the same as `activity::render`'s (a
//! standalone `--screen activity-legend` run funds and sends its own row).
//! The legend is closed again after the draw so later scenes see the
//! default (hidden) state.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the activity list (regtest) with the legend overlay open, at
/// `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rail(Screen::Activity)?;
    let rows_now = {
        let app = ctx.app()?;
        app.global::<rl_gui::Activity>().get_rows().row_count()
    };
    if rows_now < 2 {
        // One real outgoing send gives the "Sent" row (the incoming funded payment
        // already provides a "Received" row).
        let faucet = ctx.rt_faucet_address()?;
        ctx.rt_plain_send(&faucet, 1.0, "shots", 0)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
        ctx.rail(Screen::Activity)?;
        ctx.pump("two activity rows", 120, |_| {
            ctx.app()
                .is_ok_and(|app| app.global::<rl_gui::Activity>().get_rows().row_count() >= 2)
        })?;
    }
    // Reveal the legend the way the user would (the info button toggles the
    // same property), then draw; close it again afterwards.
    // P6-X68 (item 9): a "Sent" toast from the send above can still be on
    // screen — at 480 its chip sat over the legend card in the render. Clear
    // it first (a scene-only fix: toasts floating over content is normal kit
    // behaviour; the shot just needs the dialog unobstructed).
    ctx.hide_toast_before_press()?;
    {
        let app = ctx.app()?;
        app.global::<rl_gui::Activity>().set_legend_open(true);
    }
    ctx.pump_ticks(20);
    let pixels = ctx.draw(window, dark, width, height)?;
    {
        let app = ctx.app()?;
        app.global::<rl_gui::Activity>().set_legend_open(false);
    }
    ctx.pump_ticks(5);
    Ok(pixels)
}
