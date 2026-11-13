//! The start-failure window (P5-FX-005, Fable 005 item 4), headless: the
//! window shows the error and the `gui.toml` path, and its two buttons
//! fire their callbacks ("Reset network settings" / "Quit").
//!
//! Per-thread testing backend: `init_no_event_loop()` at the top of every
//! #[test] (the ui_cookbook pattern — i-slint's context slot is
//! thread-local).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use slint::ComponentHandle;
use slint::platform::PointerEventButton;

/// The element labelled `label` with role `role` (the ui_settings pattern:
/// the kit's gesture items self-label — the button's TouchArea carries the
/// accessible label).
fn by_label(c: &impl ComponentHandle, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(c, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

#[test]
fn start_failure_window_buttons_fire_their_callbacks() {
    init_no_event_loop();
    let win = rl_gui::StartError::new().expect("the window builds");
    win.show().expect("the window shows");

    // The error and the gui.toml path show (the properties bind the texts).
    win.set_message("start failed: socks5 proxy: `socks5://oops` is not host:port".into());
    win.set_config_path("/tmp/data/gui.toml".into());
    assert_eq!(
        win.get_message().as_str(),
        "start failed: socks5 proxy: `socks5://oops` is not host:port"
    );
    assert_eq!(win.get_config_path().as_str(), "/tmp/data/gui.toml");

    let reset_fired = Arc::new(AtomicBool::new(false));
    let quit_fired = Arc::new(AtomicBool::new(false));
    let r = Arc::clone(&reset_fired);
    win.on_reset(move || {
        r.store(true, Ordering::SeqCst);
    });
    let q = Arc::clone(&quit_fired);
    win.on_quit(move || {
        q.store(true, Ordering::SeqCst);
    });

    // The two buttons work (headless clicks through their accessible
    // labels — the same labels the real app wires to reset + quit).
    by_label(&win, "Reset network settings", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    assert!(reset_fired.load(Ordering::SeqCst), "the Reset button fired");
    by_label(&win, "Quit", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    assert!(quit_fired.load(Ordering::SeqCst), "the Quit button fired");
}
