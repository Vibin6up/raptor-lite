//! Onboarding: welcome screen (`onboarding-welcome` in the P5-T2 registry,
//! P5-FX-002a item 1).
//!
//! Renders the real welcome screen through the app shell: a fresh `App`,
//! the theme applied, the router global forced to
//! `Screen::OnboardingWelcome` (20 — src/vm/router.rs; a wallet-less start
//! routes here — bootstrap), then the same draw procedure as
//! [`super::render_shell`]. The screen is static (the three choices), so
//! there is nothing to seed.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the welcome screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 20 = Screen::OnboardingWelcome.
    app.global::<rl_gui::Router>().set_route(20);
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
