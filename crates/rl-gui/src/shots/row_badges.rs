//! The history rows' badges (P6-X111): Home's and Activity's lists with one row
//! of each kind — a locked future, an unlocked one, a mining reward, a node
//! reward and a normal payment — plus a long label and the longest words; and
//! the status legend that names them.
//!
//! The offline world has no transactions, so the scenes put the rows into the
//! screen's model right before the draw (the VM's words for them are unit-tested
//! in `vm/futures.rs`); the layout is the product's own.

use rl_gui::vm::router::Screen;
use rl_gui::{Activity, ActivityItem, ActivityRow, App, BadgeStatus, Home};
use slint::platform::WindowEvent;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, LogicalPosition, ModelRc};
use std::rc::Rc;
use std::time::Duration;

use super::{ShotCtx, ShotError};

/// (title, amount, badge kind, badge words, unlocked, long sentence) per row (the
/// sentences as the VM writes them, unit-tested in `vm/futures.rs`).
const ROWS: [(&str, &str, &str, &str, bool, &str); 6] = [
    (
        "Raptoreum",
        "-20.00000000 RTM",
        "future",
        "Locked: 10 blocks / 1 h",
        false,
        "unlocks 10 blocks or 1 h after confirmation (whichever comes first)",
    ),
    (
        "Savings for the new smartnode collateral",
        "+1,250.5 RTM",
        "future",
        "Locked: 9 blocks",
        false,
        "unlocks in ~9 blocks (~18 min)",
    ),
    (
        "Raptoreum",
        "+20 RTM",
        "future",
        "Unlocked",
        true,
        "Spendable",
    ),
    (
        "Raptoreum",
        "+3,187.5 RTM",
        "mined",
        "Mined",
        false,
        "A mining reward.",
    ),
    (
        "Raptoreum",
        "+850 RTM",
        "node",
        "Node reward",
        false,
        "A smartnode reward.",
    ),
    ("Raptoreum", "-1.00000226 RTM", "", "", false, ""),
];
const TIME: &str = "Today - 3:42 PM";

/// The frame with the pointer on the badge at `at` and the kit's 300 ms gone
/// (P6-X111-f1); loud when nothing opened beside that row (a stale place).
fn with_tip(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    (width, height): (u32, u32),
    at: LogicalPosition,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    let base = ctx.draw(window, dark, width, height)?;
    let app = ctx.app()?;
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    settle(450);
    let px = ctx.draw(window, dark, width, height)?;
    ctx.app()?
        .window()
        .dispatch_event(WindowEvent::PointerExited);
    let opened = px.iter().zip(&base).enumerate().any(|(i, (a, b))| {
        let y = (i / width as usize) as f32;
        (y - at.y).abs() > 26.0 && (a.red, a.green, a.blue) != (b.red, b.green, b.blue)
    });
    if !opened {
        return Err(format!("no tip at {at:?}").into());
    }
    Ok(px)
}

/// Timers and animations for `ms`.
fn settle(ms: u64) {
    for _ in 0..ms / 10 {
        std::thread::sleep(Duration::from_millis(10));
        slint::platform::update_timers_and_animations();
    }
}

/// Draw until a frame had the scene's rows from start to end: the VM's own tick
/// puts its (empty) rows back now and then.
fn with_rows(
    ctx: &mut ShotCtx,
    put: impl Fn(&App),
    ours: impl Fn(&App) -> bool,
    draw: impl Fn(&mut ShotCtx) -> Result<Vec<PremultipliedRgbaColor>, ShotError>,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    let mut last = None;
    for _ in 0..8 {
        put(ctx.app()?);
        let px = draw(ctx);
        if ours(ctx.app()?) {
            return px;
        }
        last = px.err();
        ctx.pump_ticks(10);
    }
    Err(last.unwrap_or_else(|| "the VM kept putting its rows back".into()))
}

/// Home's recent rows, one of each badge.
pub fn render_home(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    home(ctx, window, dark, (width, height), false)
}

/// The same with the pointer on the first badge in view (P6-X111-f1).
pub fn render_home_tip(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    home(ctx, window, dark, (width, height), true)
}

fn home(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    (width, height): (u32, u32),
    tip: bool,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.pump_ticks(10);
    let rows: Vec<ActivityRow> = ROWS
        .iter()
        .map(|&(title, amount, kind, word, unlocked, tip)| ActivityRow {
            badge_status: BadgeStatus::Confirmed,
            badge_label: "Confirmed".into(),
            title: title.into(),
            subtitle: TIME.into(),
            badge_kind: kind.into(),
            badge_word: word.into(),
            badge_unlocked: unlocked,
            badge_tip: tip.into(),
            trailing: amount.into(),
            ..Default::default()
        })
        .collect();
    let model = ModelRc::from(rows.as_slice());
    let before = ctx.app()?.global::<Home>().get_rows();
    let px = with_rows(
        ctx,
        |app| app.global::<Home>().set_rows(model.clone()),
        |app| app.global::<Home>().get_rows() == model,
        |ctx| {
            if height < 500 {
                // The rows are below the fold of the smallest window.
                let pos = LogicalPosition::new(40.0, height as f32 - 60.0);
                ctx.scroll_to_bottom(window, dark, width, height, pos)?;
            } else if tip {
                // At the end of the scroll the rows' places do not depend on the
                // cards above (too short a way for the drag of `scroll_to_bottom`).
                ctx.draw(window, dark, width, height)?;
                ctx.app()?
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(300.0, 600.0),
                        delta_x: 0.0,
                        delta_y: -2_000.0,
                    });
                settle(300);
            }
            if !tip {
                return ctx.draw(window, dark, width, height);
            }
            // The first badge in view at the two shot sizes.
            let (x, y) = if width >= 720 {
                (766.0, 360.0)
            } else {
                (345.0, 80.0)
            };
            with_tip(
                ctx,
                window,
                dark,
                (width, height),
                LogicalPosition::new(x, y),
            )
        },
    );
    ctx.app()?.global::<Home>().set_rows(before);
    px
}

/// Activity's list, one of each badge.
pub fn render_activity(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    activity(ctx, window, dark, (width, height), false)
}

/// The same with the pointer on the first badge in view (P6-X111-f1).
pub fn render_activity_tip(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    activity(ctx, window, dark, (width, height), true)
}

fn activity(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    (width, height): (u32, u32),
    tip: bool,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Activity)?;
    ctx.pump_ticks(20);
    // Three times over: a list near its end asks the VM for a page, and the VM
    // puts its own (empty) rows back.
    let rows: Vec<ActivityItem> = std::iter::repeat_n(ROWS, 3)
        .flatten()
        .map(|(title, amount, kind, word, unlocked, tip)| ActivityItem {
            badge_status: BadgeStatus::Confirmed,
            badge_label: "Confirmed".into(),
            title: title.into(),
            subtitle: TIME.into(),
            badge_kind: kind.into(),
            badge_word: word.into(),
            badge_unlocked: unlocked,
            badge_tip: tip.into(),
            trailing: amount.into(),
            ..Default::default()
        })
        .collect();
    let model = ModelRc::from(rows.as_slice());
    let before = ctx.app()?.global::<Activity>().get_rows();
    let px = with_rows(
        ctx,
        |app| {
            app.global::<Activity>().set_loading_more(false);
            app.global::<Activity>().set_rows(model.clone());
        },
        |app| app.global::<Activity>().get_rows() == model,
        |ctx| {
            if !tip {
                return ctx.draw(window, dark, width, height);
            }
            let (x, y) = if width >= 720 {
                (766.0, 174.0)
            } else {
                (302.0, 174.0)
            };
            with_tip(
                ctx,
                window,
                dark,
                (width, height),
                LogicalPosition::new(x, y),
            )
        },
    );
    ctx.app()?.global::<Activity>().set_rows(before);
    px
}

/// The status legend (the info button's card) with the badge lines.
pub fn render_legend(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Activity)?;
    ctx.app()?.global::<Activity>().set_legend_open(true);
    ctx.pump_ticks(20);
    let px = ctx.draw(window, dark, width, height);
    ctx.app()?.global::<Activity>().set_legend_open(false);
    ctx.pump_ticks(5);
    px
}
