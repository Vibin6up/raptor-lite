//! Onboarding: outbound services screen (`onboarding-services` in the P5-T2
//! registry).
//!
//! Renders the real services screen through the app shell: a fresh `App`,
//! the theme applied, the router global forced to `Screen::OnboardingServices`
//! (4 — src/vm/router.rs; the shot must show THIS screen, not the
//! default-route shell), then the same draw procedure as
//! [`super::render_shell`]. The global is seeded with the loaded state and
//! the PLAN §6.10 defaults (prices on, update check on, IPFS previews
//! "ask" — the consent-sheet default, P5-A4-2).

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding services screen (loaded, defaults) at
/// `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 4 = Screen::OnboardingServices.
    app.global::<rl_gui::Router>().set_route(4);
    // Seed the loaded state with the PLAN §6.10 defaults.
    let o = app.global::<rl_gui::OnboardingServices>();
    o.set_load_state(1);
    o.set_fiat_price(true);
    o.set_update_check(true);
    o.set_ipfs_sel(0);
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
