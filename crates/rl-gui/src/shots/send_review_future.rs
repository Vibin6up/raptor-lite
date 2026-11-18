//! Send review — future variant (`send-review-future` in the P5-T2 registry) —
//! the live regtest world (P6-W6a-F1).
//!
//! The future fields come from a real future draft: the open plain sheet (the
//! previous scene) → the future expander → the lock value (144 blocks) → build
//! → the sheet shows the future state (the lock line, the special fee, the
//! `about <date>` wording) instead of the plain confirm row.
//!
//! Idempotent per scene re-render: `rt_future_build` is a no-op when the sheet
//! already holds a future draft.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the future send review sheet (regtest) at `(width, height)` in `dark` mode.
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
        let faucet = ctx.rt_faucet_address()?;
        ctx.rt_plain_send(&faucet, 0.5)?;
    }
    ctx.rt_future_build(144)?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
