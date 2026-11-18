//! Address book screen (`address-book` in the P5-T2 registry) — the live
//! regtest world (P6-W6a-F1).
//!
//! The entries go in through the product's own add-contact flow (Add → the form
//! name + address → Save): three contacts — a real regtest faucet (the one the
//! sends used), a watcher address, and a long 64-char contact name (the
//! product's name limit) that exercises the row's clipping. The book shows all
//! three rows in address order.
//!
//! The route goes to AddressBook FIRST: the book's rows and form mirrors are
//! written to the `AddressBook` global only while that screen is shown (the
//! `sync_address_book` route gate in the VM), so the add-contact form opens
//! only after the rail has navigated there (P6-W6a-F3 — the old order asked the
//! form to open while the route was Home and SCENE-FAILED).
//!
//! Idempotent per scene re-render: the guard skips adding when the rows exist.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the address book (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // AddressBook first: the rows/form globals are synced only while that screen
    // is shown, so the add-contact flow below needs the route there already.
    ctx.rail(Screen::AddressBook)?;
    let faucet = ctx.rt_faucet_address()?;
    ctx.rt_contacts(3, &faucet)?;
    let app = ctx.app()?;
    let b = app.global::<rl_gui::AddressBook>();
    ctx.pump("three contacts", 60, |_| b.get_rows().row_count() >= 3)?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
