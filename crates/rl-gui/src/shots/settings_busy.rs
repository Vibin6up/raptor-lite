//! Settings busy state (`settings-busy` in the P6-W6b registry) — the
//! restore-vector world (P6-W6b).
//!
//! The settings screen's fresh-load line: on every visit the page re-reads
//! the wallet's values through the Core, and while that load is in flight
//! the page shows "Loading your settings…" (`Settings.services-load-state
//! == 0`). The scene settles the world, leaves the settings page (rail →
//! Home via `stage_restore_home`) and re-enters it — the entry fires a FRESH
//! services VM (a fresh VM starts `Loading` and `enter_settings` re-issues
//! the read). The draw then follows the SHORTEST tick path so the frame can
//! catch the loading line. Best-effort by nature: the read is a local
//! sqlite read that usually lands within the entry's own settle tick, in
//! which case the frame shows the loaded page — the scene still renders the
//! product's genuine settings screen.
//!
//! P6-X68 (launch-week): the theme chip mirrors the scheme this shot
//! renders (like `settings::render` — the rc1 shot drew a stale "Light"
//! chip in the dark render), and the colour-scheme chip mirrors the run.
//!
//! Idempotent per scene re-render: each render performs a fresh leave +
//! re-enter (the load is re-run for every visit).

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the settings screen in its fresh-load state at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    // The world is at Home after `settings-security-words` (a no-op if so).
    ctx.stage_restore_home()?;
    // Settle whatever door results the previous scenes left in flight.
    ctx.pump_ticks(10);
    let app = ctx.app()?;
    // Re-enter Settings directly (no extra settle round): the route lands
    // synchronously in the callback and `enter_settings` fires the fresh
    // services load (the new shared VM starts `Loading`).
    app.global::<rl_gui::Nav>()
        .invoke_item_selected(Screen::Settings.discriminant());
    // One tick: the VM syncs the route onto the screen; the settings read
    // may still be in flight on the Core worker — if it has not landed, the
    // frame catches "Loading your settings…".
    ctx.pump_ticks(1);
    // P6-X68: each shot shows the theme it renders (the product's own chips,
    // driven like a user — `settings::render`'s pattern).
    app.global::<rl_gui::Settings>()
        .set_theme_choice(if dark { 1 } else { 0 });
    // P6-THEMES: and the colour-scheme chip mirrors the scheme the run renders.
    app.global::<rl_gui::Settings>()
        .set_scheme_choice(super::scheme().index());
    ctx.pump_ticks(5);
    let pixels = ctx.draw(window, dark, width, height)?;
    // Let the load land so later scenes see a settled services section.
    ctx.pump_ticks(10);
    Ok(pixels)
}
