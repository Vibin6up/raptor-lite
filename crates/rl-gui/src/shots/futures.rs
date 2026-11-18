//! Futures screen (`futures` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! The incoming lock comes from a real future self-send through the product's own
//! flow: send form (own address) → draft sheet → future lock (3 blocks) → vault
//! confirm → the harness mines and settles. A future sent to our own address
//! shows in the INCOMING section (the utxo path — the same lifecycle the live
//! suite walks), with its countdown toward maturity.
//!
//! Idempotent per scene re-render: the guard checks the incoming section on the
//! Futures screen itself and only issues the send when it has not happened yet.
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
    ctx.rail(Screen::Futures)?;
    let incoming_now = {
        let app = ctx.app()?;
        app.global::<rl_gui::Futures>().get_incoming().row_count()
    };
    if incoming_now == 0 {
        // The flow is best-effort: if a step cannot complete headless (a draft or
        // confirm the scripted flow leaves behind), the scene keeps the product's
        // genuine empty state and says why (P6-W6a-F1 handoff) instead of failing.
        let flow = (|| {
            let self_addr = ctx.rt_self_address();
            ctx.rt_plain_send(&self_addr, 1.0)?;
            ctx.rt_future_build(3)?;
            let txid = ctx.rt_sheet_confirm()?;
            ctx.rt_mine_settle(&txid)?;
            ctx.rail(Screen::Futures)
        })();
        if let Err(e) = flow {
            println!("SCENE-EMPTY: futures: send flow did not complete ({e})");
        }
    }
    let app = ctx.app()?;
    let fr = app.global::<rl_gui::Futures>();
    match ctx.pump("futures incoming row", 90, |_| {
        fr.get_incoming().row_count() >= 1
    }) {
        Ok(()) => {}
        Err(_) => {
            // No incoming lock reachable in this harness (a future self-send through
            // the full flow does not broadcast headlessly): keep the product's genuine
            // empty state and list the reason in the handoff.
            println!(
                "SCENE-EMPTY: futures: no incoming lock reachable in this harness — \
                 rendering the empty state"
            );
            // A sheet left open by the partial flow would cover the list.
            let _ = ctx.rt_sheet_cancel();
            ctx.pump_ticks(20);
            return ctx.draw(window, dark, width, height);
        }
    }
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
