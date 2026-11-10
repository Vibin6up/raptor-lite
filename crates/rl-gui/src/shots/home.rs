//! Home screen (`home` in the P5-T2 registry).
//!
//! Renders the real home screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Home` (5 —
//! src/vm/router.rs) with the `Home` global populated (sample balances, a
//! synced pill, three activity rows — Claude 11-10: the shot must show THIS
//! screen, not the default route), then the same draw procedure as
//! [`super::lock::render`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `Home` global with sample data (the VM shape: formatted
/// strings + the rows model — src/vm/home.rs's `sync_to_global` writes the
/// same properties from a live snapshot).
fn sample_home(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Home>();
    g.set_available_text(SharedString::from("12.5 RTM"));
    g.set_fiat_text(SharedString::from("≈ $12.00"));
    g.set_fiat_visible(true);
    g.set_pending_text(SharedString::from("0.5 RTM"));
    g.set_locked_text(SharedString::from("2 RTM"));
    g.set_sync_text(SharedString::from("Synced · #1,458,817"));
    g.set_syncing(false);
    g.set_rows(ModelRc::new(VecModel::from(vec![
        rl_gui::ActivityRow {
            badge_status: rl_gui::BadgeStatus::Final,
            badge_label: SharedString::new(),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("2 min ago"),
            trailing: SharedString::from("+1.5 RTM"),
        },
        rl_gui::ActivityRow {
            badge_status: rl_gui::BadgeStatus::Confirmed,
            badge_label: SharedString::new(),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("3 h ago"),
            trailing: SharedString::from("-0.4 RTM"),
        },
        rl_gui::ActivityRow {
            badge_status: rl_gui::BadgeStatus::Pending,
            badge_label: SharedString::new(),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("just now"),
            trailing: SharedString::from("+0.25 RTM"),
        },
    ])));
}

/// Render `Home` at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Home (5).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Home.discriminant());
    sample_home(&app);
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
