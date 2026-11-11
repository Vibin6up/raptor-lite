//! Address book screen (`address-book` in the P5-T2 registry).
//!
//! Renders the real address-book screen through the app shell: a fresh
//! `App`, the theme applied, the router global forced to
//! `Screen::AddressBook` (15 — src/vm/router.rs) with the `AddressBook`
//! global populated (two sample contacts — the VM shape: `BookEntry` rows
//! in book order, form closed, not busy — `src/vm/address_book.rs`'s
//! `sync_to_global` writes the same properties from a `Core::address_book`
//! result), then the same draw procedure as [`super::render_shell`]. The
//! registry (`mod.rs`) and the tool (`ui_shots.rs`) stay stable; the screen
//! card edits only this file.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `AddressBook` global with two sample contacts (the VM
/// shape — `sync_to_global` writes exactly these properties from the book
/// rows; the addresses are mainnet bech32, the frozen HRP `rtm`, ADR-0004).
fn sample_book(app: &rl_gui::App) {
    let items: Vec<rl_gui::BookEntry> = [("Alice", 1u8), ("Bob", 2u8)]
        .into_iter()
        .enumerate()
        .map(|(i, (label, program))| {
            let addr = rl_core::Address::Bech32 {
                hrp: "rtm".to_string(),
                program: vec![program; 20],
            };
            rl_gui::BookEntry {
                index: i as i32,
                label: SharedString::from(label),
                address: SharedString::from(addr.display(&rl_core::Params::MAINNET)),
            }
        })
        .collect();
    let g = app.global::<rl_gui::AddressBook>();
    g.set_rows(ModelRc::new(VecModel::from(items)));
    g.set_form_open(false);
    g.set_busy(false);
}

/// Render the address-book screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route 15 = Screen::AddressBook.
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::AddressBook.discriminant());
    sample_book(&app);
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
