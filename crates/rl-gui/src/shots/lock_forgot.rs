//! The forgotten-password form (`lock-forgot`, P6-X140) over the lock screen
//! the `lock` scenes left running. Nothing is typed (closed lane); the form
//! closes again so a re-render starts from the lock screen.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the form at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    let app = ctx.app()?;
    app.global::<rl_gui::Lock>().invoke_forgot_password();
    ctx.pump_ticks(5);
    let out = ctx.draw(window, dark, width, height);
    app.global::<rl_gui::Nav>().invoke_back();
    ctx.pump_ticks(5);
    out
}
