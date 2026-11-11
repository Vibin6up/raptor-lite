//! Receive screen (`receive` in the P5-T2 registry).
//!
//! Renders the real receive screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Receive` with the
//! `Receive` global populated in the VM shape — a sample address, its QR
//! symbol, and (P5-B2-1b decision 4) an AMOUNT REQUEST: the QR encodes the
//! `raptoreum:` URI the view-model builds (`src/vm/send::uri` — amount +
//! optional label), so the shot shows the symbol at its URI density while
//! the fields show the request. Then the same draw procedure as the other
//! screen shots. The registry (`mod.rs`) and the tool (`ui_shots.rs`) stay
//! stable; the screen card edits only this file.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, SharedString};
use std::rc::Rc;

/// Populate the `Receive` global with a sample address, its QR symbol and an
/// amount request (the VM shape: `sync_to_global` writes the same properties
/// from a `Core::receive_address` result + the field texts).
fn sample_receive(app: &rl_gui::App) -> Result<(), super::ShotError> {
    // The node-captured mainnet vector address (test-vectors/addresses/
    // mainnet.json — base58 only, ADR-0004; the wallet emits no bech32).
    let addr = rl_core::Address::parse(
        "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
        &rl_core::Params::MAINNET,
    )?;
    let text = addr.display(&rl_core::Params::MAINNET);
    // Decision 4: the shot shows an amount request — the QR encodes the URI
    // the VM builds (a longer payload → a denser symbol at the same fixed
    // size; the quiet zone keeps it scannable in both themes).
    let amount = "2.5";
    let label = "Coffee";
    let uri = rl_gui::vm::send::uri::build(&text, Some(amount), Some(label))?;
    let qr = rl_gui::qr::qr_to_pixels(&uri)?;
    let g = app.global::<rl_gui::Receive>();
    g.set_address_text(SharedString::from(text));
    g.set_qr(slint::Image::from_rgba8(qr));
    // P5-B2-F1 F2: the line under the address says what the QR holds (the
    // same string the view-model's `hint()` writes for this state).
    g.set_hint(SharedString::from("Requests 2.5 RTM for Coffee"));
    g.set_amount_value(SharedString::from(amount));
    g.set_label_value(SharedString::from(label));
    Ok(())
}

/// Render the receive screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Receive.
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Receive.discriminant());
    sample_receive(&app)?;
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
