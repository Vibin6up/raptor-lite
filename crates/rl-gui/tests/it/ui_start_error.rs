//! The start-failure window (P5-FX-005, Fable 005 item 4), headless: the
//! window shows the error and the `gui.toml` path, and its two buttons
//! fire their callbacks ("Reset network settings" / "Quit").
//!
//! Every window here comes from `rl_gui::bootstrap::open_start_failure` —
//! the same setup (properties + initial focus, no event loop) the real
//! `show_start_failure` runs (P6-G16-F1), so a property the real path
//! forgets to set turns these tests red.
//!
//! Per-thread testing backend: `init_no_event_loop()` at the top of every
//! #[test] (the ui_cookbook pattern — i-slint's context slot is
//! thread-local).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_gui::bootstrap::{StartFailure, open_start_failure};
use rl_gui::config::GuiConfig;
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The element labelled `label` with role `role` (the ui_settings pattern:
/// the kit's gesture items self-label — the button's TouchArea carries the
/// accessible label).
fn by_label(c: &impl ComponentHandle, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(c, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

/// The two window kinds these tests open: a Core start failure (network)
/// and a damaged gui.toml (settings, with or without a proxy mention).
enum Kind {
    Network,
    Settings { proxy: bool },
}

/// The window the real path shows for `kind` with `message`
/// (`open_start_failure`: properties, callbacks, show, initial focus; no
/// file I/O — the config only supplies the data dir for the `gui.toml`
/// path). The tests below override the callbacks they watch.
fn open(kind: Kind, message: &str) -> rl_gui::StartError {
    let failure = match kind {
        Kind::Network => StartFailure::Failed(message.to_string()),
        Kind::Settings { proxy } => StartFailure::Settings {
            message: message.to_string(),
            proxy,
        },
    };
    let cfg = GuiConfig::defaults(PathBuf::from("/tmp/data"));
    let (win, _choice) = open_start_failure(&failure, &cfg).expect("the window opens");
    win
}

/// One Return keypress through the window (the testing backend has no real
/// keyboard — `window().dispatch_event(KeyPressed)`): it reaches whichever
/// button holds the focus, as a user's Enter would.
fn press_return(win: &rl_gui::StartError) {
    win.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
}

/// A flag a callback sets.
fn flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[test]
fn start_failure_window_buttons_fire_their_callbacks() {
    init_no_event_loop();
    let win = open(
        Kind::Network,
        "start failed: socks5 proxy: `socks5://oops` is not host:port",
    );

    // The error and the gui.toml path show (the properties bind the texts).
    assert_eq!(
        win.get_message().as_str(),
        "start failed: socks5 proxy: `socks5://oops` is not host:port"
    );
    assert_eq!(win.get_config_path().as_str(), "/tmp/data/gui.toml");

    let reset_fired = flag();
    let quit_fired = flag();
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
    let win = open(
        Kind::Settings { proxy: false },
        "Raptor Lite could not read its settings file (gui.toml): gui.toml is not valid TOML: unterminated string.",
    );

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

    let defaults_fired = flag();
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

/// Finding 052 / P6-G16-F1: a damaged gui.toml that set a proxy makes QUIT
/// the default — Quit holds the initial focus, so one Enter quits and never
/// starts on the default (direct) settings.
#[test]
fn settings_kind_with_a_proxy_focuses_quit_and_enter_quits() {
    init_no_event_loop();
    let win = open(
        Kind::Settings { proxy: true },
        "Raptor Lite could not read its settings file (gui.toml): bad. This file set a proxy (socks5). Default settings connect without it.",
    );
    assert!(win.get_quit_focused(), "Quit holds the initial focus");
    assert!(!win.get_first_focused(), "the defaults button does not");

    let quit_fired = flag();
    let defaults_fired = flag();
    let q = Arc::clone(&quit_fired);
    win.on_quit(move || {
        q.store(true, Ordering::SeqCst);
    });
    let d = Arc::clone(&defaults_fired);
    win.on_start_defaults(move || {
        d.store(true, Ordering::SeqCst);
    });
    press_return(&win);
    assert!(quit_fired.load(Ordering::SeqCst), "one Enter quits");
    assert!(
        !defaults_fired.load(Ordering::SeqCst),
        "one Enter must not start on the default (direct) settings"
    );
}

/// P6-G16-F1: a damaged gui.toml with NO proxy keeps the first (primary)
/// button, "Start with default settings", as the default focus.
#[test]
fn settings_kind_without_a_proxy_focuses_the_first_button() {
    init_no_event_loop();
    let win = open(
        Kind::Settings { proxy: false },
        "Raptor Lite could not read its settings file (gui.toml): bad.",
    );
    assert!(
        win.get_first_focused(),
        "the primary button holds the focus"
    );
    assert!(!win.get_quit_focused(), "Quit does not");
}

/// P6-G16-F1 (P4F-12): the NETWORK kind has no default focus, as on main —
/// one Enter must not press "Reset network settings" (which strips the
/// proxy) or anything else.
#[test]
fn network_kind_has_no_default_focus() {
    init_no_event_loop();
    let win = open(
        Kind::Network,
        "start failed: socks5 proxy: connection refused",
    );
    assert!(!win.get_first_focused(), "Reset does not hold the focus");
    assert!(!win.get_quit_focused(), "nothing holds the focus");

    let reset_fired = flag();
    let quit_fired = flag();
    let r = Arc::clone(&reset_fired);
    win.on_reset(move || {
        r.store(true, Ordering::SeqCst);
    });
    let q = Arc::clone(&quit_fired);
    win.on_quit(move || {
        q.store(true, Ordering::SeqCst);
    });
    press_return(&win);
    assert!(
        !reset_fired.load(Ordering::SeqCst),
        "one Enter must not reset the network settings"
    );
    assert!(!quit_fired.load(Ordering::SeqCst), "nor quit");
}

/// P6-V04 kept through the G16 merge (finding 012): "already running" shows
/// no first button — hidden, not found by label, never focused (not by the
/// default focus, not by Tab) — and no default focus at all.
#[test]
fn already_running_has_no_first_button_and_no_default_focus() {
    init_no_event_loop();
    let cfg = GuiConfig::defaults(PathBuf::from("/tmp/data"));
    let (win, _choice) =
        open_start_failure(&StartFailure::AlreadyRunning, &cfg).expect("the window opens");
    assert_eq!(win.get_config_path().as_str(), "", "no gui.toml path");
    assert!(
        ElementHandle::find_by_accessible_label(&win, "Reset network settings")
            .next()
            .is_none(),
        "no Reset button"
    );
    assert!(!win.get_first_focused(), "the hidden button has no focus");
    assert!(!win.get_quit_focused(), "nothing holds the focus");

    let reset_fired = flag();
    let r = Arc::clone(&reset_fired);
    win.on_reset(move || {
        r.store(true, Ordering::SeqCst);
    });
    for _ in 0..2 {
        win.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Tab.into(),
        });
        assert!(
            !win.get_first_focused(),
            "Tab never lands on the hidden button"
        );
    }
    win.on_quit(|| {});
    press_return(&win);
    assert!(!reset_fired.load(Ordering::SeqCst), "Enter never resets");
}

/// P6-X126: the data-folder kind (a `CoreError::Io` from the live start —
/// the folder can't be opened or written) shows its own plain words, no
/// `gui.toml` path and no "Reset network settings" button: a reset cannot
/// help a folder the disk will not take (the same shape as "already
/// running").
#[test]
fn data_folder_failure_shows_its_words_and_has_no_reset_button() {
    init_no_event_loop();
    let cfg = GuiConfig::defaults(PathBuf::from("/tmp/data"));
    let (win, _choice) =
        open_start_failure(&StartFailure::DataFolder, &cfg).expect("the window opens");
    assert_eq!(
        win.get_message().as_str(),
        "The data folder can't be opened or written. Check the free disk space and the folder's permissions, then start Raptor Lite again."
    );
    assert_eq!(win.get_config_path().as_str(), "", "no gui.toml path");
    assert!(
        ElementHandle::find_by_accessible_label(&win, "Reset network settings")
            .next()
            .is_none(),
        "no Reset button"
    );
    assert!(!win.get_first_focused(), "nothing holds the focus");
    assert!(!win.get_quit_focused(), "nor Quit");
}
