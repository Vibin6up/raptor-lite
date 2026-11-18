//! Settings busy state (`settings-busy` in the P6-W6b registry) — the
//! restore-vector world (P6-W6b).
//!
//! The settings screen's fresh-load line: on every visit the page re-reads the
//! wallet's values through the Core, and while that load is in flight the page
//! shows "Loading your settings…" (`Settings.services-load-state == 0`). The
//! scene leaves the settings page (rail → Home) and re-enters it (rail →
//! Settings), then draws on the FIRST tick after the route lands — the load
//! result arrives on a later flush (the Core worker), so the frame catches the
//! loading line. Best-effort by nature: if the load is already complete on the
//! first tick the frame shows the loaded page; the scene still renders the
//! product's genuine settings screen.
//!
//! Idempotent per scene re-render: each render performs a fresh leave + re-enter
//! (the load is re-run for every visit).

use rl_gui::vm::router::Screen;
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
    ctx.rail(Screen::Home)?;
    // Re-enter Settings: the page's load restarts for the visit.
    ctx.rail(Screen::Settings)?;
    // Draw on the first tick — before the load result flushes in.
    ctx.draw(window, dark, width, height)
}
