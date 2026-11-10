//! Transaction detail screen (`tx-detail` in the P5-T2 registry).
//!
//! Renders the real tx detail screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::TxDetail` with the
//! `TxDetail` global populated (a confirmed row at height 100 and tip 102 —
//! the "3 of 6" line — fees, a label, mixed inputs/outputs and the explorer
//! link ON, so the shot shows THIS screen in a rich state, not the default
//! route), then the same draw procedure as [`super::home::render`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `TxDetail` global with sample data (the VM shape:
/// src/vm/tx_detail.rs's `sync_to_global` writes the same properties from the
/// `Core::tx_detail` result + the latest tip + gui.toml's `explorer_links`).
fn sample_tx_detail(app: &rl_gui::App) {
    let g = app.global::<rl_gui::TxDetail>();
    g.set_loading(false);
    g.set_found(true);
    g.set_txid(SharedString::from(
        "00000000000000000000000000000000000000000000000000000000000000ab",
    ));
    // Confirmed at height 100 with the tip at 102 → "3 of 6" toward Final.
    g.set_badge_status(rl_gui::BadgeStatus::Confirmed);
    g.set_progress(SharedString::from("3 of 6"));
    g.set_amount(SharedString::from("+0.5 RTM"));
    g.set_time(SharedString::from("Jan 12, 2026, 14:30"));
    g.set_miner_fee(SharedString::from("0.0001 RTM"));
    g.set_special_fee(SharedString::from("2 RTM"));
    g.set_label(SharedString::from("alice"));
    g.set_inputs(ModelRc::new(VecModel::from(vec![
        rl_gui::ScriptRow {
            address: SharedString::from("RA6xz2Sy5tasZHwvGd6GFhpjiTj9384hGX"),
            value: SharedString::from("1 RTM"),
            ours: true,
            asset: SharedString::new(),
        },
        rl_gui::ScriptRow {
            address: SharedString::from("R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ"),
            value: SharedString::from("2.5 RTM"),
            ours: false,
            asset: SharedString::from("1234abcd… #5"),
        },
    ])));
    // The third output has no decoded address: an OP_RETURN (data) script,
    // formatted THROUGH the VM's `script_row` so the shot shows the real
    // label — "Data (OP_RETURN)", not a bare "—" (P5-B1-F2 finding 4).
    let data_view = rl_core::api::ScriptView {
        script: vec![0x6a, 0x04, 0x74, 0x78],
        address: None,
        value_sats: None,
        is_ours: false,
        asset: None,
    };
    let data_row = rl_gui::vm::tx_detail::script_row(&data_view, rl_core::Chain::Mainnet);
    g.set_outputs(ModelRc::new(VecModel::from(vec![
        rl_gui::ScriptRow {
            address: SharedString::from("R7KqLm3VxTzAbCdEfGh1j2kLmNoPqRsTuV"),
            value: SharedString::from("0.5 RTM"),
            ours: false,
            asset: SharedString::new(),
        },
        rl_gui::ScriptRow {
            address: SharedString::from("RA6xz2Sy5tasZHwvGd6GFhpjiTj9384hGX"),
            value: SharedString::from("0.0001 RTM"),
            ours: true,
            asset: SharedString::new(),
        },
        rl_gui::ScriptRow {
            address: SharedString::from(data_row.address),
            value: SharedString::from(data_row.value),
            ours: false,
            asset: SharedString::new(),
        },
    ])));
    // The setting is ON for the shot: the explorer link shows.
    g.set_explorer_url(SharedString::from(
        "https://explorer.raptoreum.com/tx/00000000000000000000000000000000000000000000000000000000000000ab",
    ));
}

/// Render the tx detail screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::TxDetail.
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::TxDetail.discriminant());
    sample_tx_detail(&app);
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
