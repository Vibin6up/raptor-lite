//! Activity screen (`activity` in the P5-T2 registry).
//!
//! Renders the real activity screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Activity` with the
//! `Activity` global populated (a mix of statuses — incl. the "Confirmed 3"
//! badge — a future row with its countdown, an asset row — Claude 11-10: the
//! shot must show THIS screen, not the default route), then the same draw
//! procedure as [`super::home::render`]. P5-V-F6 (F2): the shot no longer sets
//! a first-sight note — the per-status note line is gone; the legend under
//! the title is the first-sight explanation for both Instant and Final.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// A 64-char display-order txid for the fixtures (the tap callback feeds it
/// to `open_tx_detail`, which parses it back).
fn txd(n: u32) -> SharedString {
    SharedString::from(format!("{n:064x}"))
}

/// One sample row for the fixtures (`n` is the display-order txid index).
fn row(
    status: rl_gui::BadgeStatus,
    label: &str,
    title: &str,
    subtitle: &str,
    countdown: &str,
    trailing: &str,
    n: u32,
) -> rl_gui::ActivityItem {
    rl_gui::ActivityItem {
        badge_status: status,
        badge_label: SharedString::from(label),
        title: SharedString::from(title),
        subtitle: SharedString::from(subtitle),
        countdown: SharedString::from(countdown),
        trailing: SharedString::from(trailing),
        txid: txd(n),
    }
}

/// Populate the `Activity` global with sample data (the VM shape: the rows
/// model — src/vm/activity.rs's `sync_to_global` writes the same properties
/// from live history + aux results). Rows are NEWEST FIRST (P5-B1-F2 finding
/// 5: the VM's `visible()` sorts (timestamp desc, txid)), and there are enough
/// of them that 480x360 overflows the list — the dark-mode shot then shows
/// the ScrollView's scrollbar following the palette (decision 3).
fn sample_activity(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Activity>();
    g.set_selected_filter(0);
    g.set_rows(ModelRc::new(VecModel::from(vec![
        // Newest: the "just now" Instant row (the legend explains the badge).
        row(
            rl_gui::BadgeStatus::Instant,
            "",
            "bob",
            "just now",
            "",
            "+0.25 RTM",
            3,
        ),
        row(
            rl_gui::BadgeStatus::Pending,
            "",
            "Raptoreum",
            "12 s ago",
            "",
            "+0.25 RTM",
            4,
        ),
        // The confirmation count (Claude 11-10): the badge reads "Confirmed 3".
        row(
            rl_gui::BadgeStatus::Confirmed,
            "3",
            "alice",
            "2 min ago",
            "",
            "+1.5 RTM",
            1,
        ),
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "Raptoreum",
            "3 h ago",
            "",
            "-0.4 RTM",
            2,
        ),
        // A future row: the unlock countdown (PLAN §6.7) + the widest badge.
        row(
            rl_gui::BadgeStatus::Confirmed,
            "18",
            "Raptoreum",
            "1 d ago",
            "in 6 blocks",
            "-2 RTM",
            5,
        ),
        // An asset row (the assets view shows the asset name).
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "RTM-COIN",
            "2 d ago",
            "",
            "-1 RTM",
            6,
        ),
        // Older rows: enough to overflow a 480x360 list (the scrollbar).
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "carol",
            "3 d ago",
            "",
            "+0.75 RTM",
            7,
        ),
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "Raptoreum",
            "4 d ago",
            "",
            "-0.1 RTM",
            8,
        ),
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "RTM-COIN",
            "5 d ago",
            "",
            "+0.2 RTM",
            9,
        ),
        row(
            rl_gui::BadgeStatus::Final,
            "",
            "dave",
            "6 d ago",
            "",
            "-0.3 RTM",
            10,
        ),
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
