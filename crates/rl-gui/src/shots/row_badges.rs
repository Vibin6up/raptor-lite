//! The history rows' badges (P6-X111): Home's and Activity's lists with one row
//! of each kind — a locked future, an unlocked one, a mining reward, a node
//! reward and a normal payment — plus a long label and the longest words; and
//! the status legend that names them.
//!
//! The offline world has no transactions, so the scenes put the rows into the
//! screen's model right before the draw (the VM's words for them are unit-tested
//! in `vm/futures.rs`); the layout is the product's own.

use rl_gui::vm::router::Screen;
use rl_gui::{Activity, ActivityItem, ActivityRow, BadgeStatus, Home};
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, Model, ModelRc};
use std::rc::Rc;

use super::{ShotCtx, ShotError};

/// (title, amount, badge kind, badge words, unlocked) per row.
const ROWS: [(&str, &str, &str, &str, bool); 6] = [
    (
        "Raptoreum",
        "-20.00000000 RTM",
        "future",
        "Locked: 10 blocks / 1 h",
        false,
    ),
    (
        "Savings for the new smartnode collateral",
        "+1,250.5 RTM",
        "future",
        "Locked: 9 blocks",
        false,
    ),
    ("Raptoreum", "+20 RTM", "future", "Unlocked", true),
    ("Raptoreum", "+3,187.5 RTM", "mined", "Mined", false),
    ("Raptoreum", "+850 RTM", "node", "Node reward", false),
    ("Raptoreum", "-1.00000226 RTM", "", "", false),
];
const TIME: &str = "Today - 3:42 PM";

/// Home's recent rows, one of each badge.
pub fn render_home(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.pump_ticks(10);
    let rows: Vec<ActivityRow> = ROWS
        .iter()
        .map(|&(title, amount, kind, word, unlocked)| ActivityRow {
            badge_status: BadgeStatus::Confirmed,
            badge_label: "Confirmed".into(),
            title: title.into(),
            subtitle: TIME.into(),
            badge_kind: kind.into(),
            badge_word: word.into(),
            badge_unlocked: unlocked,
            trailing: amount.into(),
            ..Default::default()
        })
        .collect();
    let app = ctx.app()?;
    let before = app.global::<Home>().get_rows();
    app.global::<Home>()
        .set_rows(ModelRc::from(rows.as_slice()));
    let px = ctx.draw(window, dark, width, height);
    app.global::<Home>().set_rows(before);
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
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Activity)?;
    ctx.pump_ticks(20);
    let rows: Vec<ActivityItem> = ROWS
        .iter()
        .map(|&(title, amount, kind, word, unlocked)| ActivityItem {
            badge_status: BadgeStatus::Confirmed,
            badge_label: "Confirmed".into(),
            title: title.into(),
            subtitle: TIME.into(),
            badge_kind: kind.into(),
            badge_word: word.into(),
            badge_unlocked: unlocked,
            trailing: amount.into(),
            ..Default::default()
        })
        .collect();
    let before = ctx.app()?.global::<Activity>().get_rows();
    ctx.app()?
        .global::<Activity>()
        .set_rows(ModelRc::from(rows.as_slice()));
    let mut px = ctx.draw(window, dark, width, height);
    // The empty first page may land inside the draw and take the rows away.
    if ctx.app()?.global::<Activity>().get_rows().row_count() == 0 {
        ctx.app()?
            .global::<Activity>()
            .set_rows(ModelRc::from(rows.as_slice()));
        px = ctx.draw(window, dark, width, height);
    }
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
