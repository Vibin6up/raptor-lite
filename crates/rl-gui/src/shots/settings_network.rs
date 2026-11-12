//! Network & peers settings screen (`settings-network` in the P5-T2
//! registry).
//!
//! Renders the real screen through the app shell (P5-B3-1): a fresh `App`,
//! the theme applied, the router global forced to `Screen::SettingsNetwork`
//! (17 — src/vm/router.rs), the `SettingsNetwork` global seeded with a
//! representative peers line + field values (a shot has no live core),
//! then the same draw procedure as [`super::render_shell`]. The registry
//! (`mod.rs`) and the tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the network & peers settings screen at `(width, height)` in
/// `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 17 = Screen::SettingsNetwork.
    app.global::<rl_gui::Router>().set_route(17);
    // Seed the screen state (the app VM would write these from the core;
    // a shot shows a representative mid-session state).
    app.global::<rl_gui::SettingsNetwork>()
        .set_peers_text(SharedString::from("4/8 peers · 3 network groups"));
    app.global::<rl_gui::SettingsNetwork>()
        .set_socks5_value(SharedString::from("socks5://127.0.0.1:9050"));
    app.global::<rl_gui::SettingsNetwork>()
        .set_electrum_enabled(true);
    app.global::<rl_gui::SettingsNetwork>()
        .set_electrum_value(SharedString::from("tcp://127.0.0.1:50001"));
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
