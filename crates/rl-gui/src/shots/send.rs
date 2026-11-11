//! Send screen (`send` in the P5-T2 registry).
//!
//! Renders the real send form through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Send` (9 —
//! src/vm/router.rs), the `SendForm` global pre-filled so the PNG shows a
//! filled form (the production values arrive through the VM — the balance
//! and price from `Core`, the rest typed by the user; this shot is
//! presentation-only, node-less), then the same draw procedure as the lock
//! shot. The registry (`mod.rs`) and the tool (`ui_shots.rs`) stay stable.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the send screen at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): `route` 9 = Screen::Send.
    app.global::<rl_gui::Router>().set_route(9);
    // A filled form: a valid mainnet address (the key-hash-0x07×20 test
    // constant), an RTM amount, the economy preset and a label — plus the
    // balance line and the fiat toggle enabled (a price exists).
    let form = app.global::<rl_gui::SendForm>();
    form.set_address_value("R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu".into());
    form.set_amount_value("1.5".into());
    form.set_label_value("rent".into());
    form.set_preset_index(0);
    form.set_rate_text("1 sat/vB".into());
    form.set_spendable_text("12.5".into());
    form.set_fiat_available(true);
    form.set_next_enabled(true);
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
