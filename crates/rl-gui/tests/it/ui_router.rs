//! Router + toasts UI tests (P5-A1-2 decisions 1 and 4): forward/back by
//! keyboard, no screen without a way back, a toast appears and clears after
//! its 4 s dwell, sticky toasts survive the dwell until Escape dismisses them.
//!
//! No network: the VM runs with a `None` handle (no `Core`); the real KitToast
//! timer drives dismissal through `mock_elapsed_time` (one tick = Theme.m-normal
//! = 200 ms, 20 ticks = 4 s). Each test owns its platform (thread-local).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
use rl_core::api::CoreWarning;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, Toast, ToastKind};
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};

/// Step the clock until `pred` holds (or the cap). One `mock_elapsed_time`
/// call advances the KitToast dwell by at most one tick (arming is
/// off-by-one: the first call after the timer starts only arms it — see
/// tests/ui_components.rs `kit_toast_show_tick_and_dismiss`), so a 20-tick
/// dwell needs 21+ one-tick steps; a queue promotion re-arms the timer
/// mid-loop, which is exactly why this steps to a condition instead of a
/// fixed duration.
fn tick_until(pred: impl Fn() -> bool) {
    for _ in 0..80 {
        if pred() {
            return;
        }
        mock_elapsed_time(Duration::from_millis(200));
    }
    panic!("tick_until: the toast state did not settle within 80 ticks");
}

/// A fresh app + VM rooted at `initial`, wired (globals → VM).
fn setup(initial: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips in these tests
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

fn escape(app: &Rc<rl_gui::App>) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

#[test]
fn forward_and_back_by_keyboard() {
    let (app, vm) = setup(Screen::OnboardingCreate);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingCreate.discriminant()
    );
    assert!(!app.get_can_go_back_mirror());

    // Escape at the root: a no-op (nothing to pop, no toast on screen).
    escape(&app);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingCreate.discriminant()
    );

    // Forward (a screen's own action), then Escape twice brings us home.
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::Home);
    }
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(app.get_can_go_back_mirror());

    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::Activity);
    }
    assert_eq!(app.get_route_mirror(), Screen::Activity.discriminant());

    escape(&app);
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    escape(&app);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingCreate.discriminant()
    );
    assert!(!app.get_can_go_back_mirror());
}

#[test]
fn every_screen_is_reachable_and_escapable() {
    // Decision 1: no screen without a way back. The lock screen is excluded —
    // it is an overlay whose only exit is a correct unlock (tests/ui_lock.rs).
    let (app, vm) = setup(Screen::OnboardingCreate);
    for s in Screen::ALL {
        if s == Screen::Lock {
            continue;
        }
        {
            let mut v = vm.lock().expect("vm lock");
            v.navigate(s);
        }
        assert_eq!(app.get_route_mirror(), s.discriminant(), "{s:?}");
        assert!(app.get_can_go_back_mirror(), "{s:?}");
        escape(&app);
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingCreate.discriminant(),
            "{s:?}: Escape returns to the root"
        );
    }
}

#[test]
fn toast_appears_and_clears_after_4s() {
    let (app, vm) = setup(Screen::Home);
    assert!(!app.get_toast_visible());

    // Two toasts queued: one visible at a time, the second waits.
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(Toast {
            kind: ToastKind::Info,
            message: "Copied".into(),
            sticky: false,
        });
        v.push_toast(Toast {
            kind: ToastKind::Success,
            message: "Sent".into(),
            sticky: false,
        });
    }
    assert!(app.get_toast_visible());
    assert_eq!(app.get_toast_message().as_str(), "Copied");

    // The first toast's 20 ticks run out (one per clock step); the VM
    // dismisses it and the queued second toast takes over.
    tick_until(|| app.get_toast_message().as_str() == "Sent");
    assert_eq!(app.get_toast_message().as_str(), "Sent");
    assert!(app.get_toast_visible());

    // ...and the queue runs dry: the chip hides.
    tick_until(|| !app.get_toast_visible());
    assert!(
        !app.get_toast_visible(),
        "the queue is empty and the chip is hidden"
    );
}

#[test]
fn sticky_error_survives_4s_and_escape_dismisses_it() {
    let (app, vm) = setup(Screen::Home);
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(vm::warning_toast(&CoreWarning::ElectrumDisagreement(
            "electrum vs p2p mismatch".to_owned(),
        )));
    }
    assert!(app.get_toast_visible());
    assert_eq!(app.get_toast_message().as_str(), "electrum vs p2p mismatch");

    // 25 one-tick steps ≈ the 4 s dwell: the sticky toast outlives them all
    // (its counter runs on i32::MAX ticks — only Escape clears it; P6-X24:
    // a newer toast waits behind it).
    for _ in 0..25 {
        mock_elapsed_time(Duration::from_millis(200));
    }
    assert!(
        app.get_toast_visible(),
        "a sticky toast outlives its 4 s dwell"
    );
    assert_eq!(app.get_toast_message().as_str(), "electrum vs p2p mismatch");

    // Escape dismisses the sticky toast (decision 2: sticky UNTIL dismissed).
    escape(&app);
    assert!(!app.get_toast_visible());
    // And the route did not move (Home is the root — nothing to pop).
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
}

#[test]
fn escape_dismisses_the_toast_before_popping() {
    // Priority order (AppVm::escape): a toast on screen is dismissed first;
    // a second Escape only then pops the stack.
    let (app, vm) = setup(Screen::OnboardingCreate);
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::Home);
        v.push_toast(Toast {
            kind: ToastKind::Info,
            message: "Copied".into(),
            sticky: false,
        });
    }
    assert!(app.get_toast_visible());

    escape(&app);
    assert!(!app.get_toast_visible());
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "no pop on the first Escape"
    );

    escape(&app);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingCreate.discriminant()
    );
}
