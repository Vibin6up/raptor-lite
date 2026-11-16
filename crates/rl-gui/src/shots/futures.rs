//! Futures screen (`futures` in the P5-T2 registry).
//!
//! Renders the real futures screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Futures` (8 —
//! src/vm/router.rs) with the `Futures` global populated (one INCOMING
//! height-locked row mid-countdown and one OUTGOING row mid-countdown naming
//! its recipient — both states the product can reach after P6-FUT-1, where
//! an outgoing row is a future we sent for another address and is never
//! `spendable` by us — so the shot shows THIS screen in a reachable state,
//! not the default route), then the same draw procedure as
//! [`super::render_shell`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `Futures` global with sample data (the VM shape:
/// src/vm/futures.rs's `sync_to_global` writes the same properties from the
/// `Core::futures` result + the tip + the wall clock).
fn sample_futures(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Futures>();
    g.set_incoming(ModelRc::new(VecModel::from(vec![rl_gui::FutureRow {
        amount: SharedString::from("1.5 RTM"),
        recipient: SharedString::from(""),
        recipient_full: SharedString::from(""),
        rule: SharedString::from("Unlocks 10 blocks after confirmation"),
        countdown: SharedString::from("in 5 blocks"),
    }])));
    // A future we sent FOR another address: the recipient shows in short
    // form (full on hover), and the countdown is the recipient's claim
    // window (an outgoing row is never "Spendable" by us — P6-FUT-1).
    g.set_outgoing(ModelRc::new(VecModel::from(vec![rl_gui::FutureRow {
        amount: SharedString::from("2 RTM"),
        recipient: SharedString::from("RM8DtK…Qg5UFh"),
        recipient_full: SharedString::from("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh"),
        rule: SharedString::from("Unlocks 10 blocks after confirmation"),
        countdown: SharedString::from("in 5 blocks"),
    }])));
}

/// Render the futures screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Futures (8).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Futures.discriminant());
    sample_futures(&app);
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
