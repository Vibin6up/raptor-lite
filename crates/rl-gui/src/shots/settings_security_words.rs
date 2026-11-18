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
//! scene's history).
//!
//! Idempotent per scene re-render: a world already at Home is left as-is; the
//! reveal is re-performed each render (revealing again just re-renders the same
//! words).

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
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
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}
