//! Send screen (`send` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! The form is filled through the product's own callbacks: a real regtest
//! recipient (a fresh harness faucet address), an amount within the funded
//! balance, and a label — so Next enables exactly as it does for a user, with
//! the spendable line showing the real confirmed balance. The sheet stays
//! CLOSED: this scene is the form state; the next scene presses Next.
//!
//! Idempotent per scene re-render: the form is cleared and re-filled with the
//! same values each render (the VM keeps values across screen visits).
//!
//! The step probes on stdout (`send: step …`) keep the run log readable when a
//! wedge freezes the main thread mid-scene: the last probe line is where it
//! stopped (P6-W6a-F2).
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the filled send form (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    println!(
        "send: sheet_open={} before cancel",
        ctx.app()?.global::<rl_gui::SendReview>().get_sheet_open()
    );
    // P6-W6a-F2 attempt 2: the run-9/10/11 wedge froze the main thread inside
    // the first sheet-state mutation after a door-heavy scene — a door-result
    // closure queued through the product's event loop waits for a VM lock the
    // same mutation takes (circular wait). Flush the product's queued events
    // (pump_ticks runs them during app.tick) BEFORE touching the sheet.
    println!("send: step preroll");
    ctx.pump_ticks(30);
    println!("send: step preroll done");
    println!("send: step cancel");
    // Close whatever sheet a previous scene left open (the product's own cancel).
    ctx.rt_sheet_cancel()?;
    println!("send: step faucet");
    let faucet = ctx.rt_faucet_address()?;
    println!("send: faucet address {faucet}");
    println!("send: step fill");
    // P6-W6a-R2 note 2: the field shows its text through the value-property path
    // (rt_fill_form sets the property AND the callback — callbacks alone left the
    // field drawing its placeholder while the VM was filled).
    ctx.rt_fill_form(&faucet, 0.5, "shots", 0)?;
    println!("send: step settle+draw");
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
