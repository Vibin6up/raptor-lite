//! Activity screen (`activity` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! History rows come from real chain activity: the harness-funded incoming payment
//! (home's fixture — re-ensured by this scene when the world has none, P6-X90) plus
//! one real outgoing send through the product's own send form →
//! draft sheet → vault confirm → the harness mines and settles the tx. Before the
//! send the scene waits for the wallet's first scan to settle — P6-X77 refuses the
//! send path while it runs (a state wait, never a sleep). The list
//! shows both rows (received + sent, badge states, relative times, amounts) with
//! the search chip row on top.
//!
//! Idempotent per scene re-render: the guard counts the rows on the Activity
//! screen itself and only issues the outgoing send when it has not happened yet.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the activity list (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rail(Screen::Activity)?;
    let rows_now = {
        let app = ctx.app()?;
        app.global::<rl_gui::Activity>().get_rows().row_count()
    };
    if rows_now < 2 {
        // P6-X90: the world's funding is home's fixture — on a slow machine
        // home's own gate can expire before the faucet payment lands, and a
        // standalone run never runs home, so this block can face an unfunded
        // world whose send form correctly refuses the send ("Not enough
        // funds"), leaving "send form ready" unreachable. Ensure the funded
        // balance first (`rt_fund` is a no-op when home already funded the
        // world).
        ctx.rt_ensure_world_funded()?;
        // P6-X90: the shot world's wallet is fresh, and since P6-X77 the send
        // path refuses while its FIRST scan runs (P6-X69's unsettled slot — the
        // same state Home's "still scanning" note mirrors). Wait for that state
        // before firing the draft: a state wait, never a sleep — on a settled
        // world the pump returns in a few ticks.
        ctx.pump("first scan settled", 300, |_v| {
            matches!(
                rl_core::spv::spv_scan_state(),
                None | Some(rl_core::spv::ScanState::Settled)
                    | Some(rl_core::spv::ScanState::CatchUp)
            )
        })?;
        // One real outgoing send gives the "Sent" row (the incoming funded payment
        // already provides a "Received" row).
        let faucet = ctx.rt_faucet_address()?;
        ctx.rt_plain_send(&faucet, 1.0, "shots", 0)?;
        let txid = ctx.rt_sheet_confirm()?;
        ctx.rt_mine_settle(&txid)?;
        ctx.rail(Screen::Activity)?;
        ctx.pump("two activity rows", 120, |_| {
            ctx.app()
                .is_ok_and(|app| app.global::<rl_gui::Activity>().get_rows().row_count() >= 2)
        })?;
    }
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
