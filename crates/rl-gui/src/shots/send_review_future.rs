//! Send review future screen (`send-review-future` in the P5-T2 registry).
//!
//! Renders the review sheet in its FUTURE state through the app shell: a
//! fresh `App`, the theme applied, the router global forced to
//! `Screen::SendReviewFuture` (11 — src/vm/router.rs), the `SendReview`
//! global populated with a drafted future send (special fee present, the
//! lock line, the warning, the "Make this a Future" expander open with the
//! drafted durations prefilled — presentation-only, node-less), then the
//! same draw procedure as the send shot. The registry (`mod.rs`) and the
//! tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::ModelRc;
use slint::VecModel;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send review future screen at `(width, height)` in `dark`
/// mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 11 = Screen::SendReviewFuture.
    app.global::<rl_gui::Router>().set_route(11);
    // A completed FUTURE draft: one locked output, miner + special fees,
    // the lock line, the Core warning, and the expander open with the
    // drafted durations prefilled. Confirm stays disabled: no password
    // (the secret never belongs in a shot).
    let g = app.global::<rl_gui::SendReview>();
    g.set_sheet_open(true);
    g.set_has_future(true);
    let rows = vec![rl_gui::OutputRow {
        address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe".into(),
        amount: "2".into(),
        unit: "RTM".into(),
        kind: "recipient".into(),
        kind_label: "".into(),
    }];
    g.set_output_rows(ModelRc::new(VecModel::from(rows)));
    g.set_miner_fee("0.0002".into());
    g.set_special_fee("0.0003".into());
    g.set_total("2.0005".into());
    g.set_warnings(ModelRc::new(VecModel::from(vec![
        "Future output: locked until 100 blocks after the transaction confirms.".into(),
    ])));
    g.set_lock_line(
        "Locked until 100 blocks after the transaction confirms (about Nov 15, 2023 if confirmed now). Can't be spent before."
            .into(),
    );
    g.set_future_open(true);
    g.set_blocks_text("100".into());
    g.set_days_text("".into());
    g.set_hours_text("".into());
    g.set_minutes_text("".into());
    g.set_future_ready(true);
    g.set_building(false);
    g.set_future_error("".into());
    g.set_confirm_enabled(false);
    g.set_password("".into());
    g.set_txid("".into());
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
