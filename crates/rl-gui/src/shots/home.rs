//! Home screen (`home` in the P5-T2 registry) — the live regtest world (P6-W6a-F1).
//!
//! This scene runs the real product on `Chain::Regtest` against the regtest harness:
//! the world's full lifecycle (the Core reaches its steady state before the wallet is
//! created, onboarding create through services with the fiat price toggle OFF — so no
//! shot settles a live price — Done, a second bootstrap, unlock), then the harness
//! funds the wallet's receive address through the product's own receive screen and the
//! balance settles to the funded amount. The shot shows the funded home: the
//! confirmed RTM balance, the sync pill at steady state, and no fiat line (the price
//! source is off through the product's own setting, persisted by onboarding Done).
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.
//!
//! No view-model seeding anywhere: every value on screen is what the product reaches
//! through its own callbacks and routes.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the funded home (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // Fund through the product's own receive screen (rt_fund is idempotent: a
    // re-render of this scene (theme/size) does not fund again — it checks the
    // settled balance first).
    let addr = ctx.rt_receive_address()?;
    println!("home: regtest receive address {addr}");
    ctx.rt_fund(5.0)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
