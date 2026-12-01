//! Tools → Input consolidation (`tools` and `tools-review` in the registry,
//! P6-X35) — the offline mainnet world with a stand-in Tools door.
//!
//! The scripted mainnet wallet holds no coins, so Core's own plan would only
//! say "Nothing to consolidate". The scenes hand the app VM a door that
//! answers every plan with the owner's live plan of 11-26 (500 coins, one
//! transaction, paid to the wallet's first address) — the GUI does no coin
//! or fee math, so the card draws exactly what a real plan with these
//! numbers draws. The door refuses every confirm: the scenes never send.
//!
//! `tools` draws the form with the card in view (the destination box, the
//! fee chips, the summary); `tools-review` presses "Input Consolidation" and
//! draws the review sheet (the "To" block, the totals).
//!
//! `tools-run-notice` (P6-X44) draws the "run again" notice. Its door plans
//! two rounds, takes the confirm and reports the run ended with all three
//! round-1 transactions sent (nothing is signed or sent: the door is a
//! stand-in), so the app VM itself raises the notice over the progress view.

use rl_core::api::{
    ConsolidationEnd, ConsolidationPlan, ConsolidationProgress, ConsolidationRound,
    ConsolidationStatus, ConsolidationTx, ConsolidationTxState, CoreError, DustCoin, PlanId,
    ReceiveAddress, RunId, TxStatus,
};
use rl_core::{Address, Params, Txid};
use rl_gui::vm::router::Screen;
use rl_gui::vm::tools::{ConsolidationProof, ToolsDone, ToolsDoor};
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A mainnet test vector (the GUI tests' "first address").
const FIRST: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";

/// The stand-in door: fixed plans, nothing else.
#[derive(Default)]
struct PlanDoor {
    next_id: AtomicU64,
    /// P6-X44 (`tools-run-notice`): plan two rounds, take the confirm, and
    /// report the run ended with round 1 sent.
    two_rounds_run: bool,
}

/// Round 1 of the two-round stand-in plan: 3 transactions over 1,300 coins.
const ROUND_1: (u32, u32, u64) = (3, 1_300, 192_600);

impl ToolsDoor for PlanDoor {
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
        _include_dust: bool,
        done: ToolsDone<ConsolidationPlan>,
    ) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let first = Address::parse(FIRST, &Params::MAINNET);
        let Some(destination) = destination.or_else(|| first.ok()) else {
            done(Err(CoreError::Other("no destination".into())));
            return;
        };
        done(Ok(ConsolidationPlan {
            id: Some(PlanId(id)),
            threshold_sats,
            destination,
            destination_label: None,
            fee_rate_sats_per_vb: fee_rate.unwrap_or(1),
            coins: if self.two_rounds_run { ROUND_1.1 } else { 500 },
            total_in_sats: 45_640_000_623_425,
            total_fee_sats: if self.two_rounds_run {
                ROUND_1.2 + 520
            } else {
                74_046
            },
            rounds: if self.two_rounds_run {
                vec![
                    ConsolidationRound {
                        txs: ROUND_1.0,
                        inputs: ROUND_1.1,
                        fee_sats: ROUND_1.2,
                    },
                    ConsolidationRound {
                        txs: 1,
                        inputs: 3,
                        fee_sats: 520,
                    },
                ]
            } else {
                vec![ConsolidationRound {
                    txs: 1,
                    inputs: 500,
                    fee_sats: 74_046,
                }]
            },
            result_coins: 1,
            skipped_uneconomic: 0,
            skipped_unconfirmed: 0,
            left_for_next_run: 0,
            remaining_under_threshold: 0,
            empty: None,
        }));
    }

    fn confirm(&self, _plan: PlanId, _proof: ConsolidationProof, done: ToolsDone<RunId>) {
        if self.two_rounds_run {
            done(Ok(RunId(1)));
        } else {
            done(Err(CoreError::Other("the shots never confirm".into())));
        }
    }

    fn status(&self, done: Box<dyn FnOnce(Option<ConsolidationStatus>) + Send + 'static>) {
        if !self.two_rounds_run {
            done(None);
            return;
        }
        let (txs, inputs, fee) = ROUND_1;
        done(Some(ConsolidationStatus {
            progress: ConsolidationProgress {
                run: RunId(1),
                round: 1,
                rounds: 1,
                total: txs,
                sent: txs,
                confirmed: 0,
                not_accepted: 0,
                not_sent: 0,
                coins_combined: inputs,
                coins_unchanged: 0,
                next_block_eta_unix: None,
                end: Some(ConsolidationEnd::Completed),
                fee_too_low: false,
            },
            txs: (1..=txs)
                .map(|i| ConsolidationTx {
                    round: 1,
                    txid: Txid::of(&[u8::try_from(i).unwrap_or(0)]),
                    inputs: inputs / txs,
                    fee_sats: fee / u64::from(txs),
                    state: ConsolidationTxState::Sent,
                })
                .collect(),
            last_reason: None,
        }));
    }

    fn stop(&self, done: ToolsDone<()>) {
        done(Ok(()));
    }

    fn addresses(&self, done: ToolsDone<Vec<ReceiveAddress>>) {
        done(Ok(Vec::new()));
    }

    fn unused_address(&self, done: ToolsDone<Address>) {
        done(Err(CoreError::Other(
            "the shots use the first address".into(),
        )));
    }

    // P6-X81: the Dust section — two rows so the list renders (one
    // confirmed, one unconfirmed); the shots never Unfreeze.
    fn list_dust(&self, done: ToolsDone<Vec<DustCoin>>) {
        done(Ok(vec![
            DustCoin {
                txid: Txid::of(&[0xd8]),
                vout: 1,
                address: FIRST.to_owned(),
                amount_sat: 148,
                status: TxStatus::Confirmed,
            },
            DustCoin {
                txid: Txid::of(&[0xd9]),
                vout: 0,
                address: FIRST.to_owned(),
                amount_sat: 90,
                status: TxStatus::Unconfirmed,
            },
        ]));
    }

    fn unfreeze(&self, _txid: Txid, _vout: u32, done: ToolsDone<()>) {
        done(Err(CoreError::Other("the shots never unfreeze".into())));
    }
}

/// The Tools page with the stand-in door and its plan landed; the review
/// sheet open or shut as asked.
fn stage(ctx: &mut super::ShotCtx, review: bool) -> Result<(), super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.set_tools_door(Arc::new(PlanDoor::default()))?;
    if ctx.route_now()? != Screen::Tools {
        ctx.rail(Screen::Tools)?;
    }
    let app = ctx.app()?.clone();
    let tools = app.global::<rl_gui::Tools>();
    ctx.pump("tools plan", 30, |_| {
        tools.get_review_open() || tools.get_start_enabled()
    })?;
    if review && !tools.get_review_open() {
        tools.invoke_start_pressed();
        ctx.pump("tools review", 10, |_| tools.get_review_open())?;
    } else if !review && tools.get_review_open() {
        tools.invoke_review_cancelled();
        ctx.pump("tools form", 10, |_| tools.get_start_enabled())?;
    }
    ctx.pump_ticks(3);
    Ok(())
}

/// A press inside the card's right padding (nothing interactive there at any
/// scroll position: the cards' paddings line up), halfway down the window.
/// Not the left one: the rail grows with the language's longest label.
fn drag_point(width: u32, height: u32) -> LogicalPosition {
    let px = |v: u32| f32::from(u16::try_from(v).unwrap_or(u16::MAX));
    LogicalPosition::new(px(width) - 16.0 - 6.0, px(height) / 2.0)
}

/// Drag the page's content by about `dy` px (down when positive, up when
/// negative: a press, a captured drag in 10 px steps, a slow end so nothing
/// flings), then let it settle. The flickable clamps at its edges, so a
/// drag longer than the overflow simply lands flush with the end.
fn drag_by(
    ctx: &super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
    pos: LogicalPosition,
    dy: f32,
) -> Result<(), super::ShotError> {
    // P6-X55: a toast chip over the press point would take the press (P6-X54).
    ctx.hide_toast_before_press()?;
    let app = ctx.app()?.clone();
    let win = app.window();
    let button = PointerEventButton::Left;
    let send = |e: WindowEvent| {
        win.dispatch_event_with_result(e)
            .map_err(|err| super::ShotError::from(format!("drag not dispatched: {err}")))
    };
    let dir = dy.signum();
    let end = pos.y + dy;
    // The first move straight after the press (the flickable's 500 ms
    // intercept window; see `ShotCtx::scroll_to_bottom`).
    slint::platform::update_timers_and_animations();
    send(WindowEvent::PointerPressed {
        position: pos,
        button,
    })?;
    let mut y = pos.y + dir * 40.0;
    send(WindowEvent::PointerMoved {
        position: LogicalPosition::new(pos.x, y),
    })?;
    while (end - y) * dir > 0.0 {
        y += dir * 10.0;
        if (end - y) * dir < 0.0 {
            y = end;
        }
        send(WindowEvent::PointerMoved {
            position: LogicalPosition::new(pos.x, y),
        })?;
        ctx.pump_ticks(1);
        ctx.draw(window, dark, width, height)?;
    }
    send(WindowEvent::PointerReleased {
        position: LogicalPosition::new(pos.x, y),
        button,
    })?;
    for _ in 0..20 {
        ctx.pump_ticks(1);
        ctx.draw(window, dark, width, height)?;
    }
    Ok(())
}

/// Render the Input consolidation form at `(width, height)` in `dark` mode:
/// scrolled to the card's end, and in a short window pulled back so the
/// destination box shows above the summary.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    stage(ctx, false)?;
    // Lay the screen out at this size first: the window still holds the
    // previous scene's size, where the press point may land on a control.
    ctx.draw(window, dark, width, height)?;
    let pos = drag_point(width, height);
    ctx.scroll_to_bottom(window, dark, width, height, pos)?;
    if height < 500 {
        drag_by(ctx, window, dark, width, height, pos, 170.0)?;
    }
    ctx.draw(window, dark, width, height)
}

/// Render the review sheet at `(width, height)` in `dark` mode; in a short
/// window scrolled to its end so the "To" block shows.
pub fn render_review(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    stage(ctx, true)?;
    ctx.draw(window, dark, width, height)?;
    if height < 500 {
        // On the sheet's "Total in" label (plain text inside its flickable,
        // which runs from y ~95 to ~228 at 480x360; the first 40 px move
        // stays inside it).
        let rail = if width >= 720 { 144.0 } else { 0.0 };
        let pos = LogicalPosition::new(rail + 22.0, 165.0);
        // A fixed pull, not `scroll_to_bottom`: the sheet overflows by about
        // 100 px, under that helper's three-changed-steps check.
        drag_by(ctx, window, dark, width, height, pos, -150.0)?;
    }
    ctx.draw(window, dark, width, height)
}

/// Render the "run again" notice (P6-X44) at `(width, height)` in `dark`
/// mode: the two-round stand-in plan is confirmed, its run ends with round 1
/// sent, and the notice shows over the progress view. The notice and the
/// progress view are closed again afterwards, so the next scene starts from
/// the form.
pub fn render_run_notice(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    stage(ctx, true)?;
    ctx.set_tools_door(Arc::new(PlanDoor {
        two_rounds_run: true,
        ..PlanDoor::default()
    }))?;
    let app = ctx.app()?.clone();
    let tools = app.global::<rl_gui::Tools>();
    // A fresh plan from the two-round door: back to the form, then review.
    tools.invoke_review_cancelled();
    ctx.pump("tools form", 10, |_| tools.get_start_enabled())?;
    tools.invoke_start_pressed();
    ctx.pump("tools review", 10, |_| tools.get_review_open())?;
    // The stand-in door checks no password.
    tools.set_password("shots".into());
    tools.invoke_confirm_pressed();
    ctx.pump("the run-again notice", 30, |_| tools.get_run_notice_shown())?;
    ctx.pump_ticks(3);
    let shot = ctx.draw(window, dark, width, height);
    tools.invoke_run_notice_closed();
    tools.invoke_done_pressed();
    ctx.pump("tools form", 30, |_| tools.get_start_enabled())?;
    ctx.set_tools_door(Arc::new(PlanDoor::default()))?;
    shot
}

/// The export's range view (the sheet closes again for the next render).
pub fn render_export(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    stage(ctx, false)?;
    let app = ctx.app()?.clone();
    let export = app.global::<rl_gui::ToolsExport>();
    export.invoke_open_pressed();
    ctx.pump("export sheet", 10, |_| export.get_open())?;
    ctx.pump_ticks(10);
    let out = ctx.draw(window, dark, width, height);
    export.invoke_cancel_pressed();
    ctx.pump("export closed", 10, |_| !export.get_open())?;
    out
}
