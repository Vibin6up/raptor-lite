//! Home screen (`home` in the P5-T2 registry) — through the bootstrap (P6-W6a, Fable
//! 030).
//!
//! `ShotCtx::stage_home` finishes the services screen (Done → the local settings save →
//! Home, unlocked) and the shot is the freshly unlocked wallet.
//!
//! What the scripted world shows: a zero balance, no recent rows (no history without a
//! peer) and the peer count the flush reports — 0 of 8 slots (the one dead `connect`
//! entry never connects). One network's (mainnet) state, one wallet's addresses.
//!
//! The fiat line is environment-dependent and the scene settles it first: the
//! `fiat_price` toggle defaults ON and Core fetches a LIVE price over HTTPS, so on a
//! machine with internet the line renders "≈ $0.00" (price × zero balance) while offline
//! machines keep it hidden. Both are what the product shows; the wait makes all four
//! variants render the same line.
//!
//! Visible differences vs main's PNG: main seeded 12.5 RTM in three balances, a fiat
//! line and three activity rows; the offline product shows the honest empty home it
//! opens to.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the home screen (freshly unlocked, empty) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    // Let the price fetch settle (offline this times out and the line stays hidden).
    let _ = ctx.pump("fiat settle", 15, |v| v.home().fiat().is_some());
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
