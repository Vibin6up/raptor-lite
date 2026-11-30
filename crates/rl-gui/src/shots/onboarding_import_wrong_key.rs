//! The import form AFTER A WRONG KEY (`onboarding-import-wrong-key` in the P6-X135
//! registry) — the offline mainnet world, the same relaunched app the
//! `onboarding-import` scene left running (registry order: `onboarding-import`
//! → this scene).
//!
//! The scene picks the WIF row through the product's own `source-selected`
//! callback, types a throwaway junk string (NOT a key — it renders as dots in
//! the masked field) into the field through the `OnboardingImport` global, and
//! fires the product's `import-requested` callback: the VM's pre-check reads
//! the key before anything is cleared and puts the field's own sentence in it
//! (the red field, scrolled into view, the fixed bar below). The draw shows
//! exactly what the new user saw before P6-X135: the reason, in view.
//!
//! Idempotent per scene re-render: each render re-selects the row, re-types
//! the junk key and re-fires the pre-check (it always fails the same way); the
//! leftover state of a previous render is the same state this render produces.

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the import form with the wrong-key outcome at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_import()?;
    let app = ctx.app()?;
    let o = app.global::<rl_gui::OnboardingImport>();
    o.invoke_source_selected(1);
    o.set_wif(super::JUNK_WIF.into());
    o.invoke_import_requested();
    // The pre-check is synchronous on the VM, but the field's error lands on
    // the next flush. A manual tick loop reads the global (the pattern of the
    // lock-wrong-password scene).
    let mut settled = false;
    for _ in 0..60 {
        ctx.pump_ticks(1);
        if !app
            .global::<rl_gui::OnboardingImport>()
            .get_source_error()
            .is_empty()
        {
            settled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !settled {
        return Err("wrong-key sentence did not appear within the budget".into());
    }
    ctx.pump_ticks(5);
    ctx.draw(window, dark, width, height)
}
