//! Settings security with the RESTORED words revealed (`settings-security-words`
//! in the P6-W6b registry) — the restore-vector world (P6-W6b).
//!
//! Completes the world left mid-restore by `onboarding-restore-progress`: the
//! scan settles → the VM routes the services screen → the settings load → the
//! fiat toggle OFF (no price fetch) → Done → Home. Then the product's own
//! reveal path: Settings → the Security page → the vault password → the
//! `show-words-requested` action → the wallet's recovery words render in the
//! page's words area. For THIS wallet the revealed words are the vector twelve
//! (`VECTOR_12` — public spec data restored into the temp-dir wallet; the same
//! BIP39 test-vector words main's PNG seeded, per the `settings-security`
//! scene's history). The words grid is the column's LAST child. At 1024x700 the
//! whole page fits the window (P6-UI2e: the grid fits without scrolling; the
//! `ui_security` fit test proves it for 24 words with the error line up), so
//! the frame is drawn as it stands. At 480x360 the grid is below the fold of
//! `form-flick`, so before the draw the scene scrolls the flickable through
//! real window input (a press + drag until the frame stops moving — the
//! Flickable clamps at the content's end) and the grid sits fully in view
//! (P6-W6b-F1, P6-UI2e-F1).
//!
//! Idempotent per scene re-render: a world already at Home is left as-is; the
//! reveal is re-performed each render (revealing again just re-renders the same
//! words).

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::LogicalPosition;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the security page with the restored words revealed at `(width, height)`
/// in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    // Complete the restore (a no-op when a previous scene left the world at Home).
    ctx.stage_restore_home()?;
    ctx.rail(Screen::Settings)?;
    ctx.pump_ticks(20);
    let app = ctx.app()?;
    app.global::<rl_gui::Settings>().invoke_page_selected(1);
    ctx.pump("security page", 10, |v| {
        v.route() == Screen::SettingsSecurity
    })?;
    // The product's own reveal: the vault password + the show-words action.
    let app = ctx.app()?;
    let s = app.global::<rl_gui::Security>();
    s.set_words_password(super::VAULT_PASSWORD.into());
    s.invoke_show_words_requested();
    // The vault check + words hand to the UI run on the Core's worker; the
    // words land on a later pump flush. A manual tick loop reads the global
    // (the reveal state is not exposed through a VM accessor to the shots).
    let mut revealed = false;
    for _ in 0..60 {
        ctx.pump_ticks(1);
        if app.global::<rl_gui::Security>().get_has_words() {
            revealed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !revealed {
        return Err("restored words were not revealed within the budget".into());
    }
    // Render once at THIS variant's size first: the press hit-test below needs
    // the screen laid out at that size (the window still holds the previous
    // scene's size, and a point outside it reaches no item).
    ctx.draw(window, dark, width, height)?;
    if height >= FITS_HEIGHT {
        // P6-UI2e-F1 (UI2e-R F2): the page fits, so there is nothing to scroll —
        // a press + drag would move nothing and fail `scroll_to_bottom`'s loud
        // check. The frame as it stands shows the whole grid; if the grid ever
        // outgrows the window, this shot shows it cut and the fit test fails G0.
        return ctx.draw(window, dark, width, height);
    }
    // 480x360: the grid sits below the fold of `form-flick`. Scroll it through
    // real window input (`ShotCtx::scroll_to_bottom` — a press + upward drag:
    // the flickable grabs the pointer and applies the delta to content_y, so no
    // child can steal it and the grid lands flush with the viewport's bottom
    // edge). The press must fall through to the flickable AND its first 40 px
    // move must stay inside it (a first move that leaves the flickable scrolls
    // that one step and no more — probed on the test backend for P6-UI2e-F1).
    // At 480 wide the flickable's top is at y~125, so the press lands on the
    // auto-lock note beside the minutes field (x 172-464, y ~185-249: plain
    // texts, nothing interactive), 46 px or more below that top. UI2e-R found
    // the old (20 %, 180) point inside the auto-lock field after the P6-UI2e
    // layout, where the drag never scrolled.
    let pos = LogicalPosition::new(300.0, 211.0);
    ctx.scroll_to_bottom(window, dark, width, height, pos)?;
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}

/// The window height from which the revealed page fits without scrolling (the
/// 1024x700 variant; `ui_security::words_grid_fits_1024x700_without_scrolling`).
const FITS_HEIGHT: u32 = 700;
