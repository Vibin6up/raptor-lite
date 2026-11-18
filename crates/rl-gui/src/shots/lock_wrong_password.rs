//! Lock screen with a WRONG password (`lock-wrong-password` in the P6-W6b
//! registry) — the offline mainnet world, the same relaunched app the `lock`
//! scene left running (registry order: `lock` → this scene).
//!
//! The vault holds `VAULT_PASSWORD`; this scene types `WRONG_PASSWORD` through
//! the `Lock` global's in-out property (the field's two-way binding shows it),
//! fires the product's `unlock-requested` callback, and waits for the VM's own
//! outcome: the "Wrong password" error line, the field CLEARED and focus kept in
//! the field (src/vm/lock.rs — all three are the VM's). The draw shows the error
//! line over the empty field.
//!
//! Idempotent per scene re-render: the error line persists until the next
//! attempt, which this scene performs each render (the attempt always fails).

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the lock screen with the wrong-password outcome at `(width, height)`
/// in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    // The `lock` scene relaunched the world on the wallet dir; it is still
    // running here (no scene between them stops it).
    let app = ctx.app()?;
    let l = app.global::<rl_gui::Lock>();
    l.set_password(super::WRONG_PASSWORD.into());
    l.invoke_unlock_requested();
    // The vault check runs on the Core's worker; the error line lands on the
    // next pump flush. A manual tick loop reads the global (the VM has no
    // lock-state accessor exposed to the shots).
    let mut settled = false;
    for _ in 0..60 {
        ctx.pump_ticks(1);
        if !app.global::<rl_gui::Lock>().get_error().is_empty() {
            settled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !settled {
        return Err("wrong-password error line did not appear within the budget".into());
    }
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}
