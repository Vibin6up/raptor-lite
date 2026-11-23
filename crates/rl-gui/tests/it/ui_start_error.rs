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

/// Finding 052: the SETTINGS kind (gui.toml failed to load) reads "Settings
/// error" and offers "Start with default settings" / "Quit" — NO "Reset
/// network settings" — and the first button fires `start-defaults`.
#[test]
fn settings_error_window_offers_start_with_defaults_not_reset() {
    init_no_event_loop();
    let win = rl_gui::StartError::new().expect("the window builds");
    win.set_settings_error(true);
    win.set_message(
        "Raptor Lite could not read its settings file (gui.toml): gui.toml is not valid TOML: unterminated string."
            .into(),
    );
    win.show().expect("the window shows");

    // The title reads "Settings error" (the network title is gone).
    assert!(
        ElementHandle::find_by_accessible_label(&win, "Settings error")
            .next()
            .is_some(),
        "the settings title renders"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&win, "The wallet could not be started")
            .next()
            .is_none(),
        "the network title is gone"
    );

    let defaults_fired = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&defaults_fired);
    win.on_start_defaults(move || {
        d.store(true, Ordering::SeqCst);
    });
    by_label(&win, "Start with default settings", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    assert!(
        defaults_fired.load(Ordering::SeqCst),
        "the defaults button fired start-defaults"
    );
    // No "Reset network settings" element in the settings kind.
    assert!(
        ElementHandle::find_by_accessible_label(&win, "Reset network settings")
            .next()
            .is_none(),
        "the settings kind has no network reset"
    );
    // Quit still works in the settings kind.
    by_label(&win, "Quit", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
}

/// Finding 052: the settings-kind message names the proxy ONLY when the
/// damaged file set one.
#[test]
fn settings_failure_text_names_the_proxy_only_when_the_file_set_one() {
    let err = rl_gui::config::ConfigError::Parse("unterminated string".into());
    let with_proxy = rl_gui::bootstrap::settings_failure_text(&err, true);
    assert!(
        with_proxy.starts_with("Raptor Lite could not read its settings file (gui.toml):"),
        "{with_proxy}"
    );
    assert!(with_proxy.contains("unterminated string"), "{with_proxy}");
    assert!(
        with_proxy.contains("This file set a proxy (socks5). Default settings connect without it."),
        "the proxy note names socks5: {with_proxy}"
    );
    let without = rl_gui::bootstrap::settings_failure_text(&err, false);
    assert!(!without.contains("socks5"), "{without}");
}

/// Finding 052: with `quit-is-default`, QUIT holds the initial focus;
/// without it, the first button (the primary) does. The production path
/// (bootstrap::show_start_failure) sets the properties, shows, then calls
/// `focus-default-button()` — the window's construction-time focus grant
/// happens before the properties are set, so the redirect needs that
/// post-show call (1.18.1's forward-focus takes a static reference).
#[test]
fn quit_is_default_gives_the_initial_focus_to_quit() {
    init_no_event_loop();
    let win = rl_gui::StartError::new().expect("the window builds");
    win.set_settings_error(true);
    win.set_quit_is_default(true);
    win.show().expect("the window shows");
    win.invoke_focus_default_button();
    assert!(win.get_quit_focused(), "Quit holds the initial focus");
    assert!(!win.get_first_focused(), "the defaults button does not");
    let _ = win.hide();

    let win2 = rl_gui::StartError::new().expect("the window builds");
    win2.set_settings_error(true);
    win2.show().expect("the window shows");
    win2.invoke_focus_default_button();
    assert!(
        win2.get_first_focused(),
        "the primary button holds the focus"
    );
    assert!(!win2.get_quit_focused(), "Quit does not");
}
