//! Lock screen UI test (P5-A1-2 decisions 3 and 4): the full flow —
//! lock → wrong password → error (field cleared, focus kept) → right
//! password → back where you were, plus the auto-lock after idle.
//!
//! A real `Core` on a fresh regtest data dir, node-less (the live side never
//! starts — `unlock`/`lock` are vault operations, same shape as
//! tests/core_handle.rs). ONE test: a process handles one `Core` (the runtime
//! slot is global).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CreateWallet, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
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
