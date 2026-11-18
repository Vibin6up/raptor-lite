//! Home screen (`home` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1; P6-W6a-F2).
//!
//! This scene runs the real product on `Chain::Regtest` against the regtest harness:
//! the world's full lifecycle (the Core reaches its steady state before the wallet is
//! created, onboarding create through services with the fiat price toggle OFF — so no
//! shot settles a live price — Done, a second bootstrap, unlock), then the harness
//! funds the wallet's receive address through the product's own receive screen. After
//! funding, the scene goes back to Home through the product's own route (the rail's
//! Home item — the `Nav` item-selected callback the rail uses) and waits until the
//! balance shows the funded amount, so the shot shows the funded Home — the confirmed
//! RTM balance, the sync pill at steady state, and no fiat line (the price source is
//! off through the product's own setting, persisted by onboarding Done) — not the
//! Receive screen the funding flow navigated to. The funded balance can surface
//! before the rescan it triggers has settled, so after it shows the scene waits
//! for the sync pill's steady state before drawing (P6-W6a-F3 — a fixed tick
//! count after the balance could still catch the pill mid-rescan, `Syncing
//! 100 %`). The live pump re-emits that steady value only on a new tip, so if
//! the pill is not steady yet the scene mines one EMPTY block through the
//! harness first (the tip advances; the product reports steady) — a re-render
//! on an already-steady world pays nothing.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.
//!
//! No view-model seeding anywhere: every value on screen is what the product reaches
//! through its own callbacks and routes.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The amount the harness funds the receive address with (RTM).
const FUNDED_RTM: f64 = 5.0;
/// The same amount in sats — what the Home balance must show before the draw.
const FUNDED_SATS: u64 = 500_000_000;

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
    ctx.rt_fund(FUNDED_RTM)?;
    // Back to Home through the product's own route (the rail's Home item), then
    // wait until the funded balance shows on Home — the shot is the funded Home,
    // not the Receive screen the funding flow ended on.
    ctx.rail(Screen::Home)?;
    ctx.pump("home funded", 60, |v| {
        v.route() == Screen::Home && v.home().balances().confirmed_sats >= FUNDED_SATS
    })?;
    // The sync pill re-emits its steady value only on a new tip: on a quiet
    // chain the funded rescan leaves it at "Syncing 100 %" until one comes,
    // so if it is not steady yet, mine one empty block through the harness
    // (the tip advances, the product reports steady) and wait for the steady
    // state before drawing (P6-W6a-F3 — a fixed tick count after the balance
    // could still draw into the "Syncing 100 %" window).
    if !ctx.steady_now() {
        ctx.rt_mine_empty()?;
    }
    ctx.wait_steady("home funded steady")?;
    ctx.draw(window, dark, width, height)
}
