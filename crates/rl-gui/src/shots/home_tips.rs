//! P6-X109 item 2 (the owner, 11-29): help popups open beside the hovered
//! item — Home's **Available** and **Maturing** popups, on the offline world
//! (a fresh wallet: zero-balance rows, so the hover zones sit at fixed
//! places; the pointer rests at each zone's centre, probed at the two shot
//! sizes in the same world).
//!
//! The rc.2 report: the Available popup opened over the Maturing column. The
//! kit's `KitHoverTip` anchors by the hovered element's
//! `absolute-position` — the old balance-tip call passed the *zone* (the
//! full-width row) instead of the title/amount the pointer actually sits
//! over, so the tip centred on a 800 px row and landed a column over. The
//! fix (this card): every help popup places through the one shared
//! `PopPos` global (`components/pop-pos.slint`) — 8 px below the item, left
//! edges aligned, slid left only as far as needed to stay inside the window,
//! above the item when there is no room below. These two scenes are the
//! picture evidence: each tip beside its own row.

use slint::ComponentHandle;
use slint::LogicalPosition;
use slint::PhysicalSize;
use slint::platform::WindowEvent;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;
use std::time::Duration;

use super::{ShotCtx, ShotError};

/// The hovered zone's centre at the given shot size (the offline world's
/// Home layout: the Available row, then the Locked / Maturing / Pending
/// figures row; both centres probed at zero balances in the same world).
fn zone_centre(width: u32, maturing: bool) -> LogicalPosition {
    // The rail breakpoint (720 px): a wide window keeps the in-flow rail,
    // the minimum window the top bar — the row's x centres differ.
    let cx = if width >= 720 { 584.0 } else { 240.0 };
    let cy = if maturing { 229.5 } else { 179.5 };
    LogicalPosition::new(cx, cy)
}

/// Home with the pointer on one balance row and the kit's 300 ms hover
/// delay elapsed, so its help popup is open beside the row.
fn render_one(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
    maturing: bool,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.pump_ticks(10);

    let app = ctx.app()?;
    let sf = app.global::<rl_gui::SecondFactor>();

    // The offline world boots a fresh wallet with two-step OFF, so Home
    // shows the two-step nudge card ("Set up now / Later") once and, after
    // "Later", the "2FA is off" home line — both push the balance rows down
    // by their height (the pointer centres were probed with neither). Dismiss
    // both ("Later" and the line's ✕) and wait for the reflow.
    // Dismiss on EVERY tick (not just once): the arm event can land late,
    // during the hover wait below, and a re-armed card would otherwise sit
    // over the rows in the frame.
    for _ in 0..200 {
        ctx.pump_ticks(1);
        if !sf.get_nudge_shown() && !sf.get_home_line_shown() {
            break;
        }
        if sf.get_nudge_shown() {
            sf.invoke_nudge_later();
        }
        if sf.get_home_line_shown() {
            sf.invoke_line_dismissed();
        }
    }
    if sf.get_nudge_shown() || sf.get_home_line_shown() {
        return Err("the two-step card/line would not dismiss".into());
    }

    // Set the theme and the size BEFORE the pointer move: `draw` re-sets the
    // same values (a no-op), and a resize between the move and the repaint
    // would re-hit-test the stale point and drop the hover.
    app.global::<rl_gui::Theme>().set_dark(dark);
    app.global::<rl_gui::Theme>()
        .set_scheme(super::scheme().index());
    window.set_size(PhysicalSize::new(width, height));
    ctx.pump_ticks(5);

    // The baseline (no hover): if the frame after the hover is identical, the
    // pointer missed the zone (stale centre) and the scene fails loudly
    // instead of shipping a tip-less PNG.
    let base = ctx.draw(window, dark, width, height)?;

    // Hover the zone, then run past the kit's 300 ms hover delay (the sleep is
    // the poll cadence; the tip is armed by the delay timer, pumped below).
    // The dismissal runs on every tick of this wait too (see above); a
    // mid-wait dismissal reflows the rows back under the pointer, which
    // re-arms the 300 ms delay — hence 900 ms here, well past it.
    let centre = zone_centre(width, maturing);
    eprintln!(
        "home-tips: {maturing:?} {width}x{height} hover=({}, {})",
        centre.x, centre.y
    );
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position: centre });
    for _ in 0..90 {
        std::thread::sleep(Duration::from_millis(10));
        ctx.pump_ticks(1);
        if sf.get_nudge_shown() {
            sf.invoke_nudge_later();
        }
        if sf.get_home_line_shown() {
            sf.invoke_line_dismissed();
        }
    }
    if sf.get_nudge_shown() || sf.get_home_line_shown() {
        return Err("the two-step card/line is shown in the final frame".into());
    }

    let buf = ctx.draw(window, dark, width, height)?;
    // `PremultipliedRgbaColor` has no PartialEq — compare field tuples.
    let same = buf
        .iter()
        .zip(base.iter())
        .all(|(a, b)| (a.red, a.green, a.blue, a.alpha) == (b.red, b.green, b.blue, b.alpha));
    if same {
        return Err(format!(
            "no tip at ({}, {}) — the zone centre is stale or the hover did not land",
            centre.x, centre.y
        )
        .into());
    }

    // Park the pointer in the top-left corner so the next scene does not
    // inherit an open tip.
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(1.0, 1.0),
    });
    Ok(buf)
}

/// The Available popup beside the Available row (the rc.2 bug: it used to
/// open over the Maturing column).
pub fn render_available(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    render_one(ctx, window, dark, width, height, false)
}

/// The Maturing popup beside the Maturing row (the column the Available
/// popup used to cover at 757 px).
pub fn render_maturing(
    ctx: &mut ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    render_one(ctx, window, dark, width, height, true)
}
