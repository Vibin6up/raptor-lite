//! Asset review sheet (P5-V-F3 N6: `asset-review-sheet` +
//! `asset-review-sheet-unique` in the P5-T2 registry).
//!
//! Renders the SHARED review sheet (route 10 — the same sheet + confirm path
//! as the send flow, `ui/screens/send-review.slint`) with an ASSET draft —
//! one fixture per asset kind: a FUNGIBLE amount in the asset's decimals
//! with the asset's name as unit, and a UNIQUE run named after its asset —
//! `PFP #5–#9 (5 NFTs)` (031 item 1: the row names the asset, not a bare
//! `#5–#9 NFT`). The row strings mirror what `src/vm/send.rs`'s
//! `format_asset_amount` pushes after a successful `Core::draft_asset_send`
//! (`decimal_amount` + name for fungible; `{name} #start–#end (N NFTs)` with
//! the unit left empty for a named unique run) —
//! presentation-only, node-less, like [`super::send_review::render`]: the
//! `SendReview` global is populated directly, `is_asset` on (the title reads
//! "Review asset send", the future expander hides), Confirm disabled (no
//! password — the secret never belongs in a shot).

use slint::ComponentHandle;
use slint::ModelRc;
use slint::VecModel;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// One review row (the `SendReview` global's `OutputRow` shape).
struct Row {
    address: &'static str,
    amount: &'static str,
    unit: &'static str,
}

/// Populate the `SendReview` global with the ASSET fixture (one output row,
/// the miner + special (asset) fee and their RTM total — the fee lines the
/// sheet always shows under the rows).
fn sample_asset_sheet(app: &rl_gui::App, row: Row) {
    let g = app.global::<rl_gui::SendReview>();
    g.set_sheet_open(true);
    g.set_has_future(false);
    // An ASSET send: the title changes and the future expander hides
    // (an asset spend can't be a future — src/vm/send.rs).
    g.set_is_asset(true);
    g.set_output_rows(ModelRc::new(VecModel::from(vec![rl_gui::OutputRow {
        address: row.address.into(),
        amount: row.amount.into(),
        unit: row.unit.into(),
        kind: "recipient".into(),
        kind_label: "".into(),
    }])));
    g.set_miner_fee("0.0002".into());
    g.set_special_fee("0.001".into());
    g.set_total("0.0012".into());
    g.set_warnings(ModelRc::new(VecModel::from(
        Vec::<slint::SharedString>::new(),
    )));
    g.set_lock_line("".into());
    g.set_future_open(false);
    g.set_confirm_enabled(false);
    g.set_password("".into());
    g.set_txid("".into());
}

/// The draw procedure shared by both fixtures (the same one
/// [`super::render_shell`] uses).
fn draw(
    app: &rl_gui::App,
    window: &Rc<MinimalSoftwareWindow>,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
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

/// Render the asset review sheet with a FUNGIBLE draft (`50.25` of `GAMMA`
/// at 2 decimals) at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::SendReview (10).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::SendReview.discriminant());
    sample_asset_sheet(
        &app,
        Row {
            address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe",
            amount: "50.25",
            unit: "GAMMA",
        },
    );
    draw(&app, window, width, height)
}

/// Render the asset review sheet with a UNIQUE draft (the named run
/// `PFP #5–#9 (5 NFTs)`, unit empty — 031 item 1: the row names the asset)
/// at `(width, height)` in `dark` mode.
pub fn render_unique(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::SendReview.discriminant());
    sample_asset_sheet(
        &app,
        Row {
            address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe",
            amount: "PFP #5–#9 (5 NFTs)",
            unit: "",
        },
    );
    draw(&app, window, width, height)
}
