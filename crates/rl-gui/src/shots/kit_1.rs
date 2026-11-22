//! Kit 1 screen (`kit-1` in the P5-T2 registry): the kit-1 gallery — one instance of
//! every kit 1 component (P5-B0-4), rendered in light and dark at the large and minimum
//! window sizes. P6-M16: with the Windows title bar across the top, its close button
//! hovered.
//!
//! `KitGallery` comes from the generated module: build.rs compiles
//! `ui/components/hosts.slint` last, which re-exports the gallery from
//! `ui/components/kit.slint`. Screen cards edit only this file; the registry
//! (`mod.rs`) and the tool (`ui_shots.rs`) stay stable, so parallel lanes never collide
//! here.
//!
//! P6-W6a (Fable 030): the galleries are component previews, not screens of the running
//! app — they render with the shared world's app STOPPED (the world stays available to
//! the scenes after them; the onboarding scenes boot a fresh app on the still-fresh
//! dir).

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the kit-1 gallery at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    // A gallery is a standalone component preview: stop whatever app the previous
    // scene booted (idempotent) and render the gallery alone.
    ctx.stop();
    let gallery = rl_gui::KitGallery::new()?;
    gallery.invoke_set_dark(dark);
    gallery.invoke_set_scheme(super::scheme().index());
    gallery.show()?;
    window.set_size(slint::PhysicalSize::new(width, height));
    // P6-M16: hover the title bar's close button (the bar's right-most 48 px, 32 px tall —
    // Theme.s8 × Theme.s6) so the still frame shows its red hover look.
    gallery
        .window()
        .dispatch_event_with_result(slint::platform::WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(width as f32 - 24.0, 16.0),
        })?;
    gallery.window().request_redraw();
    slint::platform::update_timers_and_animations();
    let mut buf = vec![PremultipliedRgbaColor::default(); (width * height) as usize];
    let drew = window.draw_if_needed(|r| {
        let _ = r.render(&mut buf, width as usize);
    });
    if !drew {
        return Err("the software window did not repaint after a forced redraw".into());
    }
    Ok(buf)
}
