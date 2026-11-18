//! Futures screen (`futures` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1; P6-W6a-F2).
//!
//! This scene renders the product's genuine empty state: no incoming lock is
//! reachable in this harness (a future self-send through the full flow does not
//! create one here), so it shows "No incoming/outgoing locks" and says so on
//! stdout (`SCENE-EMPTY:`). It starts NO future send — the future draft belongs
//! to `send-review-future` only (P6-W6a-F2). A sheet left open by an earlier
//! scene (the plain review sheet) is closed through the product's own cancel
//! first, so the list — not a sheet overlay — is what the shot shows.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the futures list (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    println!(
        "futures: sheet_open={} before cancel",
        ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open()
    );
    // P6-W6a-F2 attempt 2: flush the product's queued door-result events before
    // mutating sheet state (see send.rs) — the run-9/10/11 wedge froze the main
    // thread inside exactly this cancel after a door-heavy scene.
    println!("futures: step preroll");
    ctx.pump_ticks(30);
    println!("futures: step preroll done");
    println!("futures: step cancel");
    // Close whatever sheet an earlier scene left open (the product's own cancel;
    // a no-op when none is open) so the list — not a sheet overlay — is what the
    // shot shows.
    ctx.rt_sheet_cancel()?;
    println!("futures: step rail");
    ctx.rail(Screen::Futures)?;
    let incoming = {
        let app = ctx.app()?;
        app.global::<rl_gui::Futures>().get_incoming().row_count()
    };
    if incoming == 0 {
        println!(
            "SCENE-EMPTY: futures: no incoming lock reachable in this harness — \
             rendering the empty state"
        );
    }
    println!("futures: step settle+draw");
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
