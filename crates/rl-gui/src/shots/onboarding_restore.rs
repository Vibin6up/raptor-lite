//! Onboarding: restore wallet screen (`onboarding-restore` in the P5-T2
//! registry).
//!
//! Renders the real restore screen through the app shell: a fresh `App`,
//! the theme applied, the router global forced to `Screen::OnboardingRestore`
//! (2 — src/vm/router.rs; the shot must show THIS screen, not the
//! default-route shell), then the same draw procedure as
//! [`super::render_shell`]. The global is seeded with a filled-in form
//! (step 0): a wallet name, the live counter line at "all 12 words valid",
//! Private mode and the month list. No words are seeded — closed lane:
//! nothing secret is rendered.
//!
//! The registry (`mod.rs`) and the tool (`ui_shots.rs`) stay stable; this
//! card edits only this file.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding restore screen (step 0 form) at `(width, height)`
/// in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 2 = Screen::OnboardingRestore.
    app.global::<rl_gui::Router>().set_route(2);
    // Seed the filled form (non-secret state only — the words field stays
    // empty: closed lane).
    let o = app.global::<rl_gui::OnboardingRestore>();
    o.set_step(0);
    o.set_name(SharedString::from("main"));
    o.set_word_count_sel(12);
    o.set_word_counter(SharedString::from("all 12 words valid"));
    o.set_mode_sel(0);
    // The month list, as the form sees it (genesis month through the current
    // month, newest first — P5-A2-2-F1).
    let vm = rl_gui::vm::onboarding_restore::OnboardingRestoreVm::new();
    let months: Vec<SharedString> = vm
        .month_labels()
        .into_iter()
        .map(SharedString::from)
        .collect();
    o.set_months(slint::ModelRc::from(months.as_slice()));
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
