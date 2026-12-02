//! The sync-bar scenes (P6-X110): Home's sync progress bar early in a first
//! scan, 60 % through a catch-up, and at "Fully synchronized"; and the notice
//! over the first one, as it comes after a restore or an import (P6-X118).
//!
//! No live scan: on a real mesh none of these states can be held still. The
//! scenes run on the OFFLINE mainnet world (like `home-error`) and feed the
//! home VM sync lines at fixed times through its clock seam; the gates and
//! the time left run as in the app.
//!
//! Every scene starts from a fresh bar ([`super::ShotCtx::reset_bar`]) and
//! draws without draining an event in between, so neither the scene before
//! nor a line of the world's own Core reaches the frame. It leaves a fresh
//! bar behind.

use rl_core::api::{SyncPhase, SyncProgress};
use rl_core::spv::ScanState;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The tip.
const TARGET: u32 = 1_483_390;
/// The scenes' clock: 2026-11-29 19:44:00 UTC, in milliseconds.
const T0: i64 = 1_795_981_440_000;

/// One scene: the scan state, the lines as (milliseconds after [`T0`], phase,
/// height), and the percent the bar must then show.
struct Scene {
    state: ScanState,
    lines: &'static [(i64, SyncPhase, u32)],
    percent: u8,
    done: bool,
    /// P6-X118: with the scan notice over it.
    notice: bool,
}

/// A first scan, 25 s in: about 24 minutes left.
const FIRST: Scene = Scene {
    state: ScanState::Initial,
    lines: &[
        (0, SyncPhase::Scanning, 1),
        (12_000, SyncPhase::Scanning, 12_950),
        (25_000, SyncPhase::Scanning, 26_975),
    ],
    percent: 26,
    done: false,
    notice: false,
};

/// The same, come from a restore or an import (P6-X118).
const NOTICE: Scene = Scene {
    notice: true,
    ..FIRST
};

/// A catch-up, 60 % through: less than two minutes left.
const CATCH_UP: Scene = Scene {
    state: ScanState::CatchUp,
    lines: &[
        (0, SyncPhase::Scanning, 1_470_000),
        (30_000, SyncPhase::Scanning, 1_473_350),
        (60_000, SyncPhase::Scanning, 1_476_695),
    ],
    percent: 60,
    done: false,
    notice: false,
};

/// The end of that catch-up.
const DONE: Scene = Scene {
    state: ScanState::Settled,
    lines: &[
        (0, SyncPhase::Scanning, 1_470_000),
        (60_000, SyncPhase::Scanning, 1_476_695),
        (120_000, SyncPhase::SteadyState, TARGET),
    ],
    percent: 100,
    done: true,
    notice: false,
};

fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    (width, height): (u32, u32),
    scene: &Scene,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.reset_bar()?;
    if scene.notice {
        let handle = ctx.active_world().vm()?;
        let mut g = handle.lock().unwrap_or_else(|p| p.into_inner());
        g.home_mut().arm_scan_notice("");
    }
    for &(at, phase, height) in scene.lines {
        let sync = SyncProgress {
            phase,
            height,
            target_height: TARGET,
            peers: 8,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        };
        ctx.feed_sync(sync, scene.state, T0 + at)?;
    }
    // A wrong frame is worse than a loud failure.
    let (space, done, percent, notice) = {
        let handle = ctx.active_world().vm()?;
        let g = handle.lock().unwrap_or_else(|p| p.into_inner());
        let bar = g.home().bar();
        let notice = g.home().scan_notice_shown();
        (bar.space(), bar.done(), bar.percent(), notice)
    };
    if !space || done != scene.done || percent != Some(scene.percent) || notice != scene.notice {
        return Err(format!(
            "sync bar: space {space}, done {done}, percent {percent:?}, notice {notice}; expected {} (done {}, notice {})",
            scene.percent, scene.done, scene.notice
        )
        .into());
    }
    // The two-step card comes up with the wallet's first lines, inside any
    // draw: keep it out, or the page moves from one picture to the next.
    let app = ctx.active_world().app()?;
    let mut frame = ctx.draw(window, dark, width, height);
    for _ in 0..20 {
        if !app.global::<rl_gui::SecondFactor>().get_nudge_shown() {
            break;
        }
        app.global::<rl_gui::SecondFactor>().set_nudge_shown(false);
        frame = ctx.draw(window, dark, width, height);
    }
    if scene.notice {
        let handle = ctx.active_world().vm()?;
        let mut g = handle.lock().unwrap_or_else(|p| p.into_inner());
        g.close_scan_notice();
    }
    ctx.reset_bar()?;
    frame
}

/// Render the first scan at `(width, height)` in `dark` mode.
pub fn render_first(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render(ctx, window, dark, (width, height), &FIRST)
}

/// Render the catch-up at `(width, height)` in `dark` mode.
pub fn render_catchup(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render(ctx, window, dark, (width, height), &CATCH_UP)
}

/// Render "Fully synchronized" at `(width, height)` in `dark` mode.
pub fn render_done(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render(ctx, window, dark, (width, height), &DONE)
}

/// Render the scan notice over the first scan (P6-X118).
pub fn render_notice(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render(ctx, window, dark, (width, height), &NOTICE)
}
