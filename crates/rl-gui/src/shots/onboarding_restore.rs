//! Onboarding: restore wallet screen (`onboarding-restore` in the P5-T2 registry).
//!
//! Placeholder: renders the themed app shell until this screen's card fills it in.
//! Screen cards edit only this file; the registry (`mod.rs`) and the tool
//! (`ui_shots.rs`) stay stable, so parallel lanes never collide here.

use super::render_shell;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render `Onboarding: restore wallet` at `(width, height)` in `dark` mode (placeholder: the app shell).
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render_shell(window, dark, width, height)
}
