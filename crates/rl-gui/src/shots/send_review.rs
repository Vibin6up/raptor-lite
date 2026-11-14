//! Send review screen (`send-review` in the P5-T2 registry).
//!
//! Renders the real review sheet through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::SendReview` (10 —
//! src/vm/router.rs), the `SendReview` global populated with a completed
//! plain draft (presentation-only, node-less — the production values are
//! pushed by `vm::send::sync_review` after a successful draft), then the
//! same draw procedure as the send shot. The registry (`mod.rs`) and the
//! tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::ModelRc;
use slint::VecModel;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send review screen (plain draft) at `(width, height)` in
/// `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 10 = Screen::SendReview.
    app.global::<rl_gui::Router>().set_route(10);
    // A completed PLAIN draft: the payment + the CHANGE output (labelled,
    // muted — it stays in the wallet), the miner fee, and the total LEAVING
    // the wallet (P5-FX-008: payment + fee, the change excluded) — exactly
    // what `sync_review` would push after a successful `Core::draft_send`.
    // Confirm stays disabled: no password (the secret never belongs in a
    // shot).
    let g = app.global::<rl_gui::SendReview>();
    g.set_sheet_open(true);
    g.set_has_future(false);
    let rows = vec![
        rl_gui::OutputRow {
            address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe".into(),
            amount: "2".into(),
            unit: "RTM".into(),
            kind: "recipient".into(),
            kind_label: "".into(),
        },
        rl_gui::OutputRow {
            address: "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu".into(),
            amount: "0.5".into(),
            unit: "RTM".into(),
            kind: "change".into(),
            kind_label: "Change — back to your wallet".into(),
        },
    ];
    g.set_output_rows(ModelRc::new(VecModel::from(rows)));
    g.set_miner_fee("0.0002".into());
    g.set_special_fee("".into());
    g.set_total("2.0002".into());
    g.set_warnings(ModelRc::new(VecModel::from(
        Vec::<slint::SharedString>::new(),
    )));
    g.set_lock_line("".into());
    g.set_future_open(false);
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
