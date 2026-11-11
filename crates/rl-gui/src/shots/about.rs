//! About screen (`about` in the P5-T2 registry).
//!
//! Renders the real screen through the app shell (P5-B3-2): a fresh `App`,
//! the theme applied, the router global forced to `Screen::About` (19 —
//! src/vm/router.rs), the `About` global seeded with a representative
//! checked state (this build's version, a newer latest-release tag and its
//! release-notes link — a verified github.com releases URL of this repo,
//! the gated line of decision 4), then the same draw procedure as
//! [`super::render_shell`]. The registry (`mod.rs`) and the tool
//! (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the About screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 19 = Screen::About.
    app.global::<rl_gui::Router>().set_route(19);
    // Seed the screen state (the app VM would write these after an update
    // check; a shot shows a representative checked state).
    let a = app.global::<rl_gui::About>();
    a.set_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    a.set_update_tag(SharedString::from("v0.9.1"));
    a.set_release_notes_url(SharedString::from(
        "https://github.com/inodezRW/raptor-lite/releases/tag/v0.9.1",
    ));
    a.set_update_newer(true);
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
