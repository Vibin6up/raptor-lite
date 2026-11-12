//! Settings screen (`settings` in the P5-T2 registry).
//!
//! Renders the real settings screen through the app shell (P5-B3-1): a
//! fresh `App`, the theme applied, the router global forced to
//! `Screen::Settings` (16 — src/vm/router.rs), then the same draw
//! procedure as [`super::render_shell`]. The registry (`mod.rs`) and the
//! tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the settings screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // Each shot shows the theme it renders (P5-B3-F1 finding 2 — the dark
    // variant rendered dark while the Theme chip still read 'Light',
    // `theme-choice` defaulting to 0): the chip mirrors the dark flag.
    app.global::<rl_gui::Settings>()
        .set_theme_choice(if dark { 1 } else { 0 });
    // The router global (ui/app.slint): `route` 16 = Screen::Settings.
    app.global::<rl_gui::Router>().set_route(16);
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
