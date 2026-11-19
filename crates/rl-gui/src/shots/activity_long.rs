//! Activity long-list scene (`activity-long` in the P6-W6b registry) — the
//! live regtest world (P6-W6b).
//!
//! The list is long enough to scroll the Flickable column: this scene makes
//! enough REAL outgoing sends (on top of the home funding + the `activity`
//! scene's send) to reach `TARGET_ROWS` activity rows, alternating the
//! ultra-long label — its row is the clipping check (a long label must clip,
//! not overflow the row) — with short labels. Every send goes through the
//! full product flow (form → draft sheet → confirm → mined), so every row is
//! a real broadcast tx.
//!
//! Idempotent per scene re-render: re-renders only top up while the list is
//! below `TARGET_ROWS` (the funded payment + the `activity` scene's send give
//! the base two rows; earlier renders of this scene add more).

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Enough rows to scroll the Flickable at both window sizes (1024x768 and
/// 480x360) — the card wants a long LIST, not just three rows.
const TARGET_ROWS: usize = 7;

/// The ultra-long activity label (long enough to force the row's clipping; the
/// send form does not cap the label, so any length passes).
const LONG_LABEL: &str = "long-activity-row-label-clipping-check-xxxxxxxxxxxxxxxxxxxxxxxxx";

/// Render the activity list with the long-labelled row at `(width, height)`
/// in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rail(Screen::Activity)?;
    // Real sends until the list scrolls. Each iteration: fill the form, open
    // the draft sheet, confirm (broadcast), mine + settle. The long label is
    // the even iterations — its clipped row stays in the visible list.
    // (rt_plain_send closes a stale COMPLETED sheet first — a prior send's
    // receipt — so back-to-back sends work.)
    let faucet = ctx.rt_faucet_address()?;
    for i in 0..TARGET_ROWS {
        if ctx.activity_row_count()? >= TARGET_ROWS {
            break;
        }
        let label = if i % 2 == 0 {
            LONG_LABEL.to_string()
        } else {
            format!("row-{i}")
        };
        ctx.rt_plain_send(&faucet, 0.25, &label, 1)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
    }
    ctx.rail(Screen::Activity)?;
    ctx.pump("long activity rows", 120, |_| {
        ctx.app()
            .is_ok_and(|app| app.global::<rl_gui::Activity>().get_rows().row_count() >= TARGET_ROWS)
    })?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
