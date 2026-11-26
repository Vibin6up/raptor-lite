//! Home with no price available (`home-price-unavailable` in the P5-T2
//! registry) — P6-X39: the fiat line's place holds `≈ —` (its hover tip says
//! the price is not available and another try comes in a few minutes), so the
//! card does not jump while the price server is unreachable or refusing.
//!
//! Runs after `home` (registry order) on the same funded regtest world. The
//! world's price lookups are off (onboarding, so no shot settles a live price);
//! the scene swaps the VM's price lookup for a stand-in server that answers
//! "on, no price" — what a refused or unreachable lookup answers — and the
//! product's own schedule asks it on the next pump. Nothing about the screen
//! is seeded: Home reaches `≈ —` through the same path a failed lookup takes.
//! After the draw the real lookup is put back and asked again (lookups off: no
//! request, the line hides), so later scenes see the default state.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use std::rc::Rc;
use std::sync::Arc;

use rl_gui::vm::home::FiatLine;
use rl_gui::vm::price::{PriceReply, core_price_source};
use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};

/// Render Home with the `≈ —` placeholder (regtest) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rail(Screen::Home)?;
    ctx.swap_price_source(Arc::new(|_, _| PriceReply::unavailable()))?;
    ctx.pump("home: no price", 30, |v| {
        v.route() == Screen::Home && *v.home().fiat_line() == FiatLine::Unavailable
    })?;
    if !ctx.steady_now() {
        ctx.rt_mine_empty()?;
    }
    ctx.wait_steady("home no price steady")?;
    let pixels = ctx.draw(window, dark, width, height)?;
    // The real lookup back (lookups are off in this world: no request).
    ctx.swap_price_source(core_price_source())?;
    ctx.pump("home: lookups off again", 30, |v| {
        *v.home().fiat_line() == FiatLine::Off
    })?;
    Ok(pixels)
}
