//! Send review sheet (`send-review` in the P5-T2 registry) — the live regtest
//! world (P6-W6a-F1).
//!
//! The sheet opens from a real `Core::draft_send`: the filled send form →
//! Next → the draft is built against the funded wallet, so the sheet shows
//! its real rows: the output rows, the miner fee, the special fee, the total,
//! and the confirm row with its vault-password field.
//!
//! Every render rebuilds the plain draft from scratch: first close whatever
//! sheet an earlier scene left open (the product's own cancel — this also
//! clears the draft and re-pushes the sheet's global), then fill + Next.
//! The unconditional per-variant rebuild is what lets this scene survive the
//! `activity` scene's confirmed send: that `SendConfirmed` result resets the
//! route to Home but leaves the sheet's push-based global stale-true (the
//! product does not re-push it on confirmation — `send_confirmed()` touches
//! only router + home), so a conditional "already open? skip" check sees the
//! stale truth and draws Home (run 5, variants 2–4).
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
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
    // P6-W6a-F2: flush the product's queued door-result events before this
    // scene's sheet operations (see send.rs — the run-9/10/11 wedge). This is
    // also where the activity scene's confirmed send lands if it hasn't yet.
    ctx.pump_ticks(30);
    println!("send-review: entry route={:?}", ctx.route_now()?);
    // Close whatever sheet an earlier scene left open — and, crucially, clear
    // the draft so the sheet's push-based global can't stay stale-true.
    ctx.rt_sheet_cancel()?;
    let faucet = ctx.rt_faucet_address()?;
    println!("send-review: faucet address {faucet}");
    // Fill + Next → the draft builds against the funded wallet → the sheet
    // opens (route 10 is pushed by the product).
    ctx.rt_plain_send(&faucet, 0.5, "shots", 0)?;
    ctx.pump_ticks(10);
    // Recheck the route immediately before the draw: a late queued result
    // (e.g. the confirmed send above) landing during the settle window would
    // put us back on Home with the sheet global stale-true again.
    let route = ctx.route_now()?;
    let open = ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open();
    if route != Screen::SendReview || !open {
        println!("send-review: recheck route={route:?} sheet={open} — rebuilding once more");
        ctx.rt_sheet_cancel()?;
        let faucet = ctx.rt_faucet_address()?;
        ctx.rt_plain_send(&faucet, 0.5, "shots", 0)?;
        ctx.pump_ticks(10);
    }
    println!(
        "send-review: draw route={:?} sheet={}",
        ctx.route_now()?,
        ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open()
    );
    ctx.draw(window, dark, width, height)
}
