//! Settings: security screen (`settings-security` in the P5-T2 registry).
//!
//! Renders the real screen through the app shell (P5-B3-2): a fresh `App`,
//! the theme applied, the router global forced to `Screen::SettingsSecurity`
//! (18 — src/vm/router.rs), the `Security` global seeded with a
//! representative mid-session state (the auto-lock field set, the words
//! revealed — BIP39 test vectors only; closed lane), then the same draw
//! procedure as [`super::render_shell`]. The registry (`mod.rs`) and the
//! tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the security settings screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 18 = Screen::SettingsSecurity.
    app.global::<rl_gui::Router>().set_route(18);
    // Seed the screen state (the app VM would write these from the core; a
    // shot shows a representative mid-session state).
    let s = app.global::<rl_gui::Security>();
    s.set_auto_lock(SharedString::from("15"));
    // The revealed words (the screen's distinctive state): BIP39 test-vector
    // words — closed lane, vectors only.
    let words: Vec<SharedString> = [
        "letter", "advice", "cage", "absurd", "amount", "doctor", "acoustic", "avoid", "letter",
        "advice", "cage", "absurd", "amount", "doctor", "acoustic", "avoid", "letter", "advice",
        "cage", "absurd", "amount", "doctor", "acoustic", "avoid",
    ]
    .iter()
    .map(|w| SharedString::from(*w))
    .collect();
    s.set_words(slint::ModelRc::from(words.as_slice()));
    s.set_has_words(true);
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
