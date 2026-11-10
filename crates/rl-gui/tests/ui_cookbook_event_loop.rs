//! Event-loop half of the cookbook tests (P5-B0-3): patterns 17, 19, 23 and 24.
//!
//! `init_integration_test_with_mock_time` may run ONCE PER PROCESS, so all four
//! scenarios share one `#[test]`: the `Timer`s and the `invoke_from_event_loop`
//! round trip both need the event loop, which `init_no_event_loop` (the
//! `ui_cookbook` binary) does not provide ("Timer's won't work").
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; the workspace's
//! denied `unwrap_used`/`expect_used` need the crate-level allow here too.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{
    ElementHandle, init_integration_test_with_mock_time, mock_elapsed_time,
};
use rl_gui::{BusyButtonExample, CountdownExample, InvokeExample, Theme, ToastExample};
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, SharedString};

/// One event loop per process: the worker thread posts back through
/// `invoke_from_event_loop` (pattern 19), then the timers of patterns 17, 23 and 24
/// run over mocked time.
#[test]
fn event_loop_patterns() {
    init_integration_test_with_mock_time();

    // ── Pattern 19: a worker thread posts back through invoke_from_event_loop ──
    let app19 = InvokeExample::new().expect("new");
    app19.show().expect("show");
    let weak19 = app19.as_weak();
    app19.on_increment_requested(move || {
        let weak = weak19.clone();
        std::thread::spawn(move || {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = weak.upgrade() else { return };
                app.set_applied(app.get_applied() + 1);
                let _ = slint::quit_event_loop();
            });
        });
    });
    assert_eq!(app19.get_applied(), 0);
    let request = ElementHandle::find_by_accessible_label(&app19, "request increment")
        .next()
        .expect("request increment");
    request.mock_single_click(PointerEventButton::Left);
    // The closure the worker posted runs inside the loop; it ends the loop.
    slint::run_event_loop().expect("event loop");
    assert_eq!(app19.get_applied(), 1);

    // ── Pattern 17: a Timer counts ticks down to expiry over mocked time ──
    let app17 = CountdownExample::new().expect("new");
    app17.show().expect("show");
    let theme = app17.global::<Theme>();
    let tick = std::time::Duration::from_millis(theme.get_m_normal() as u64);
    assert!(!app17.get_expired());
    assert_eq!(app17.get_ticks_left(), 5);
    app17.set_started(true);
    // The `running` binding is re-evaluated in the change-handler pass of the
    // first `mock_elapsed_time` call — that call ARMS the timer (deadline one
    // tick out); every following call then lands exactly one tick.
    mock_elapsed_time(tick);
    for expected in [4, 3, 2, 1] {
        mock_elapsed_time(tick);
        assert_eq!(app17.get_ticks_left(), expected);
    }
    mock_elapsed_time(tick);
    assert!(app17.get_expired());
    // A finished timer is OFF (`running` binds to `started && !expired`).
    mock_elapsed_time(tick * 2);
    assert_eq!(app17.get_ticks_left(), 0);
    assert!(app17.get_expired());

    // ── Pattern 23: a toast counts down and dismisses itself ──
    let app23 = ToastExample::new().expect("new");
    app23.show().expect("show");
    assert!(!app23.get_toast_shown());
    app23.invoke_show_toast(SharedString::from("Copied"));
    assert!(app23.get_toast_shown());
    assert_eq!(app23.get_toast_text(), "Copied");
    assert_eq!(app23.get_ticks_left(), 5);
    // Same arming pass as pattern 17: first call arms, the rest tick.
    mock_elapsed_time(tick);
    for _ in 0..4 {
        mock_elapsed_time(tick);
    }
    assert!(app23.get_toast_shown()); // the 5th tick still shows
    assert_eq!(app23.get_ticks_left(), 1);
    mock_elapsed_time(tick);
    assert!(!app23.get_toast_shown()); // auto-dismissed
    // Re-showing resets the countdown.
    app23.invoke_show_toast(SharedString::from("Sent"));
    assert!(app23.get_toast_shown());
    assert_eq!(app23.get_ticks_left(), 5);

    // ── Pattern 24: a busy button swallows clicks until the work finishes ──
    let app24 = BusyButtonExample::new().expect("new");
    app24.show().expect("show");
    let send = ElementHandle::find_by_accessible_label(&app24, "send")
        .next()
        .expect("send");
    assert!(!app24.get_busy());
    assert_eq!(app24.get_processed(), 0);
    send.mock_single_click(PointerEventButton::Left);
    assert!(app24.get_busy());
    assert_eq!(app24.get_processed(), 1);
    // While busy the button is disabled: the click is swallowed (double-send guard).
    send.mock_single_click(PointerEventButton::Left);
    assert_eq!(app24.get_processed(), 1);
    // The timer stands in for the async work; its tick clears busy and sets finished.
    // First call arms the `running` binding (change-handler pass), the second ticks.
    mock_elapsed_time(tick);
    mock_elapsed_time(tick);
    assert!(!app24.get_busy());
    assert!(app24.get_finished());
    // Enabled again: a new send is processed.
    send.mock_single_click(PointerEventButton::Left);
    assert_eq!(app24.get_processed(), 2);
    mock_elapsed_time(tick);
    mock_elapsed_time(tick);
    assert!(!app24.get_busy());
    assert!(app24.get_finished());
}
