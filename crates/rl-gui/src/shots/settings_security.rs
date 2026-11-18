//! Settings: security screen (`settings-security` in the P5-T2 registry) — through the
//! bootstrap (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, the rail's Settings pick, then the page's Security segment.
//! The screen shows the auto-lock setting (this wallet's real value) and the words area
//! EMPTY (closed lane: nothing secret is rendered — revealing the words needs an
//! explicit unlock action that no shot performs), with the export / change-password
//! actions in their resting state.
//!
//! Visible difference vs main's PNG: main seeded the revealed BIP39 test-vector words;
//! the product shows the un-revealed state.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the security settings screen at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Settings)?;
    ctx.pump_ticks(20);
    let app = ctx.app()?;
    app.global::<rl_gui::Settings>().invoke_page_selected(1);
    ctx.pump("security page", 10, |v| {
        v.route() == Screen::SettingsSecurity
    })?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
