//! Receive screen (`receive` in the P5-T2 registry).
//!
//! Renders the real receive screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Receive` with the
//! `Receive` global populated (a sample address and its QR symbol, in the VM
//! shape — `src/vm/receive.rs`'s `sync_to_global` writes the same properties
//! from a `Core::receive_address` result), then the same draw procedure as
//! the other screen shots. The registry (`mod.rs`) and the tool
//! (`ui_shots.rs`) stay stable; the screen card edits only this file.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, SharedString};
use std::rc::Rc;

/// Populate the `Receive` global with a sample address and its QR symbol
/// (the VM shape: the display string + a `SharedPixelBuffer` encoded off the
/// UI thread by `src/qr.rs`).
fn sample_receive(app: &rl_gui::App) -> Result<(), super::ShotError> {
    // A mainnet bech32 address (the frozen HRP placeholder `rtm` — ADR-0004;
    // No-SegWit keeps it dormant on Core, but it is the frozen display form
    // and a valid QR payload for the shot).
    let addr = rl_core::Address::Bech32 {
        hrp: "rtm".to_string(),
        program: [0u8; 20].to_vec(),
    };
    let text = addr.display(&rl_core::Params::MAINNET);
    let qr = rl_gui::qr::qr_to_pixels(&text)?;
    let g = app.global::<rl_gui::Receive>();
    g.set_address_text(SharedString::from(text));
    g.set_qr(slint::Image::from_rgba8(qr));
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
