//! Lock screen UI test (P5-A1-2 decisions 3 and 4): the full flow —
//! lock → wrong password → error (field cleared, focus kept) → right
//! password → back where you were, plus the auto-lock after idle.
//!
//! P5-FX-007 (Fable 007) adds four: auto-lock counts REAL input only —
//! a warning flush every 500 ms must not postpone it, while typing into
//! the Send amount field does; and toasts can't block each other — a
//! newer toast replaces a sticky one, and identical consecutive warnings
//! collapse to one.
//!
//! `Core` tests run one at a time on a fresh regtest data dir, node-less
//! (the live side never starts — `unlock`/`lock` are vault operations,
//! same shape as tests/core_handle.rs); the process-wide runtime slot is
//! released with `handle.stop()` at the end of each.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CoreWarning, CreateWallet, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, Toast, ToastKind};
use slint::ComponentHandle;
use slint::SharedString;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password for this test's wallet (a test constant, never printed).
const WORD: &str = "ui-lock-vault";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-{tag}-{}-{nanos}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    }
}

/// Drain the VM's pending `Core` results until `pred` holds (or the deadline).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Dispatch one key through the window (the testing backend has no real
/// keyboard — the documented path is `window().dispatch_event(KeyPressed)`).
fn key(app: &Rc<rl_gui::App>, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// Put focus in the password field the way a user does: under the testing
/// backend the VM's nested `focus()` call drops window focus (Slint 1.18.1),
/// so the test presses Tab until the field holds it. On the lock screen the
/// tab cycle is only the screen scope and the field — at most two tabs from
/// any state.
fn tab_to_lock_field(app: &Rc<rl_gui::App>) {
    for _ in 0..4 {
        if app.get_lock_field_focused() {
            return;
        }
        key(app, Key::Tab);
    }
}

#[test]
fn lock_flow_wrong_then_right_password_and_auto_lock() {
    init_no_event_loop();

    // 1. A wallet with a known vault password on a fresh regtest dir. A fake
    //    endpoint: regtest has no embedded seeds, so `LiveDriver::start` needs
    //    a non-empty connect list. Nothing dials it — no startup/pump threads.
    let dir = temp_dir("ui-lock");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "ui-lock".to_owned(),
                password: SecretString::new(WORD.to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let res = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("create result arrives");
    assert!(res.is_ok(), "create_wallet: {res:?}");

    // `create_wallet` materializes the wallet already unlocked; lock it so the
    // flow starts from the locked state.
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| rt.block_on(core.lock()),
        move |res| {
            let _ = tx.send(res);
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(30))
            .expect("lock result arrives")
            .is_ok()
    );

    // 2. The app + VM start on Home — the route we must return to after unlock.
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_millis(120), // the auto-lock idle limit for this test
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    // 3. Manual lock: the lock screen shows and the VM points window focus at
    //    the password field (the test then re-enters the field through Tab —
    //    the testing backend drops the nested focus call, see
    //    `tab_to_lock_field`).
    {
        let mut v = vm.lock().expect("vm lock");
        v.show_lock();
    }
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    tab_to_lock_field(&app);
    assert!(
        app.get_lock_field_focused(),
        "focus is in the password field"
    );

    // 4. Wrong password: type it, click Unlock (pointer path).
    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the password field");
    pw.set_accessible_value("definitely-wrong");
    let unlock = ElementHandle::find_by_accessible_label(app.as_ref(), "Unlock")
        .next()
        .expect("the Unlock button");
    unlock.mock_single_click(PointerEventButton::Left);

    pump_until(&vm, |v| !v.unlock_in_flight());
    assert_eq!(
        app.global::<rl_gui::Lock>().get_error().as_str(),
        "Wrong password"
    );
    assert_eq!(
        app.global::<rl_gui::Lock>().get_password().as_str(),
        "",
        "a wrong password clears the field"
    );
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    // The error path re-asked the app to focus the field; under the testing
    // backend that dropped window focus, so step 5 re-enters the field with
    // Tab first (the VM's intent — "focus stays in the field" — is what the
    // recipe simulates).

    // 5. Right password via the keyboard: the field holds focus, so its
    //    Return KeyBinding fires the Unlock.
    tab_to_lock_field(&app);
    pw.set_accessible_value(WORD);
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    pump_until(&vm, |v| !v.unlock_in_flight());
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "unlock returns to where you were"
    );
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.is_unlocked());
        assert_eq!(v.route(), Screen::Home);
    }

    // 6. Auto-lock: idle past the 120 ms limit → Core::lock → the lock screen.
    std::thread::sleep(Duration::from_millis(200));
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_auto_lock_tick();
    }
    pump_until(&vm, |v| v.route() == Screen::Lock);
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    tab_to_lock_field(&app);
    assert!(
        app.get_lock_field_focused(),
        "the re-locked field gets focus"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A node-less `Core` with a wallet that is created (→ unlocked), explicitly
/// locked, then unlocked THROUGH THE VM (the one real user action). Returns
/// the wired app + VM sitting on Home in the unlocked state, ready to go
/// idle. The caller owns the handle and must `stop()` it (the process-wide
/// runtime slot).
fn unlocked_wallet(
    auto_lock: Duration,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, CoreHandle, PathBuf) {
    let dir = temp_dir("ui-lock-fx007");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // Create (the wallet comes up unlocked) then lock it explicitly so the
    // VM's unlock is a real round trip (same shape as the flow test above).
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "ui-lock".to_owned(),
                password: SecretString::new(WORD.to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(60))
            .expect("create result arrives")
            .is_ok(),
        "create_wallet succeeds"
    );
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| rt.block_on(core.lock()),
        move |res| {
            let _ = tx.send(res);
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(30))
            .expect("lock result arrives")
            .is_ok()
    );

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        auto_lock,
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);

    // Unlock through the VM — a genuine user action (it may reset the
    // clock; the callers start their idle clocks after this returns).
    app.global::<rl_gui::Lock>()
        .set_password(SharedString::from(WORD));
    {
        let mut v = vm.lock().expect("vm lock");
        v.request_unlock();
    }
    pump_until(&vm, |v| v.is_unlocked());
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    (app, vm, handle, dir)
}

/// P5-FX-007 (Fable 007): a warning flush every 500 ms must NOT postpone
/// the auto-lock. Before the fix `push_toast` (and every toast's
/// auto-dismiss) called `note_activity`, so a recurring warning reset the
/// idle clock twice a second and the wallet never locked; now a toast is
/// not input and the 1 s limit still fires.
#[test]
fn warning_flushes_do_not_postpone_auto_lock() {
    init_no_event_loop();

    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(1));

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(5);
    loop {
        let mut v = vm.lock().expect("vm lock");
        v.handle_flush(&UiFlush {
            warnings: vec![CoreWarning::Message("watch out".to_owned())],
            ..Default::default()
        });
        v.on_auto_lock_tick();
        let locked = v.route() == Screen::Lock;
        drop(v);
        if locked {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recurring warnings kept the wallet unlocked past 5 s"
        );
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.is_unlocked(), "the Core is locked too");
    }

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P5-FX-007 (Fable 007): typing in the Send amount field at limit−1 s
/// postpones the lock by exactly one interval. The field's VM handler
/// lives in vm/send.rs, so the real-input signal here is the window's
/// `send-amount-mirror` change hook (its `changed` handler runs in the
/// update pass). Before the fix no input path counted this edit, so the
/// 2 s limit fired regardless.
#[test]
fn typing_in_send_amount_postpones_auto_lock() {
    init_no_event_loop();

    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(2));

    // Navigate the way the user does (a user click — it resets the clock);
    // that reset is the idle clock for this test.
    let t0 = Instant::now();
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::Send);
    }
    assert_eq!(app.get_route_mirror(), Screen::Send.discriminant());

    // Idle for 1 s (limit − 1 s), then type into the amount field through
    // its accessible element.
    while t0.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let amt = ElementHandle::find_by_accessible_label(app.as_ref(), "Amount (RTM)")
        .next()
        .expect("the amount field");
    amt.set_accessible_value("1");
    slint::platform::update_timers_and_animations();
    // The mirror re-evaluates and its `changed` handler fires inside the
    // update pass (ChangeTracker::run_change_handlers): the real-input
    // signal lands in the VM's idle clock here.
    let _ = app.get_send_amount_mirror();
    slint::platform::update_timers_and_animations();

    // 0.2 s past the original limit: still unlocked — the keystroke
    // postponed the interval instead of the lock firing anyway.
    let recheck = t0 + Duration::from_millis(2200);
    while Instant::now() < recheck {
        {
            let mut v = vm.lock().expect("vm lock");
            v.on_auto_lock_tick();
        }
        assert_ne!(
            app.get_route_mirror(),
            Screen::Lock.discriminant(),
            "locked before the postponed interval elapsed"
        );
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(100));
    }

    // The postponed interval has now elapsed: it locks (postponed, not
    // disabled — a further 1 s of idle still counts).
    let lock_by = t0 + Duration::from_millis(3800);
    while Instant::now() < lock_by {
        {
            let mut v = vm.lock().expect("vm lock");
            v.on_auto_lock_tick();
        }
        slint::platform::update_timers_and_animations();
        if app.get_route_mirror() == Screen::Lock.discriminant() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the postponed interval still ends in a lock"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P5-FX-007 (Fable 007): a newer toast replaces an on-screen sticky one —
/// before the fix the sticky toast held the screen (its dwell ran to
/// i32::MAX) and every later toast queued behind it until Escape.
#[test]
fn success_toast_replaces_sticky_toast() {
    init_no_event_loop();

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO, // auto-lock out of scope: this test drives toasts
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);

    // A sticky toast (an Electrum/P2P disagreement) holds the screen.
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(Toast {
            kind: ToastKind::Error,
            message: "Electrum and P2P disagreed".to_owned(),
            sticky: true,
        });
    }
    slint::platform::update_timers_and_animations();
    assert!(app.get_toast_visible());
    assert_eq!(
        app.get_toast_message().as_str(),
        "Electrum and P2P disagreed"
    );
    assert_eq!(
        app.get_toast_ticks(),
        i32::MAX,
        "a sticky toast runs forever"
    );

    // A newer toast replaces it — no Escape pressed anywhere.
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(Toast {
            kind: ToastKind::Success,
            message: "Sent".to_owned(),
            sticky: false,
        });
    }
    slint::platform::update_timers_and_animations();
    assert!(app.get_toast_visible(), "the replacement is on screen");
    assert_eq!(
        app.get_toast_message().as_str(),
        "Sent",
        "the success toast replaced the sticky one without an Escape"
    );
    assert_eq!(
        app.get_toast_ticks(),
        20,
        "the replacement gets its normal dwell"
    );
}

/// P5-FX-007 (Fable 007): identical consecutive warnings collapse to ONE
/// toast — before the fix all 10 queued, so dismissing the first still
/// left nine more on screen.
#[test]
fn identical_warnings_collapse_to_one_toast() {
    init_no_event_loop();

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);

    for _ in 0..10 {
        let mut v = vm.lock().expect("vm lock");
        v.handle_flush(&UiFlush {
            warnings: vec![CoreWarning::Message("Low peers (1)".to_owned())],
            ..Default::default()
        });
        drop(v);
        slint::platform::update_timers_and_animations();
    }
    assert!(app.get_toast_visible(), "one warning toast is on screen");
    assert_eq!(app.get_toast_message().as_str(), "Low peers (1)");

    // Dismiss it: the duplicates collapsed, so the queue is empty and the
    // screen clears (pre-fix: nine more were queued behind it).
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_toast_dismissed();
    }
    slint::platform::update_timers_and_animations();
    assert!(
        !app.get_toast_visible(),
        "identical consecutive warnings collapse to one toast"
    );
}
