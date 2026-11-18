//! Create flow's VERIFY step (`onboarding-create-verify` in the P6-W6b
//! registry) — the throwaway verify world (P6-W6b).
//!
//! The mainnet world's scripted onboarding completes past the verify step in one
//! pass (words → verify → services) and the create VM has no transition back, so
//! this scene runs on its own world: `ShotCtx::use_verify_fresh` rebuilds a fresh
//! wallet dir and drives welcome → create → name + password → the words step →
//! the VERIFY step, and leaves it there. The draw shows the three "Word N" slots
//! with their fields EMPTY — the closed lane holds: no mnemonic word text is ever
//! rendered by a shot (the words live only in the VM's memory; the mainnet scene
//! submits them through the verify callback without them ever reaching a frame).
//!
//! The verify step is a one-pass state, so each render gets a genuinely fresh
//! first-time verify draw (a new world per render; the superseded world's dir is
//! removed at the end of the run).

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the verify step (three slots, empty fields) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_verify_fresh()?;
    // Let the verify screen settle (focus + the three slot bindings) before the
    // frame.
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
