//! Activity screen (`activity` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! History rows come from real chain activity: the harness-funded incoming payment
//! (see `home`) plus one real outgoing send through the product's own send form →
//! draft sheet → vault confirm → the harness mines and settles the tx. The list
//! shows both rows (received + sent, badge states, relative times, amounts) with
//! the search chip row on top.
//!
//! Idempotent per scene re-render: the guard counts the rows on the Activity
//! screen itself and only issues the outgoing send when it has not happened yet.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the activity list (regtest) at `(width, height)` in `dark` mode.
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
        ctx.rt_plain_send(&faucet, 1.0, "shots", 1)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
        ctx.rail(Screen::Activity)?;
        ctx.pump("two activity rows", 120, |_| {
            ctx.app()
                .is_ok_and(|app| app.global::<rl_gui::Activity>().get_rows().row_count() >= 2)
        })?;
    }
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
