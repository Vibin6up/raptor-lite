//! Assets long-list scene (`assets-long` in the P6-W6b registry) — the live
//! regtest world (P6-W6b).
//!
//! The list is long enough to scroll the Flickable column: this scene issues
//! enough EXTRA assets (on top of this run's SHOTS asset) to reach
//! `TARGET_ROWS` rows, including one with an ultra-long name — its row is the
//! clipping check (a long name must clip, not overflow the row). P6-X85: with
//! the harness's regtest Electrum server (the runner's default) each issued row
//! is waited for under its real, verified name, so the list shows real names
//! (the long one included), not asset ids.
//!
//! Idempotent per scene re-render and per reused env: the long-name row is
//! issued only when it is absent, and the short top-up only issues while the
//! list is below `TARGET_ROWS` (earlier runs' rows on a shared env count
//! toward the length — the shot is about a LONG list).

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Enough rows to scroll the Flickable at both window sizes (1024x768 and
/// 480x360) — the card wants a long LIST, not just two rows.
const TARGET_ROWS: usize = 5;

/// The ultra-long root-asset name (uppercase, as a root asset name must be)
/// whose row is the clipping check.
const ASSET_LONG: &str = "ULTRALONGROOTASSETNAMEFORCLIPPINGXXXXXXX";

/// Render the Assets list with the long-named row at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // The long-name row (the clipping check) — issued only if this run has
    // not issued it yet (scene re-renders reuse it; a per-run name keeps a
    // reused env from colliding with an earlier run's fixed-name asset).
    let long_name = ctx.asset_name(ASSET_LONG)?;
    if !ctx.asset_row_present(&long_name)? {
        ctx.rt_asset_issue(&long_name, "5")?;
    } else {
        ctx.rail(Screen::Assets)?;
    }
    // Top up with short-named rows until the list scrolls. Bounded and
    // idempotent: each extra name is unique per run, and an already-present
    // extra (a re-render) costs nothing.
    for i in 0..TARGET_ROWS {
        if ctx.asset_row_count()? >= TARGET_ROWS {
            break;
        }
        let extra = ctx.asset_name(&format!("LONG{i}"))?;
        if !ctx.asset_row_present(&extra)? {
            ctx.rt_asset_issue(&extra, "2")?;
        }
    }
    ctx.pump("long asset rows", 120, |_| {
        ctx.app()
            .is_ok_and(|app| app.global::<rl_gui::Assets>().get_rows().row_count() >= TARGET_ROWS)
    })?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
