//! Kit 2 screen (`kit-2` in the P5-T2 registry): the kit-2 gallery — one instance of
//! every kit 2 component (P5-B0-5), rendered in light and dark at the large and minimum
//! window sizes.
//!
//! `KitGallery2` comes from the generated module: build.rs compiles
//! `ui/components/hosts.slint` last, which re-exports the gallery from
//! `ui/components/kit.slint`. The QR image is built with `rl_gui::qr::qr_to_pixels`
//! (decision 2) and the toast is shown from here — the sheet stays CLOSED in the shot:
//! the software window renders one top-level window only (P5-T2), so an open
//! PopupWindow would replace the gallery in the PNG. Screen cards edit only this file;
//! (`mod.rs`) and the tool (`ui_shots.rs`) stay stable.
//!
//! P6-W6a (Fable 030): the gallery is a component preview, not a screen of the running
//! app — it renders with the shared world's app STOPPED (idempotent; the onboarding
//! scenes after it boot a fresh app on the still-fresh dir).

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the kit-2 gallery at `(width, height)` in `dark` mode.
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
    let gallery = rl_gui::KitGallery2::new()?;
    gallery.invoke_set_dark(dark);
    gallery.invoke_set_scheme(super::scheme().index());
    // Decision 2: the VM side makes the image (src/qr.rs); the component only displays it.
    let qr = rl_gui::qr::qr_to_pixels("raptoreum:RTM1q2cxk5u9w3mN7pL4vT8xHfEj6yBdArGZc")
        .map_err(|e| format!("qr encode failed: {e}"))?;
    gallery.invoke_set_qr_code(slint::Image::from_rgba8(qr));
    // Show the toast chip in the shot (its Timer dwell is invisible to a still frame).
    gallery.invoke_show_toast_demo();
    gallery.show()?;
    window.set_size(slint::PhysicalSize::new(width, height));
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
