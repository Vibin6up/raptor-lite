//! Send review sheet (`send-review` in the P5-T2 registry) — the live regtest
//! world (P6-W6a-F1).
//!
//! The sheet opens from a real `Core::draft_send`: the filled send form (the
//! previous scene) → Next → the draft is built against the funded wallet, so the
//! sheet shows its real rows: the output rows, the miner fee, the special fee,
//! the total, and the confirm row with its vault-password field.
//!
//! Idempotent per scene re-render: when the sheet is already open (this scene's
//! own first render opened it) nothing is re-built.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the plain send review sheet (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    let open = {
        let app = ctx.app()?;
        app.global::<rl_gui::SendReview>().get_sheet_open()
    };
    if !open {
        println!("send-review: step faucet");
        let faucet = ctx.rt_faucet_address()?;
        println!("send-review: faucet address {faucet}");
        println!("send-review: step plain-send (Next → draft door → sheet open)");
        ctx.rt_plain_send(&faucet, 0.5)?;
        println!("send-review: step sheet open");
    }
    println!("send-review: step settle+draw");
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
