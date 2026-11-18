//! Network & peers settings screen (`settings-network` in the P5-T2 registry) — through
//! the bootstrap (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, the rail's Settings pick, then the page's Network segment (its
//! `page-selected` callback). The peers line is the flush's report: 0 peers of the 8
//! slots — the scripted dead `connect` entry never connects, so the shot shows "0/8",
//! never a hand-seeded "4/8". The socks5/electrum fields show the loaded config (empty
//! defaults).
//!
//! Visible difference vs main's PNG: main seeded "4/8 peers · 3 network groups", a
//! socks5 URL and a enabled electrum entry; the product shows the real flush state for
//! the mainnet world.

use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the network & peers settings screen at `(width, height)` in `dark` mode.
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
    app.global::<rl_gui::Settings>().invoke_page_selected(0);
    ctx.pump("network page", 10, |v| v.route() == Screen::SettingsNetwork)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
