//! Tx detail screen (`tx-detail` in the P5-T2 registry) — through the bootstrap
//! (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, then the detail is opened for an unknown txid (a 64-char zero
//! display-order id) — a fresh offline wallet has no history rows to tap, so the shot
//! drives the same route a row tap would push (`open_tx_detail`), in the product's
//! not-found state (the Core's local lookup finds no such tx).
//!
//! Visible difference vs main's PNG: main seeded a full confirmed tx (the "3 of 6"
//! line, fees, a label, mixed inputs/outputs and the explorer link); the offline
//! product shows the not-found state.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the tx detail screen (not-found state) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    {
        let vm = ctx.vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .open_tx_detail("0".repeat(64));
    }
    ctx.pump("tx detail route", 15, |v| v.route() == Screen::TxDetail)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
