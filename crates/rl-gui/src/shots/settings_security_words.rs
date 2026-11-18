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
//! scene's history). The word card is the column's LAST child, below the fold
//! of `form-flick`, so before the draw the scene scrolls the flickable through
//! real window input (`PointerScrolled` until the frame stops moving — the
//! Flickable clamps at the content's end) and the card sits fully in view
//! (P6-W6b-F1).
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
    // P6-W6b-F1: the revealed word card is the column's LAST child and sits below
    // the fold of `form-flick` (~920 px of content in a 700 px window; worse at
    // 480x360, where the old shots showed the password field at the bottom edge
    // and no card at all). Render once at THIS variant's size first: the press
    // hit-test needs the screen laid out at that size (the window still holds
    // the previous scene's size, and a point outside it reaches no item), then
    // scroll the flickable through real window input (`ShotCtx::scroll_to_bottom`
    // — a press + upward drag: the flickable grabs the pointer and applies the
    // delta to content_y, so no child can steal it and the card lands flush with
    // the viewport's bottom edge in every variant; its inner list never moves).
    // `pos` is in the left ~20 % label column, probed live at both sizes (the
    // press falls through the non-interactive texts to the flickable). (ui/ untouched.)
    let pos = LogicalPosition::new(width as f32 * 0.20, (height as f32 * 0.50).min(180.0));
    ctx.draw(window, dark, width, height)?;
    ctx.scroll_to_bottom(window, dark, width, height, pos)?;
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}
