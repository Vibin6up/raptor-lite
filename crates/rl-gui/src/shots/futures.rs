//! Futures screen (`futures` in the P5-T2 registry).
//!
//! Renders the real futures screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Futures` (8 —
//! src/vm/router.rs) with the `Futures` global populated (an incoming
//! height-locked row mid-countdown, an incoming unconfirmed row waiting, and
//! an outgoing double-trigger row already spendable — so the shot shows THIS
//! screen in a rich state, not the default route), then the same draw
//! procedure as [`super::render_shell`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `Futures` global with sample data (the VM shape:
/// src/vm/futures.rs's `sync_to_global` writes the same properties from the
/// `Core::futures` result + the tip + the wall clock).
fn sample_futures(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Futures>();
    g.set_incoming(ModelRc::new(VecModel::from(vec![
        rl_gui::FutureRow {
            amount: SharedString::from("1.5 RTM"),
            rule: SharedString::from("Unlocks 10 blocks after confirmation"),
            countdown: SharedString::from("in 5 blocks"),
        },
        rl_gui::FutureRow {
            amount: SharedString::from("0.25 RTM"),
            rule: SharedString::from("Unlocks 2 h after confirmation"),
            countdown: SharedString::from("waiting for confirmation"),
        },
    ])));
    g.set_outgoing(ModelRc::new(VecModel::from(vec![rl_gui::FutureRow {
        amount: SharedString::from("4 RTM"),
        rule: SharedString::from(
            "Unlocks 10 blocks or 2 h after confirmation (whichever comes first)",
        ),
        countdown: SharedString::from("Spendable"),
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
