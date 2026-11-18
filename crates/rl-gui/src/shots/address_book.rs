//! Address book screen (`address-book` in the P5-T2 registry) — the live
//! regtest world (P6-W6a-F1).
//!
//! The entries go in through the product's own add-contact flow (Add → the form
//! name + address → Save): three contacts — a real regtest faucet (the one the
//! sends used), a watcher address, and a long 64-char contact name (the
//! product's name limit) that exercises the row's clipping. The book's final
//! set is those three PLUS the auto-saved "shots" recipient the activity scene's
//! send writes to the book mid-run: the waits key off the four LABELS (never a
//! count — P6-W6b-F1), so every variant draws the same four rows in address
//! order.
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
    // P6-W6b-F1: wait on LABELS, not counts. The activity scene's send auto-saves
    // its "shots" recipient to the book shortly after that scene's own first draw
    // lands, and it inflates a COUNT — in one run the foreign row landed between
    // variant 1's draw and variant 2's, so variant 1 drew 3 rows while the rest
    // drew 4. The deadline loop below ends only when EVERY expected label is in
    // the rows; the count-based settle after it just lets the book rest.
    let long_name = super::long_contact_name();
    let expected = ["shots", "shots-faucet", "watcher-a", long_name.as_str()];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        let missing: Vec<&str> = expected
            .iter()
            .copied()
            .filter(|label| !super::book_has_label(&b, label))
            .collect();
        if missing.is_empty() || std::time::Instant::now() > deadline {
            if !missing.is_empty() {
                println!(
                    "address-book: note — missing labels after 90s: {missing:?}; drawing the current book"
                );
            }
            break;
        }
        ctx.pump_ticks(1);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut last = b.get_rows().row_count();
    let mut stable = 1u32;
    while stable < 5 {
        ctx.pump_ticks(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let n = b.get_rows().row_count();
        if n == last {
            stable += 1;
        } else {
            last = n;
            stable = 1;
        }
    }
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
