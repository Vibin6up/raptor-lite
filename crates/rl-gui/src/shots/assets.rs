//! Assets screen (`assets` in the P5-T2 registry).
//!
//! Renders the real assets screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Assets` (12 —
//! src/vm/router.rs) with the `Assets` global populated (a verified fungible
//! row in its decimals, a verified unique row with its `#0–#99, #150` ranges,
//! and an unverified row with its "sending disabled" badge — so the shot
//! shows THIS screen in a rich state, not the default route), then the same
//! draw procedure as [`super::render_shell`].

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `Assets` global with sample data (the VM shape:
/// src/vm/assets.rs's `sync_to_global` writes the same properties from the
/// `Core::assets` result + each asset's metadata source).
fn sample_assets(app: &rl_gui::App) {
    let g = app.global::<rl_gui::Assets>();
    g.set_rows(ModelRc::new(VecModel::from(vec![
        rl_gui::AssetRow {
            asset_id: "a1b2c3d4".repeat(8).into(),
            name: SharedString::from("GAMMA"),
            amount: SharedString::from("12.5"),
            ranges: SharedString::from(""),
            unverified: false,
        },
        rl_gui::AssetRow {
            asset_id: "e5f6a7b8".repeat(8).into(),
            name: SharedString::from("PFP"),
            amount: SharedString::from("101"),
            ranges: SharedString::from("#0–#99, #150"),
            unverified: false,
        },
        rl_gui::AssetRow {
            asset_id: "0f0e0d0c".repeat(8).into(),
            name: SharedString::from("0f0e0d0c…"),
            amount: SharedString::from("12,000,000"),
            ranges: SharedString::from(""),
            unverified: true,
        },
    ])));
    g.set_note(SharedString::from(
        "An asset is a token on Raptoreum: a fungible amount, or a set of \
unique IDs (NFTs), tracked per asset.",
    ));
}

/// Render the assets screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Assets (12).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Assets.discriminant());
    sample_assets(&app);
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
