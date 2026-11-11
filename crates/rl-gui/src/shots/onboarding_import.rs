//! Onboarding: import keys screen (`onboarding-import` in the P5-T2
//! registry).
//!
//! Renders the real import screen through the app shell: a fresh `App`,
//! the theme applied, the router global forced to `Screen::OnboardingImport`
//! (3 — src/vm/router.rs; the shot must show THIS screen, not the
//! default-route shell), then the same draw procedure as
//! [`super::render_shell`]. The global is seeded with a filled-in form
//! (step 0): a wallet name and the dump-file source picked with a path —
//! no WIF/xpub text is seeded: closed lane, nothing secret is rendered.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding import screen (step 0 form) at `(width, height)`
/// in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 3 = Screen::OnboardingImport.
    app.global::<rl_gui::Router>().set_route(3);
    // Seed the filled form (non-secret state only — the WIF / xpub fields
    // stay empty: closed lane).
    let o = app.global::<rl_gui::OnboardingImport>();
    o.set_step(0);
    o.set_name(SharedString::from("imported"));
    o.set_source_sel(0);
    o.set_dump_path(SharedString::from("/home/user/dumpwallet.txt"));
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
