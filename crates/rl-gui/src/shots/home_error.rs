//! Home error state (`home-error` in the P6-W6b registry) — the offline mainnet
//! world.
//!
//! The offline world's Core dials a dead loopback endpoint, so every sync attempt
//! fails and the product enters its backoff: the sync pill shows the "Retrying in
//! N s" line with "No peers connected" on the detail line (format::sync_pill —
//! the retry countdown beats the plain percentage; P6-X59: the dial error in user
//! words, the raw text in the log only). That is exactly what an
//! offline wallet sees. The scene waits for the retry report to land (the VM's
//! `HomeVm::sync().next_retry_secs` becomes `Some`) so the draw shows the backoff
//! line, not the initial "Syncing 0 %" startup line.
//!
//! Idempotent per scene re-render: the pill stays in backoff while the endpoint
//! stays dead, so a later variant just re-draws.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render Home in its offline backoff state at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    // The dial failure lands on the first retry cycle after boot; the retry
    // countdown then drives the pill's "Retrying in N s" line until the (never
    // successful) redial. Wait for the report rather than a fixed sleep.
    ctx.pump("pill backoff line", 300, |v| {
        v.home().sync().is_some_and(|s| s.next_retry_secs.is_some())
    })?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
