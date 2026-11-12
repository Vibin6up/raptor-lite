//! Asset detail screen (`asset-detail` in the P5-T2 registry).
//!
//! Renders the real asset detail screen through the app shell: a fresh
//! `App`, the theme applied, the router global forced to
//! `Screen::AssetDetail` (13 — src/vm/router.rs) with the `AssetDetail`
//! global populated (a verified unique asset — the count, the unit line
//! "PFP · 101 NFTs", the decimals and the `#0–#99, #150` ranges, Send
//! enabled, the IPFS preview in its consent state — the richest preview
//! card — so the shot shows THIS screen in a rich state, not the default
//! route), then the same draw procedure as [`super::render_shell`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, SharedString};
use std::rc::Rc;

/// Populate the `AssetDetail` global with sample data (the VM shape:
/// src/vm/assets.rs's `sync_detail_to_global` writes the same properties for
/// the selected asset).
fn sample_detail(app: &rl_gui::App) {
    let g = app.global::<rl_gui::AssetDetail>();
    g.set_has_asset(true);
    g.set_name(SharedString::from("PFP"));
    g.set_asset_id(SharedString::from("e5f6a7b8".repeat(8)));
    g.set_status(SharedString::from("Verified"));
    g.set_send_enabled(true);
    g.set_amount(SharedString::from("101"));
    g.set_unit(SharedString::from("PFP · 101 NFTs"));
    g.set_decimals(SharedString::from("0"));
    g.set_ranges(SharedString::from("#0–#99, #150"));
    // The IPFS preview (P5-A4-2): the consent panel — its in-screen card
    // (title + word-wrapped gateway body + the two buttons) is the
    // richest preview state, the one to check for clipping at 480x360.
    g.set_preview_state(SharedString::from("consent"));
    g.set_preview_gateway(SharedString::from("ipfs.gateway.example"));
}

/// Render the asset detail screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::AssetDetail (13).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::AssetDetail.discriminant());
    sample_detail(&app);
    app.show()?;
    window.set_size(slint::PhysicalSize::new(width, height));
    app.window().request_redraw();
    // Several layout passes: after a size change the Text re-measures on a
    // LATER pass (the asset id's char-wrap needs the width to land before
    // it wraps — one pass draws the pre-wrap frame; the headless test
    // id_line_wraps_at_the_minimum_window flushes the same way).
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
    let mut buf = vec![PremultipliedRgbaColor::default(); (width * height) as usize];
    let drew = window.draw_if_needed(|r| {
        let _ = r.render(&mut buf, width as usize);
    });
    if !drew {
        return Err("the software window did not repaint after a forced redraw".into());
    }
    Ok(buf)
}
