//! Lock screen (`lock` in the P5-T2 registry).
//!
//! Renders the real lock screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Lock` (0 —
//! src/vm/router.rs), then the same draw procedure as [`super::render_shell`].
//! The registry (`mod.rs`) and the tool (`ui_shots.rs`) stay stable; the lock
//! screen card later edits `ui/screens/lock.slint` only, and this shot follows.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the lock screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 0 = Screen::Lock.
    app.global::<rl_gui::Router>().set_route(0);
    app.show()?;
    window.set_size(slint::PhysicalSize::new(width, height));
    app.window().request_redraw();
    slint::platform::update_timers_and_animations();
    let mut buf = vec![PremultipliedRgbaColor::default(); (width * height) as usize];
    let drew = window.draw_if_needed(|r| {
        let _ = r.render(&mut buf, width as usize);
    });
    if !drew {
        return Err("the software window did not repaint after a forced redraw".into());
    }
    Ok(buf)
}
