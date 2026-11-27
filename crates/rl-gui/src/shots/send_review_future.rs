//! Send review — future variant (`send-review-future` in the P5-T2 registry) —
//! the live regtest world (P6-W6a-F1; P6-W6a-F2).
//!
//! The future fields come from a real future draft built here through the
//! product's own send form: the plain sheet (address + amount → Next → the
//! `Core::draft_send` sheet opens) → the future expander → the lock value
//! (144 blocks) → build → the sheet shows the future state (the lock line, the
//! special fee, the `about <date>` wording) instead of the plain confirm row.
//! The plain `send` and `send-review` scenes run before this one (the registry
//! order).
//!
//! Every render rebuilds the future draft from scratch: first close whatever
//! sheet an earlier scene left open (the product's own cancel — this clears
//! the draft AND the future state, so no stale `has_future` survives), then
//! plain send + future build. The unconditional per-variant rebuild is what
//! lets this scene survive the `activity` scene's confirmed send: that
//! `SendConfirmed` result resets the route to Home but leaves the sheet's
//! push-based global stale-true (the product does not re-push it on
//! confirmation — `send_confirmed()` touches only router + home), so a
//! conditional "already open? skip" check sees the stale truth and draws Home
//! (run 5, variants 2–4).
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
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
    // P6-W6a-F2: flush the product's queued door-result events before this
    // scene's sheet operations (see send.rs — the run-9/10/11 wedge). This is
    // also where the activity scene's confirmed send lands if it hasn't yet.
    ctx.pump_ticks(30);
    println!("send-review-future: entry route={:?}", ctx.route_now()?);
    let flow = (|| {
        // Close whatever sheet an earlier scene left open — and, crucially,
        // clear the draft + future state so no stale flag survives.
        ctx.rt_sheet_cancel()?;
        let faucet = ctx.rt_faucet_address()?;
        println!("send-review-future: faucet address {faucet}");
        // Fill + Next → the plain sheet opens (route 10).
        ctx.rt_plain_send(&faucet, 0.5, "shots", 0)?;
        // Future expander → 144-block lock → build (route 11 is set by the
        // product when the future draft lands).
        ctx.rt_future_build(144)
    })();
    match flow {
        Ok(()) => println!("send-review-future: step future ready"),
        Err(e) => {
            println!("SCENE-EMPTY: send-review-future: {e} — rendering the empty state");
            let _ = ctx.rt_sheet_cancel();
        }
    }
    ctx.pump_ticks(10);
    // Recheck the route immediately before the draw: a late queued result
    // (e.g. the confirmed send above) landing during the settle window would
    // put us back on Home with the sheet global stale-true again.
    {
        let route = ctx.route_now()?;
        let s = ctx.app()?.global::<rl_gui::SendReview>();
        let (open, fut) = (s.get_sheet_open(), s.get_has_future());
        if route != Screen::SendReviewFuture || !open || !fut {
            println!(
                "send-review-future: recheck route={route:?} sheet={open} future={fut} — rebuilding once more"
            );
            let re = (|| {
                ctx.rt_sheet_cancel()?;
                let faucet = ctx.rt_faucet_address()?;
                ctx.rt_plain_send(&faucet, 0.5, "shots", 0)?;
                ctx.rt_future_build(144)
            })();
            if let Err(e) = re {
                println!("SCENE-EMPTY: send-review-future re-open: {e}");
            }
            ctx.pump_ticks(10);
        }
    }
    println!(
        "send-review-future: draw route={:?} sheet={} future={}",
        ctx.route_now()?,
        ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open(),
        ctx.app()?.global::<rl_gui::SendReview>().get_has_future()
    );
    ctx.draw(window, dark, width, height)
}
