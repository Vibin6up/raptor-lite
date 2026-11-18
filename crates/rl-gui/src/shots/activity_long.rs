//! Activity long-text scene (`activity-long` in the P6-W6b registry) — the live
//! regtest world (P6-W6b).
//!
//! One more real outgoing send through the product's send form, labelled with a
//! 64-char label — long enough that the activity row has to clip it (the
//! address-book's long CONTACT NAME covers the book row; this covers the
//! activity row). The send VM validates only the address and the amount, so
//! the label passes the form untouched and lands on the row.
//!
//! Idempotent per scene re-render: the guard counts the rows on the Activity
//! screen itself (the funded payment + the `activity` scene's send give two;
//! this scene's send makes three) and only issues the send when it has not
//! happened yet.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The 64-char activity label (long enough to force the row's clipping; the
/// send form does not cap the label, so any length passes — 64 keeps the row
/// visibly clipped at both window sizes without overflowing the row's storage).
const LONG_LABEL: &str = "long-activity-row-label-clipping-check-xxxxxxxxxxxxxxxxxxxxxxxxx";

/// Render the activity list with the long-labelled row at `(width, height)` in
/// `dark` mode.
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
    if rows_now < 3 {
        // The third real send: a small amount, labelled with the 64-char label
        // (preset 1 = Normal, the default fee chip).
        let faucet = ctx.rt_faucet_address()?;
        ctx.rt_plain_send(&faucet, 0.25, LONG_LABEL, 1)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
        ctx.rail(Screen::Activity)?;
        ctx.pump("three activity rows", 120, |_| {
            ctx.app()
                .is_ok_and(|app| app.global::<rl_gui::Activity>().get_rows().row_count() >= 3)
        })?;
    }
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
