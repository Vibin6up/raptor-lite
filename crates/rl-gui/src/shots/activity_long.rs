//! Activity long-list scene (`activity-long` in the P6-W6b registry) — the
//! live regtest world (P6-W6b).
//!
//! The list is long enough to scroll the Flickable column: this scene makes
//! enough REAL outgoing sends (on top of the home funding + the `activity`
//! scene's send, or on its own funding in a standalone render) to reach
//! `TARGET_ROWS` activity rows, alternating the ultra-long label — its row is
//! the clipping check (a long label must clip, not overflow the row) — with
//! short labels. Every send goes through the full product flow (form → draft
//! sheet → confirm → mined), so every row is a real broadcast tx.
//!
//! Each send is drafted only once every row on screen is mined
//! (P6-FSHOTS-F2): the node indexes every sent tx's IS lock by its inputs
//! (Core `validation.cpp:638`, reject reason "tx-txlock-conflict") until the
//! tx is mined and the confirmation height clears it, and a ledger that still
//! shows an earlier send as Unverified/Pending/Instant can re-select a coin
//! that lock still covers — the new spend is then rejected at broadcast and
//! the sheet sits on the error past the 90 s pump. Waiting on the badge
//! state keeps the scene deterministic on a cold env. Since P6-BADGE-2 a row
//! mined under six confirmations is Pending ("Unconfirmed n/6", n >= 1) and
//! only "Unconfirmed 0/6" is unmined, so the guard reads the count
//! (P6-BADGE-2-F1: waiting for "Confirmed" meant six blocks that this scene
//! never mines, and it timed out).
//!
//! Idempotent per scene re-render: re-renders only top up while the list is
//! below `TARGET_ROWS` (the funded payment + the `activity` scene's send give
//! the base two rows in a full run; earlier renders of this scene add more).

use rl_gui::vm::router::Screen;
use rl_gui::{Activity, BadgeStatus};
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

/// True once every activity row is booked mined — no send is still
/// Unverified or unmined, so the node's IS locks no longer cover a coin this
/// scene could select next (see the module docs).
fn all_rows_booked(ctx: &super::ShotCtx) -> bool {
    let rows = match ctx.app() {
        Ok(app) => app.global::<Activity>().get_rows(),
        Err(_) => return false,
    };
    rows.row_count() > 0
        && (0..rows.row_count()).all(|i| {
            rows.row_data(i)
                .is_some_and(|r| mined(r.badge_status, r.badge_label.as_str()))
        })
}

/// A row in a block: "Confirmed" (six or more, Final, or IS-locked in a
/// block), or Pending with a mined count — format::status_badge writes
/// "Unconfirmed n/6" for n >= 1, plain "Unconfirmed" in a block before the
/// tip is known, and "Unconfirmed 0/6" only while unmined.
fn mined(status: BadgeStatus, label: &str) -> bool {
    match status {
        BadgeStatus::Confirmed | BadgeStatus::Final => true,
        BadgeStatus::Pending => label != "Unconfirmed 0/6",
        _ => false,
    }
}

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
    // Standalone funding: a full run gets base coins from the home scene, but
    // a standalone `--screen activity-long` render starts empty and its first
    // send needs spendable funds (the receive address must exist first).
    ctx.rt_receive_address()?;
    ctx.rt_fund(2.0)?;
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
        // Re-enter Activity first: a flush only syncs this section's rows to
        // the slint global while the screen is current (otherwise it just
        // marks the section dirty until an unrelated navigation), so the
        // guard below would read a stale 0-row list forever.
        ctx.rail(Screen::Activity)?;
        // Wait for the earlier rows (the funding here, the `activity` scene's
        // send in a full run, this scene's own prior sends) to be booked
        // mined before drafting the next spend — see the module docs for why
        // a draft on a still-pending row gets its broadcast rejected.
        ctx.pump("earlier rows booked", 120, |_| all_rows_booked(ctx))?;
        let label = if i % 2 == 0 {
            LONG_LABEL.to_string()
        } else {
            format!("row-{i}")
        };
        ctx.rt_plain_send(&faucet, 0.25, &label, 0)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
    }
    ctx.rail(Screen::Activity)?;
    ctx.pump("long activity rows", 120, |_| {
        ctx.app()
            .is_ok_and(|app| app.global::<Activity>().get_rows().row_count() >= TARGET_ROWS)
    })?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
