//! The app shell (window + theme tokens; P5-B0-1). This screen IS the shell, so it renders
//! the real shell end to end — there is no placeholder to replace. Edit only this file when the
//! shell's rendering changes; the registry (`mod.rs`) and the tool stay stable (P5-T2).

use super::render_shell;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the app shell at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render_shell(window, dark, width, height)
}
