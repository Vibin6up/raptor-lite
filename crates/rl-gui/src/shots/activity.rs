//! Activity screen (`activity` in the P5-T2 registry).
//!
//! Renders the real activity screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Activity` with the
//! `Activity` global populated (a mix of statuses — incl. the "Confirmed 3"
//! badge — a future row with its countdown, an asset row, the first-sight
//! note — Claude 11-10: the shot must show THIS screen, not the default
//! route), then the same draw procedure as [`super::home::render`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// A 64-char display-order txid for the fixtures (the tap callback feeds it
/// to `open_tx_detail`, which parses it back).
fn txd(n: u32) -> SharedString {
    SharedString::from(format!("{n:064x}"))
}

/// Populate the `Activity` global with sample data (the VM shape: the rows
/// model — src/vm/activity.rs's `sync_to_global` writes the same properties
/// from live history + aux results).
fn sample_activity(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Activity>();
    g.set_selected_filter(0);
    g.set_note(SharedString::from(
        "Instant — locked by InstantSend: nearly immediate; only a large-scale attack could reverse it.",
    ));
    g.set_rows(ModelRc::new(VecModel::from(vec![
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Confirmed,
            // The confirmation count (Claude 11-10): the badge reads "Confirmed 3".
            badge_label: SharedString::from("3"),
            title: SharedString::from("alice"),
            subtitle: SharedString::from("2 min ago"),
            countdown: SharedString::new(),
            trailing: SharedString::from("+1.5 RTM"),
            txid: txd(1),
        },
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Final,
            badge_label: SharedString::new(),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("3 h ago"),
            countdown: SharedString::new(),
            trailing: SharedString::from("-0.4 RTM"),
            txid: txd(2),
        },
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Instant,
            badge_label: SharedString::new(),
            title: SharedString::from("bob"),
            subtitle: SharedString::from("just now"),
            countdown: SharedString::new(),
            trailing: SharedString::from("+0.25 RTM"),
            txid: txd(3),
        },
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Pending,
            badge_label: SharedString::new(),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("12 s ago"),
            countdown: SharedString::new(),
            trailing: SharedString::from("+0.25 RTM"),
            txid: txd(4),
        },
        // A future row: the unlock countdown (PLAN §6.7).
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Confirmed,
            badge_label: SharedString::from("18"),
            title: SharedString::from("Raptoreum"),
            subtitle: SharedString::from("1 d ago"),
            countdown: SharedString::from("in 6 blocks"),
            trailing: SharedString::from("-2 RTM"),
            txid: txd(5),
        },
        // An asset row (the assets view shows the asset name).
        rl_gui::ActivityItem {
            badge_status: rl_gui::BadgeStatus::Final,
            badge_label: SharedString::new(),
            title: SharedString::from("RTM-COIN"),
            subtitle: SharedString::from("2 d ago"),
            countdown: SharedString::new(),
            trailing: SharedString::from("-1 RTM"),
            txid: txd(6),
        },
    ])));
}

/// Render `Activity` at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Activity.
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Activity.discriminant());
    sample_activity(&app);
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
