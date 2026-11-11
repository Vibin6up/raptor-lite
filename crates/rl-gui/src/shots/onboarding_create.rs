//! Onboarding: create wallet screen (`onboarding-create` in the P5-T2 registry).
//!
//! Renders the real create screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::OnboardingCreate` (1 —
//! src/vm/router.rs, Claude's P5-A1-R note: the shot must show THIS screen, not
//! the default-route shell), then the same draw procedure as
//! [`super::render_shell`]. The global is seeded with the WORDS step (step 1)
//! and the BIP39 test-vector words — the screen's distinctive state (the words
//! shown once); closed lane: test vectors only.
//!
//! The registry (`mod.rs`) and the tool (`ui_shots.rs`) stay stable; this card
//! edits only this file.

use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding create screen (words step) at `(width, height)` in
/// `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 1 = Screen::OnboardingCreate.
    app.global::<rl_gui::Router>().set_route(1);
    // Seed the words step (step 1) so the shot shows the grid — the state that
    // defines this screen. BIP39 test-vector words (closed lane: vectors only).
    let o = app.global::<rl_gui::Onboarding>();
    o.set_step(1);
    o.set_step_subtitle(SharedString::from("Step 2 of 3 — write down the words."));
    let words: Vec<SharedString> = [
        "letter", "advice", "cage", "absurd", "amount", "doctor", "acoustic", "avoid", "letter",
        "advice", "cage", "absurd", "amount", "doctor", "acoustic", "avoid", "letter", "advice",
        "cage", "absurd", "amount", "doctor", "acoustic", "avoid",
    ]
    .iter()
    .map(|w| SharedString::from(*w))
    .collect();
    o.set_words(slint::ModelRc::from(words.as_slice()));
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
