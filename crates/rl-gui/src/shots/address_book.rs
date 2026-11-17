//! Address book screen (`address-book` in the P5-T2 registry).
//!
//! Renders the real address-book screen through the app shell: a fresh
//! `App`, the theme applied, the router global forced to
//! `Screen::AddressBook` (15 — src/vm/router.rs) with the `AddressBook`
//! global populated (three sample contacts — the VM shape: `BookEntry`
//! rows in book order, the form CLOSED so the rows render —
//! `src/vm/address_book.rs`'s `sync_to_global` writes the same
//! properties from a `Core::address_book` result), then the same draw
//! procedure as [`super::render_shell`]. The registry (`mod.rs`) and the
//! tool (`ui_shots.rs`) stay stable; the screen card edits only this
//! file.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Populate the `AddressBook` global with three sample contacts (the VM
/// shape — `sync_to_global` writes exactly these properties from the book
/// rows; the addresses are node-captured mainnet vectors, base58 only —
/// ADR-0004). The list renders with the form CLOSED (P6-BOOK-2): one of
/// the names is the 64-character maximum Core's rule allows ("Names are
/// at most 64 characters") so the shot shows how a longest-valid name
/// reads in the rows.
fn sample_book(app: &rl_gui::App) -> Result<(), super::ShotError> {
    // The P2PKH, P2SH and tx-detail entries of
    // test-vectors/addresses/mainnet.json (node-captured, base58 only —
    // ADR-0004).
    let alice = rl_core::Address::parse(
        "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
        &rl_core::Params::MAINNET,
    )?;
    let bob = rl_core::Address::parse(
        "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx",
        &rl_core::Params::MAINNET,
    )?;
    let carol = rl_core::Address::parse(
        "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ",
        &rl_core::Params::MAINNET,
    )?;
    // The longest name Core's rule will keep (exactly 64 visible
    // characters — the shot is for looking at it).
    let long_name = "The longest name the book keeps is exactly sixty four characters";
    let items: Vec<rl_gui::BookEntry> = [(alice, "Alice"), (bob, "Bob"), (carol, long_name)]
        .into_iter()
        .enumerate()
        .map(|(i, (addr, label))| rl_gui::BookEntry {
            index: i as i32,
            label: SharedString::from(label),
            address: SharedString::from(addr.display(&rl_core::Params::MAINNET)),
        })
        .collect();
    let g = app.global::<rl_gui::AddressBook>();
    g.set_rows(ModelRc::new(VecModel::from(items)));
    // The form is closed so the rows render (the screen shows either the
    // form or the list — the form styling is no longer this shot's focus).
    g.set_form_open(false);
    g.set_form_heading("".into());
    g.set_busy(false);
    Ok(())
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
    sample_book(&app)?;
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
