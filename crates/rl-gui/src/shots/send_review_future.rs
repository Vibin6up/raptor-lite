//! Send review — future variant (`send-review-future` in the P5-T2 registry) —
//! the live regtest world (P6-W6a-F1; P6-W6a-F2).
//!
//! The future fields come from a real future draft built here through the
//! product's own send form: the plain sheet (address + amount → Next → the
//! `Core::draft_send` sheet opens) → the future expander → the lock value
//! (144 blocks) → build → the sheet shows the future state (the lock line, the
//! special fee, the `about <date>` wording) instead of the plain confirm row.
//! The plain `send` and `send-review` scenes run before this one (the registry
//! order), so no earlier scene owns a future draft.
//!
//! Best-effort (P6-W6a-F2): when a step cannot complete headless, the scene
//! prints `SCENE-EMPTY:` with the reason, closes whatever sheet the partial
//! flow left open (the product's own cancel), and renders its empty state — so
//! the scenes after it still render. A hard wedge (a closure stuck on a lock)
//! cannot return a `Result`; the 600 s liveness watchdog remains the backstop.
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
    println!(
        "send-review-future: sheet_open={} before flow",
        ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open()
    );
    // P6-W6a-F2 attempt 2: flush the product's queued door-result events before
    // this scene's sheet operations (see send.rs) — the run-9/10/11 wedge froze
    // the main thread in a sheet mutation right after a door-heavy scene.
    println!("send-review-future: step preroll");
    ctx.pump_ticks(30);
    println!("send-review-future: step preroll done");
    println!("send-review-future: step flow start");
    let flow = (|| {
        let app = ctx.app()?;
        if !app.global::<rl_gui::SendReview>().get_sheet_open() {
            println!("send-review-future: step plain draft");
            let faucet = ctx.rt_faucet_address()?;
            ctx.rt_plain_send(&faucet, 0.5)?;
        }
        println!("send-review-future: step future build (144 blocks)");
        ctx.rt_future_build(144)
    })();
    match flow {
        Ok(()) => println!("send-review-future: step future ready"),
        Err(e) => {
            println!("SCENE-EMPTY: send-review-future: {e} — rendering the empty state");
            let _ = ctx.rt_sheet_cancel();
        }
    }
    println!("send-review-future: step settle+draw");
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
