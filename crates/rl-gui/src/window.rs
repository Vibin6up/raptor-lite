//! The window chrome (P6-M16, personal-test FINDINGS M16 — the owner, 11-21, option B).
//!
//! On Windows Raptor Lite draws its own slim title bar:
//! [`setup`](crate::window::setup) turns App's `own-title-bar` on at startup (which
//! also sets `no-frame`), and the bar's controls land in the App callbacks wired here.
//! Linux keeps its native title bar: the property stays off, and neither the bar nor
//! the resize edges are in the tree.
//!
//! - Minimize, maximize/restore: `slint::Window`'s own calls. The bar's middle button
//!   follows the window's `maximized` property, which the winit backend keeps in step
//!   with the OS (Win+Up, snap).
//! - Close: the SYSTEM close path — `WindowEvent::CloseRequested` dispatched on the
//!   window, so bootstrap's `on_close_requested` (the Core stop within the PLAN §4.5
//!   bound, then the hide that ends the event loop) runs exactly as for Alt+F4 or the
//!   taskbar's Close. Never a bare exit.
//! - Move and resize: the windowing system does them (Aero snap included) through the
//!   [`WindowMover`](crate::window::WindowMover) seam — Slint's winit accessor in
//!   production ([`WinitMover`](crate::window::WinitMover), slint's
//!   `unstable-winit-030` feature), a recording fake in the tests.

use std::rc::Rc;

use slint::ComponentHandle;

use crate::App;

/// Whether this build draws its own title bar: Windows only (Linux keeps its native
/// one for v1).
pub const OWN_TITLE_BAR: bool = cfg!(windows);

/// The window edge or corner a resize starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

impl ResizeEdge {
    /// The edge a `KitWindowEdges` band reports ("n", "s", "e", "w", "ne", "nw", "se",
    /// "sw"); `None` for anything else.
    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "n" => Self::North,
            "s" => Self::South,
            "e" => Self::East,
            "w" => Self::West,
            "ne" => Self::NorthEast,
            "nw" => Self::NorthWest,
            "se" => Self::SouthEast,
            "sw" => Self::SouthWest,
            _ => return None,
        })
    }
}

/// How the title bar moves and resizes the window: the OS does both, started from a
/// pointer press (the seam the tests fake).
pub trait WindowMover {
    /// A press on the title bar started moving: hand the move to the windowing system.
    fn drag(&self, window: &slint::Window);
    /// A press on a resize edge: hand the resize from `edge` to the windowing system.
    fn resize(&self, window: &slint::Window, edge: ResizeEdge);
}

/// The production mover: Slint's winit accessor (`drag_window`,
/// `drag_resize_window`). Without a winit window (another backend, e.g. the
/// software-renderer `--smoke` run) both are no-ops.
pub struct WinitMover;

impl WindowMover for WinitMover {
    fn drag(&self, window: &slint::Window) {
        use slint::winit_030::WinitWindowAccessor;
        if let Some(Err(e)) = window.with_winit_window(|w| w.drag_window()) {
            tracing::warn!("title bar: the window move did not start: {e}");
        }
    }

    fn resize(&self, window: &slint::Window, edge: ResizeEdge) {
        use slint::winit_030::WinitWindowAccessor;
        use slint::winit_030::winit::window::ResizeDirection;
        let direction = match edge {
            ResizeEdge::North => ResizeDirection::North,
            ResizeEdge::South => ResizeDirection::South,
            ResizeEdge::East => ResizeDirection::East,
            ResizeEdge::West => ResizeDirection::West,
            ResizeEdge::NorthEast => ResizeDirection::NorthEast,
            ResizeEdge::NorthWest => ResizeDirection::NorthWest,
            ResizeEdge::SouthEast => ResizeDirection::SouthEast,
            ResizeEdge::SouthWest => ResizeDirection::SouthWest,
        };
        if let Some(Err(e)) = window.with_winit_window(|w| w.drag_resize_window(direction)) {
            tracing::warn!("title bar: the window resize did not start: {e}");
        }
    }
}

/// Set up the window chrome on `app` (call it before `show`): `own_title_bar` turns the
/// frameless window with our title bar on ([`OWN_TITLE_BAR`] in production; the tests
/// force it), and the bar's requests are wired to the window and to `mover`.
pub fn setup(app: &App, own_title_bar: bool, mover: Rc<dyn WindowMover>) {
    app.set_own_title_bar(own_title_bar);
    if own_title_bar {
        round_corners(app.window());
    }

    let weak = app.as_weak();
    app.on_minimize_window(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_minimized(true);
        }
    });

    let weak = app.as_weak();
    app.on_toggle_maximize_window(move || {
        if let Some(app) = weak.upgrade() {
            let window = app.window();
            window.set_maximized(!window.is_maximized());
        }
    });

    let weak = app.as_weak();
    app.on_close_window(move || {
        if let Some(app) = weak.upgrade() {
            request_close(app.window());
        }
    });

    let weak = app.as_weak();
    let drag_mover = Rc::clone(&mover);
    app.on_drag_window(move || {
        if let Some(app) = weak.upgrade() {
            drag_mover.drag(app.window());
        }
    });

    let weak = app.as_weak();
    app.on_resize_window(move |code| {
        let Some(edge) = ResizeEdge::from_code(&code) else {
            tracing::warn!("title bar: unknown resize edge {code:?}");
            return;
        };
        if let Some(app) = weak.upgrade() {
            mover.resize(app.window(), edge);
        }
    });
}

/// Ask Windows 11 to round the frameless window's corners (P6-W27, the owner, 11-24).
/// DWM rounds every framed window on its own; a frameless one must ask
/// (`DWMWA_WINDOW_CORNER_PREFERENCE`, through winit). Windows 10 ignores the
/// request, and a maximized or snapped window stays square, as the OS draws it.
/// The winit window exists only once the event loop runs, so the request rides
/// the window's first winit event. A no-op off Windows and on a backend without
/// winit (the tests).
pub fn round_corners(window: &slint::Window) {
    #[cfg(windows)]
    {
        use slint::winit_030::winit::platform::windows::{CornerPreference, WindowExtWindows};
        use slint::winit_030::{EventResult, WinitWindowAccessor};
        let mut asked = false;
        window.on_winit_window_event(move |w, _event| {
            if !asked {
                asked = w
                    .with_winit_window(|ww| ww.set_corner_preference(CornerPreference::Round))
                    .is_some();
            }
            EventResult::Propagate
        });
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// Close `window` the way the system close button does: dispatch
/// `WindowEvent::CloseRequested`, so the window's close-requested handler (bootstrap's
/// Core stop) decides and, on `HideWindow`, the window hides and the event loop ends.
pub fn request_close(window: &slint::Window) {
    if let Err(e) = window.dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested)
    {
        tracing::error!("title bar: the close request failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::ResizeEdge;

    /// Every code a `KitWindowEdges` band sends maps to its edge; anything else is
    /// refused.
    #[test]
    fn resize_codes_map_to_edges() {
        let cases = [
            ("n", ResizeEdge::North),
            ("s", ResizeEdge::South),
            ("e", ResizeEdge::East),
            ("w", ResizeEdge::West),
            ("ne", ResizeEdge::NorthEast),
            ("nw", ResizeEdge::NorthWest),
            ("se", ResizeEdge::SouthEast),
            ("sw", ResizeEdge::SouthWest),
        ];
        for (code, edge) in cases {
            assert_eq!(ResizeEdge::from_code(code), Some(edge), "{code}");
        }
        for bad in ["", "N", "north", "x", "nse"] {
            assert_eq!(ResizeEdge::from_code(bad), None, "{bad:?}");
        }
    }
}
