//! Lock screen UI test (P5-A1-2 decisions 3 and 4): the full flow —
//! lock → wrong password → error (field cleared, focus kept) → right
//! password → back where you were, plus the auto-lock after idle.
//!
//! P5-FX-007 (Fable 007) adds four: auto-lock counts REAL input only —
//! a warning flush every 500 ms must not postpone it, while typing into
//! the Send amount field does; and identical consecutive warnings
//! collapse to one. (Its fourth, a newer toast replacing a sticky one, is
//! reversed by P6-X24: a sticky toast stays until Escape and the newer
//! toast waits behind it.)
//!
//! P6-V19a adds the two-step rule: the code box, Core's answers, the
//! waits (Core's code wait, the delay after five wrong passwords), the
//! resume lock and the fit at 480x360 / 1024x700.
//!
//! `Core` tests run one at a time on a fresh regtest data dir, node-less
//! (the live side never starts — `unlock`/`lock` are vault operations,
//! same shape as tests/core_handle.rs); the process-wide runtime slot is
//! released with `handle.stop()` at the end of each.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::StopOnDrop;
use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{Balances, CoreConfig, CoreWarning, CreateWallet, SecretString, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, SendVm};
use rl_gui::vm::{self, AppVm, Toast, ToastKind};
use slint::ComponentHandle;
use slint::Model;
use slint::SharedString;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password for this test's wallet (a test constant, never printed).
const WORD: &str = "Ul4!kVq9#wPz";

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
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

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
    steady_autolock(&app, &vm);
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
        steady_tick(&mut v);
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
    steady_autolock(&app, &vm);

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
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(5);
    loop {
        let mut v = vm.lock().expect("vm lock");
        v.handle_flush(&UiFlush {
            warnings: vec![CoreWarning::Message("watch out".to_owned())],
            ..Default::default()
        });
        steady_tick(&mut v);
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

/// P6-V10 (finding 011 card 1): the top strip's lock button. Unlocked, a
/// click locks AT ONCE through the same path as the idle timer (one
/// `Core::lock`, then the lock screen) — no confirm; the secret globals are
/// cleared (the `show_lock` wipe); the Core itself reports locked; and the
/// strip (Home + lock) is gone on the lock screen.
#[test]
fn lock_button_locks_at_once_through_the_core() {
    init_no_event_loop();
    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(3600));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let requests_before = vm.lock().expect("vm lock").core_lock_requests();
    // A secret the lock must wipe (the review-sheet password global).
    app.global::<rl_gui::SendReview>()
        .set_password(SharedString::from("pw-test"));

    let lock_btn = ElementHandle::find_by_accessible_label(app.as_ref(), "Lock wallet")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
        .expect("the open-padlock button while unlocked");
    lock_btn.mock_single_click(PointerEventButton::Left);
    pump_until(&vm, |v| v.route() == Screen::Lock);

    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.is_unlocked(), "the VM is locked");
        assert_eq!(
            v.core_lock_requests() - requests_before,
            1,
            "one Core::lock for one click"
        );
    }
    assert_eq!(
        app.global::<rl_gui::SendReview>().get_password().as_str(),
        "",
        "the secret globals are wiped"
    );
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, _rt| core.wallet_status().unlocked,
        move |res| {
            let _ = tx.send(res);
        },
    );
    let unlocked = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("status arrives");
    assert!(
        matches!(unlocked, Ok(false)),
        "the Core reports locked: {unlocked:?}"
    );
    for label in ["Lock wallet", "Wallet locked", "Home"] {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role()
                    == Some(i_slint_backend_testing::AccessibleRole::Button))
                .is_none(),
            "no {label:?} button on the lock screen (the strip is hidden)"
        );
    }

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P5-FX-007 (Fable 007): typing in the Send amount field at limit−1 s
/// postpones the lock by exactly one interval. P6-V34 (finding 063): the
/// signal is the kit amount input's edit hook (the window's old
/// `send-amount-mirror` change hook also counted app writes, so it went).
#[test]
fn typing_in_send_amount_postpones_auto_lock() {
    init_no_event_loop();

    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(2));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

    // P6-W19: find the amount field BEFORE the idle clock starts. The
    // search sees only the screen on show, and on the Send screen it
    // took 0.6-0.9 s at load 11-13 in the debug build. Inside the timed
    // window it moved the keystroke from limit − 1 s to about the limit,
    // so the postponed lock fell past the 3.8 s bound. So: open Send,
    // find the field, go back Home. Every screen is always built
    // (app.slint hides the others), so the handle stays valid.
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::Send);
    }
    let amt = ElementHandle::find_by_accessible_label(app.as_ref(), "Amount (RTM)")
        .next()
        .expect("the amount field");
    {
        let mut v = vm.lock().expect("vm lock");
        v.nav_to(Screen::Home);
    }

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
    // P6-V34 (finding 063): the kit input's own edit hook (typing, paste,
    // the headless set-value action) is the real-input signal now — the
    // signal lands in the VM's idle clock here, with no window mirror.
    amt.set_accessible_value("1");
    slint::platform::update_timers_and_animations();

    // 0.2 s past the original limit: still unlocked — the keystroke
    // postponed the interval instead of the lock firing anyway.
    let recheck = t0 + Duration::from_millis(2200);
    while Instant::now() < recheck {
        let requests = {
            let mut v = vm.lock().expect("vm lock");
            steady_tick(&mut v);
            v.core_lock_requests()
        };
        // P6-V34: the request count, not only the screen — the lock screen
        // waits for the Core round trip, which could hide a lock that fired.
        assert_eq!(
            requests, 0,
            "the auto-lock fired before the postponed interval"
        );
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
            steady_tick(&mut v);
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

/// P6-W26: a wall clock that moves only with the monotonic clock. On 11-24
/// WSL's monotonic clock ran ~6.5% slow (dmesg: "Adjusting tsc more than
/// 11%") and the kernel stepped the wall clock forward to keep up. The idle
/// check locks when EITHER clock reaches the limit (P6-F006 item 5: the wall
/// clock catches a suspend), so a step inside a 1-3 s window locked early and
/// these tests failed for a reason that is not theirs. They time the idle
/// limit; the suspend path has its own chosen-instant tests through
/// `on_auto_lock_tick_at`, so here both clocks advance together. A forward
/// step between the base and an activity stamp only makes the wall reading
/// smaller, so the monotonic reading decides.
fn steady_wall() -> SystemTime {
    thread_local! {
        static BASE: (Instant, SystemTime) = (Instant::now(), SystemTime::now());
    }
    BASE.with(|&(m0, w0)| w0 + Instant::now().saturating_duration_since(m0))
}

/// P6-W26: one idle tick at the steady clock pair (see [`steady_wall`]).
fn steady_tick(v: &mut AppVm) {
    v.on_auto_lock_tick_at(Instant::now(), steady_wall());
}

/// P6-W26: the window's own auto-lock timer (`AutoLock.tick`, every
/// `Theme.m-normal`) ticks at the steady clock pair too: this replaces the
/// handler `vm::wire` installed, which reads the real wall clock.
fn steady_autolock(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>) {
    // P6-W29: fix the steady base NOW, before the unlock and every later
    // activity stamp. A base taken at the first tick could come after a
    // stamp, and a wall step between the two would then ADD to the wall
    // reading (see [`steady_wall`]: only a step after the base is harmless).
    let _ = steady_wall();
    let v = vm.clone();
    app.global::<rl_gui::AutoLock>().on_tick(move || {
        let mut guard = v.lock().unwrap_or_else(|p| p.into_inner());
        steady_tick(&mut guard);
    });
}

/// P6-V34: tick the idle clock (and the UI timers) until `until`; true as
/// soon as the auto-lock fired. It reads the VM's `Core::lock` request count
/// (bumped the moment the idle limit is reached), not the lock screen, which
/// waits for the Core round trip and would blur the timing. The wallets here
/// are unlocked through the VM and locked by nothing else, so any request is
/// the auto-lock's.
fn idle_until(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, until: Instant) -> bool {
    loop {
        let mut v = vm.lock().expect("vm lock");
        steady_tick(&mut v);
        let fired = v.core_lock_requests() > 0;
        drop(v);
        slint::platform::update_timers_and_animations();
        if fired || app.get_route_mirror() == Screen::Lock.discriminant() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// P6-V34: one real key press (Shift: no field or shortcut reacts to it) —
/// the window's key hook counts it, so the idle clock starts here.
fn user_key_press(app: &Rc<rl_gui::App>) {
    key(app, Key::Shift);
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    slint::platform::update_timers_and_animations();
}

fn balance(sats: u64) -> UiFlush {
    UiFlush {
        balances: Some(Balances {
            confirmed_sats: sats,
            unconfirmed_sats: 0,
            future_locked_sats: 0,
            maturing_sats: 0,
        }),
        ..Default::default()
    }
}

/// P6-V34 (finding 063 gap 1): with Send all on, a balance flush rewrites the
/// read-only amount box (`send::sync` pushes the new after-fee amount). That
/// is an app write, not input: before the fix the window's amount mirror
/// called `AutoLock.activity()` on it, so a wallet receiving payouts never
/// locked. Now the 3 s limit still fires on time.
#[test]
fn send_all_balance_flush_does_not_postpone_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(3));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let send_vm = Arc::new(Mutex::new(SendVm::new(Chain::Regtest)));
    vm.lock().expect("vm lock").set_send_vm(send_vm.clone());
    send::wire(&app, &send_vm);
    vm.lock().expect("vm lock").navigate(Screen::Send);
    vm.lock()
        .expect("vm lock")
        .handle_flush(&balance(500_000_000));
    slint::platform::update_timers_and_animations();

    // The user turns Send all on (the real switch), then Core's sweep
    // preview lands and the box shows the after-fee amount.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Send all")
        .next()
        .expect("the Send all switch")
        .mock_single_click(PointerEventButton::Left);
    assert!(app.global::<rl_gui::SendForm>().get_max(), "Send all is on");
    {
        let mut s = send_vm.lock().expect("send vm lock");
        s.begin_sweep_preview();
        s.apply_sweep_preview(3_840, 499_996_160);
        send::sync(&app, &mut s);
    }
    slint::platform::update_timers_and_animations();
    let shown = app.global::<rl_gui::SendForm>().get_amount_value();
    assert!(!shown.is_empty(), "the box shows the sweep amount");

    // The user's last input; then nobody touches the window.
    user_key_press(&app);
    let t0 = Instant::now();
    assert!(
        !idle_until(&app, &vm, t0 + Duration::from_millis(2200)),
        "locked before the limit"
    );

    // A payment arrives just before the limit: the flush rewrites the box.
    vm.lock()
        .expect("vm lock")
        .handle_flush(&balance(600_000_000));
    slint::platform::update_timers_and_animations();
    assert_ne!(
        app.global::<rl_gui::SendForm>().get_amount_value(),
        shown,
        "the flush rewrote the amount box"
    );

    // It still locks at the limit (3 s, plus tick slack; a restarted clock
    // would hold until 5.2 s) — the app's own write did not count.
    assert!(
        idle_until(&app, &vm, t0 + Duration::from_millis(3600)),
        "a balance flush into Send all's amount postponed the auto-lock"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V34 (finding 063 gap 2): reading with the mouse wheel is use. The test
/// scrolls the About page (it overflows the 480x360 minimum window; a
/// node-less wallet's Activity list is empty and has nothing to scroll)
/// every 250 ms through a 1 s limit for 3.5 s — the scaled-down shape of
/// "every 10 s through a 1-minute limit". Before the fix a wheel event never
/// reached an activity hook and the wallet locked after 1 s.
///
/// P6-W29: it ticks at the steady clock pair ([`steady_tick`], P6-W26's
/// shape): under load WSL steps the wall clock forward, and a step inside
/// the 1 s window locked it mid-scroll ("1416 ms in", once "103 ms in").
/// A key press right before the first scroll starts the idle clock.
#[test]
fn wheel_scrolling_postpones_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(1));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    vm.lock().expect("vm lock").navigate(Screen::About);
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "AboutScreen::about-flick")
        .next()
        .expect("the About page's Flickable");
    let (p, s) = (flick.absolute_position(), flick.size());
    let over = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);

    // P6-W29: one real key press is the last input before the scrolls; the
    // idle clock starts here. The About navigation noted activity too, but
    // under load the page's first render (above) took ~1 s of the 1 s
    // limit. P6-W19's typing test shape: every wait is a bounded wait that
    // checks its condition on each poll — sleeps only as poll intervals,
    // never a fixed duration.
    user_key_press(&app);
    let t0 = Instant::now();
    let mut down = true;
    while Instant::now() < t0 + Duration::from_millis(3500) {
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over,
            delta_x: 0.0,
            delta_y: if down { -60.0 } else { 60.0 },
        });
        down = !down;
        // A 250 ms idle phase: wait on its condition — still unlocked —
        // until the phase elapses; the next scroll lands well inside the
        // 1 s limit.
        let phase_end = Instant::now() + Duration::from_millis(250);
        while Instant::now() < phase_end {
            let requests = {
                let mut v = vm.lock().expect("vm lock");
                steady_tick(&mut v);
                v.core_lock_requests()
            };
            assert_eq!(
                requests,
                0,
                "locked while the user was scrolling ({} ms in)",
                t0.elapsed().as_millis()
            );
            assert_ne!(
                app.get_route_mirror(),
                Screen::Lock.discriminant(),
                "locked while the user was scrolling ({} ms in)",
                t0.elapsed().as_millis()
            );
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Scrolling stops: wait on the condition — the lock — until the bound
    // (the limit plus tick slack, as before).
    let lock_by = Instant::now() + Duration::from_millis(2000);
    let mut locked = false;
    while Instant::now() < lock_by {
        let requests = {
            let mut v = vm.lock().expect("vm lock");
            steady_tick(&mut v);
            v.core_lock_requests()
        };
        if requests > 0 || app.get_route_mirror() == Screen::Lock.discriminant() {
            locked = true;
            break;
        }
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(locked, "idle after the last scroll still locks");
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V34 (finding 063 must-not-change): a toast and an app-driven route
/// change (the app writes the router, as a pump result does) at 1.2 s are not
/// input — the 2 s limit still fires on time (counted, they would hold it to
/// 3.2 s).
#[test]
fn toast_and_app_navigation_do_not_postpone_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(2));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    user_key_press(&app);
    let t0 = Instant::now();
    assert!(!idle_until(&app, &vm, t0 + Duration::from_millis(1200)));
    vm.lock().expect("vm lock").push_toast(Toast {
        kind: ToastKind::Success,
        message: "Payment received".to_owned(),
        sticky: false,
    });
    app.global::<rl_gui::Router>()
        .set_route(Screen::About.discriminant());
    slint::platform::update_timers_and_animations();
    assert!(
        idle_until(&app, &vm, t0 + Duration::from_millis(2600)),
        "a toast or an app navigation postponed the auto-lock"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X24 (delta a5F7): a sticky toast is one the user must read, so it
/// stays until Escape: a newer toast waits behind it, then shows with its
/// normal 4 s dwell. (P5-FX-007 had the newer toast replace the sticky one,
/// so a wallet-file-changed warning went with the next "Few peers" line.)
/// Red before: "Sent" replaced the sticky toast without an Escape.
#[test]
fn a_newer_toast_waits_behind_a_sticky_toast_until_escape() {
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
    steady_autolock(&app, &vm);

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

    // A newer toast waits behind it: the sticky one stays on screen.
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(Toast {
            kind: ToastKind::Success,
            message: "Sent".to_owned(),
            sticky: false,
        });
    }
    slint::platform::update_timers_and_animations();
    assert_eq!(
        app.get_toast_message().as_str(),
        "Electrum and P2P disagreed",
        "the sticky toast stays; the newer one waits"
    );
    assert_eq!(app.get_toast_ticks(), i32::MAX);

    // Escape (a real key press) dismisses it; the newer toast shows with
    // its normal dwell.
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    slint::platform::update_timers_and_animations();
    assert!(app.get_toast_visible(), "the waiting toast is on screen");
    assert_eq!(app.get_toast_message().as_str(), "Sent");
    assert_eq!(
        app.get_toast_ticks(),
        20,
        "the waiting toast's normal dwell"
    );
}

/// P6-X54 (a5 Fable F3 / Gemini F4): one click on the chip closes any
/// toast, a sticky one included, and the next toast shows. Escape still
/// works (the test above). Red before: the chip had no TouchArea, the click
/// went through to the screen and the sticky toast stayed.
#[test]
fn a_click_on_a_sticky_toast_closes_it_and_the_next_one_shows() {
    use i_slint_backend_testing::{AccessibleRole, ElementRoot};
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
    steady_autolock(&app, &vm);

    let changed = vm::wallet_file_changed_toast();
    {
        let mut v = vm.lock().expect("vm lock");
        v.push_toast(changed.clone());
        v.push_toast(Toast {
            kind: ToastKind::Info,
            message: "Copied".to_owned(),
            sticky: false,
        });
    }
    slint::platform::update_timers_and_animations();
    assert_eq!(app.get_toast_message().as_str(), changed.message);
    assert_eq!(app.get_toast_ticks(), i32::MAX, "the sticky toast holds");

    let chip = |message: &str| {
        let m = message.to_owned();
        app.root_element()
            .query_descendants()
            .match_predicate(move |e| {
                e.accessible_role() == Some(AccessibleRole::ContentInfo)
                    && e.accessible_label().is_some_and(|l| l.as_str() == m)
            })
            .find_first()
    };
    let sticky_chip = chip(&changed.message).expect("the sticky chip shows");
    crate::support::input::click(app.as_ref(), &sticky_chip);
    slint::platform::update_timers_and_animations();
    assert!(app.get_toast_visible(), "the waiting toast is on screen");
    assert_eq!(
        app.get_toast_message().as_str(),
        "Copied",
        "the click closed the sticky toast and the next one shows"
    );
    assert_eq!(app.get_toast_ticks(), 20, "with its normal dwell");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the click went to the chip, not the screen under it"
    );
    assert!(chip(&changed.message).is_none(), "the sticky chip is gone");

    // An ordinary toast closes on a click too; then nothing shows.
    let plain_chip = chip("Copied").expect("the plain chip shows");
    crate::support::input::click(app.as_ref(), &plain_chip);
    slint::platform::update_timers_and_animations();
    assert!(!app.get_toast_visible(), "no toast left");
    assert!(chip("Copied").is_none(), "the plain chip is gone");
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
    steady_autolock(&app, &vm);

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

/// P5-FX-014 (Fable 014): the lock clears every secret-bearing Slint global
/// through ONE function — the onboarding-create words model, the restore
/// words + passphrase fields, the import WIF field (its reveal toggle goes
/// back to masked) and the `SendReview` password. No Core is involved: the
/// globals hold the secrets, the lock wipes them.
#[test]
fn lock_clears_every_secret_global() {
    init_no_event_loop();

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingCreate,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    steady_autolock(&app, &vm);

    // Seed the four secret-bearing globals the lock must clear.
    // 1. The onboarding-create words model (a real create result on a BIP39
    //    test vector — no node needed).
    {
        let mut v = vm.lock().expect("vm lock");
        let _ = v.onboarding_create_mut().apply_create(Ok(WalletInfo {
            name: "lock-clear".into(),
            created_at: 0,
            words: Some(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
            ),
            xpub: Some("xprv-test".into()),
            warnings: Vec::new(),
        }));
        v.start(); // rebuilds the words model from the VM's zeroized copy
    }
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_words().row_count(),
        12,
        "the create-words model is populated before the lock"
    );
    // 2. The restore words + passphrase fields (the typed phrase + the vault
    //    passphrase for the restore).
    let restore_words = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    app.global::<rl_gui::OnboardingRestore>()
        .set_words(SharedString::from(restore_words));
    app.global::<rl_gui::OnboardingRestore>()
        .set_passphrase(SharedString::from("pp-test"));
    {
        let mut v = vm.lock().expect("vm lock");
        // Mirror the words into the VM too (the lock wipes both sides).
        v.words_edited(restore_words);
        let _ = v.pump_results();
    }
    assert!(
        !app.global::<rl_gui::OnboardingRestore>()
            .get_words()
            .as_str()
            .is_empty()
    );
    // 3. The import WIF field — revealed (unmasked) so the toggle must flip
    //    back too.
    app.global::<rl_gui::OnboardingImport>()
        .set_wif(SharedString::from("cWifTest"));
    app.global::<rl_gui::OnboardingImport>()
        .set_wif_revealed(true);
    assert!(app.global::<rl_gui::OnboardingImport>().get_wif_revealed());
    // 4. The SendReview password (a confirmed send's vault password).
    app.global::<rl_gui::SendReview>()
        .set_password(SharedString::from("pw-test"));
    assert!(
        !app.global::<rl_gui::SendReview>()
            .get_password()
            .as_str()
            .is_empty()
    );

    // THE LOCK.
    {
        let mut v = vm.lock().expect("vm lock");
        v.show_lock();
    }
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());

    // All four are empty; the WIF toggle is masked again.
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_words().row_count(),
        0,
        "the create-words model cleared on lock"
    );
    let restore = app.global::<rl_gui::OnboardingRestore>();
    assert_eq!(restore.get_words().as_str(), "", "restore words cleared");
    assert_eq!(
        restore.get_passphrase().as_str(),
        "",
        "restore passphrase cleared"
    );
    let imp = app.global::<rl_gui::OnboardingImport>();
    assert_eq!(imp.get_wif().as_str(), "", "the WIF cleared on lock");
    assert!(!imp.get_wif_revealed(), "the WIF toggle is masked again");
    assert_eq!(
        app.global::<rl_gui::SendReview>().get_password().as_str(),
        "",
        "the SendReview password cleared"
    );
    // The VM mirrors are empty too (nothing a later submit can ride on).
    let v = vm.lock().expect("vm lock");
    assert!(v.onboarding_create().words().is_empty());
    assert_eq!(v.onboarding_restore().words_snapshot().as_str(), "");
}

/// P6-V01 (Fable 001 / 009): a password TYPED into the lock screen (key
/// events into the box), an unlock, then a lock again — the lock screen's
/// box is empty, no visible element exposes the old password, and undo/redo
/// cannot bring it back. Before P6-V01 the first keystroke detached the box
/// from `Lock.password`: the unlock cleared the global, the box kept the old
/// password (dots on the next lock screen, and a readable copy in the box's
/// accessible value).
#[test]
fn lock_box_is_empty_after_a_typed_unlock_then_lock() {
    use crate::support::input::{ctrl, press_key, type_append, type_into};
    use i_slint_backend_testing::ElementRoot;
    init_no_event_loop();

    let dir = temp_dir("ui-lock-v01");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // P6-G32-R F1: the guard frees the process-wide Core slot on a panic
    // too (the explicit `handle.stop()` at the end stays; it no-ops after).
    let _stop_guard = StopOnDrop::new(&handle);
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
            .is_ok()
    );

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    steady_autolock(&app, &vm);

    // Lock, then unlock by TYPING the password and clicking Unlock.
    {
        let mut v = vm.lock().expect("vm lock");
        v.show_lock();
    }
    pump_until(&vm, |v| v.route() == Screen::Lock);
    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the password field");
    type_into(app.as_ref(), &pw, WORD);
    assert_eq!(app.global::<rl_gui::Lock>().get_password().as_str(), WORD);
    let unlock = ElementHandle::find_by_accessible_label(app.as_ref(), "Unlock")
        .next()
        .expect("the Unlock button");
    crate::support::input::click(app.as_ref(), &unlock);
    pump_until(&vm, |v| v.is_unlocked());
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    // Lock again.
    {
        let mut v = vm.lock().expect("vm lock");
        v.show_lock();
    }
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());

    // No visible element carries the old password (value or label).
    let leaks: Vec<String> = app
        .root_element()
        .query_descendants()
        .find_all()
        .into_iter()
        .filter(|e| {
            e.accessible_value().is_some_and(|v| v.contains(WORD))
                || e.accessible_label().is_some_and(|l| l.contains(WORD))
        })
        .map(|e| format!("{:?}", e.accessible_label()))
        .collect();
    assert!(
        leaks.is_empty(),
        "elements still expose the password: {leaks:?}"
    );

    // Undo / redo in the box cannot bring the old password back.
    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the password field");
    crate::support::input::click(app.as_ref(), &pw);
    for _ in 0..4 {
        ctrl(app.as_ref(), "z");
    }
    for _ in 0..4 {
        ctrl(app.as_ref(), "y");
    }
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Shift.into(),
    });
    for _ in 0..4 {
        ctrl(app.as_ref(), "z");
    }
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    press_key(app.as_ref(), Key::End);
    assert_eq!(
        app.global::<rl_gui::Lock>().get_password().as_str(),
        "",
        "undo/redo restored nothing"
    );

    // The box is empty: one appended key is its whole text.
    type_append(app.as_ref(), &pw, "x");
    assert_eq!(
        app.global::<rl_gui::Lock>().get_password().as_str(),
        "x",
        "the lock screen's box held nothing of the old password"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// P6-V19a (lock-2fa spec §5 V19, findings 011 and 066): the lock screen
// follows the two-step rule — the code box, Core's answers, the waits, the
// resume lock, and boxes that are empty on every exit path. Clocks are
// driven through the VM's seams (`on_lock_tick`, `on_auto_lock_tick_at`)
// with chosen instants: no assert reads the wall clock.
// The boxes are checked with `is_empty()`: a failure never prints the
// password or a code.
// ---------------------------------------------------------------------------

/// Unix seconds now — only to pick the authenticator's time step (the
/// test's codes are derived from it; no assert compares times).
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The six digits an authenticator app shows for `step`.
fn code_at(key: &[u8], step: u64) -> SecretString {
    SecretString::new(format!("{:06}", rl_core::totp::hotp(key, step) % 1_000_000))
}

/// One `Core` call through the handle, waited for.
fn core_call<T: Send + 'static>(
    handle: &CoreHandle,
    f: impl FnOnce(&rl_core::api::Core, &tokio::runtime::Runtime) -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    handle.call(f, move |res| {
        let _ = tx.send(res);
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the Core answer arrives")
        .expect("the Core call runs")
}

/// A node-less `Core` with a password-only wallet, created then locked.
/// The caller owns the handle and must `stop()` it.
fn locked_wallet(tag: &str) -> (CoreHandle, PathBuf) {
    let (handle, dir) = new_wallet(tag);
    core_call(&handle, |core, rt| rt.block_on(core.lock()));
    (handle, dir)
}

/// A node-less `Core` with a fresh wallet (created = unlocked).
fn new_wallet(tag: &str) -> (CoreHandle, PathBuf) {
    let dir = temp_dir(tag);
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let created = core_call(&handle, |core, rt| {
        rt.block_on(core.create_wallet(CreateWallet {
            name: "ui-lock".to_owned(),
            password: SecretString::new(WORD.to_owned()),
            passphrase: None,
        }))
    });
    assert!(created.is_ok(), "create_wallet succeeds");
    (handle, dir)
}

/// A locked wallet with two-step unlock on, set up through the Core API
/// (begin → the authenticator's code → confirm). Returns the handle, the
/// dir, the authenticator key and the step the setup's code used — codes
/// are single-use, so the next unlock takes `step + 1` (inside Core's
/// ±1-step window).
fn two_step_wallet(tag: &str) -> (CoreHandle, PathBuf, zeroize::Zeroizing<Vec<u8>>, u64) {
    let (handle, dir) = new_wallet(tag);
    let setup = core_call(&handle, |core, rt| {
        rt.block_on(core.begin_second_factor_setup())
    })
    .expect("two-step setup begins");
    let typed: SecretString = SecretString::new(
        setup
            .setup_key
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    );
    let key = rl_core::totp::base32_decode(&typed).expect("the setup key is Base32");
    let step = rl_core::totp::step_at(unix_now());
    let code = code_at(&key, step);
    let st = core_call(&handle, move |core, rt| {
        rt.block_on(core.confirm_second_factor_setup(SecretString::new(WORD.to_owned()), code))
    })
    .expect("two-step setup confirms");
    assert!(st.second_factor, "two-step unlock is on");
    core_call(&handle, |core, rt| rt.block_on(core.lock()));
    let st = core_call(&handle, |core, _rt| core.lock_status());
    assert!(
        !st.unlocked && st.second_factor,
        "locked, two-step on: {st:?}"
    );
    (handle, dir, key, step)
}

/// The wired app + VM on Home, then the lock screen shown the way
/// auto-lock and the lock button show it (`show_lock` asks Core's lock
/// status). An hour's idle limit: nothing locks behind the test's back.
fn lock_screen_app(handle: &CoreHandle) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    steady_autolock(&app, &vm);
    vm.lock().expect("vm lock").show_lock();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    (app, vm)
}

/// The visible element with this accessible label (the lock screen's
/// boxes and buttons; hidden screens yield nothing).
fn shown(app: &Rc<rl_gui::App>, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app.as_ref(), label).next()
}

fn unlock_button(app: &Rc<rl_gui::App>) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app.as_ref(), "Unlock")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
        .expect("the Unlock button")
}

/// A two-step wallet shows the code box under the password (Core's
/// `lock_status().second_factor`) and "Lost your authenticator?" (P6-V21:
/// it opens the reset form, whose Back returns here); the password plus
/// the authenticator's code unlock it. Both boxes are empty after leaving
/// the screen and after the unlock.
#[test]
fn two_step_wallet_shows_the_code_box_and_unlocks_with_the_right_code() {
    use crate::support::input::{click, type_into};
    init_no_event_loop();
    let (handle, dir, key, step) = two_step_wallet("ui-lock-2fa-ok");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let (app, vm) = lock_screen_app(&handle);
    pump_until(&vm, |v| v.lock_code_shown());
    let lock = app.global::<rl_gui::Lock>();
    assert!(shown(&app, "Code").is_some(), "the code box shows");
    let lost = shown(&app, "Lost your authenticator?").expect("the reset link shows");
    click(app.as_ref(), &lost);
    assert_eq!(
        app.get_route_mirror(),
        Screen::LockReset.discriminant(),
        "the link opens the reset form (P6-V21)"
    );
    let back = shown(&app, "Back").expect("the reset form's Back");
    click(app.as_ref(), &back);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "Back returns to the lock screen"
    );

    // Leaving the screen empties both boxes.
    let pw = shown(&app, "Password").expect("the password box");
    type_into(app.as_ref(), &pw, WORD);
    let code_box = shown(&app, "Code").expect("the code box");
    type_into(app.as_ref(), &code_box, "123456");
    assert!(
        lock.get_code() == "123456",
        "the code box holds the typed code"
    );
    vm.lock().expect("vm lock").navigate(Screen::Home);
    assert!(lock.get_password().is_empty(), "password box after leaving");
    assert!(lock.get_code().is_empty(), "code box after leaving");

    // Back on the lock screen: the right password and code unlock.
    vm.lock().expect("vm lock").show_lock();
    pump_until(&vm, |v| v.lock_code_shown());
    let pw = shown(&app, "Password").expect("the password box");
    type_into(app.as_ref(), &pw, WORD);
    let code_box = shown(&app, "Code").expect("the code box");
    type_into(app.as_ref(), &code_box, code_at(&key, step + 1).as_str());
    click(app.as_ref(), &unlock_button(&app));
    pump_until(&vm, |v| !v.unlock_in_flight());
    assert!(
        vm.lock().expect("vm lock").is_unlocked(),
        "the code unlocks: {:?}",
        lock.get_code_error()
    );
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(lock.get_password().is_empty(), "password box after unlock");
    assert!(lock.get_code().is_empty(), "code box after unlock");

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wrong code shows Core's sentence under the code box and the wallet
/// stays locked; both boxes are empty after the failed unlock.
#[test]
fn two_step_wrong_code_shows_the_message_and_stays_locked() {
    use crate::support::input::{click, type_into};
    init_no_event_loop();
    let (handle, dir, key, step) = two_step_wallet("ui-lock-2fa-wrong");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let (app, vm) = lock_screen_app(&handle);
    pump_until(&vm, |v| v.lock_code_shown());
    let right: u32 = code_at(&key, step + 1).parse().expect("six digits");
    let wrong = format!("{:06}", (right + 1) % 1_000_000);

    let pw = shown(&app, "Password").expect("the password box");
    type_into(app.as_ref(), &pw, WORD);
    let code_box = shown(&app, "Code").expect("the code box");
    type_into(app.as_ref(), &code_box, &wrong);
    click(app.as_ref(), &unlock_button(&app));
    pump_until(&vm, |v| !v.unlock_in_flight());

    let lock = app.global::<rl_gui::Lock>();
    assert_eq!(
        lock.get_code_error().as_str(),
        "That code is not right. Try again."
    );
    assert!(!vm.lock().expect("vm lock").is_unlocked(), "still locked");
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(
        lock.get_password().is_empty(),
        "password box after a failed unlock"
    );
    assert!(lock.get_code().is_empty(), "code box after a failed unlock");
    assert_ne!(
        unlock_button(&app).accessible_enabled(),
        Some(false),
        "a wrong code is no wait"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Core's `SecondFactorWait` (here: a code that was already used) disables
/// Unlock — Return in a box is refused too — and the code line counts the
/// seconds; at zero Unlock works again and the line clears.
#[test]
fn two_step_wait_disables_unlock_with_the_countdown() {
    use crate::support::input::{click, press_key, type_into};
    init_no_event_loop();
    let (handle, dir, key, step) = two_step_wallet("ui-lock-2fa-wait");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    // The step + 1 code is spent on an unlock through Core, then locked.
    let code = code_at(&key, step + 1);
    core_call(&handle, move |core, rt| {
        rt.block_on(core.unlock_with_code(SecretString::new(WORD.to_owned()), Some(code)))
    })
    .expect("the first unlock with the code");
    core_call(&handle, |core, rt| rt.block_on(core.lock()));

    let (app, vm) = lock_screen_app(&handle);
    pump_until(&vm, |v| v.lock_code_shown());
    let pw = shown(&app, "Password").expect("the password box");
    type_into(app.as_ref(), &pw, WORD);
    let code_box = shown(&app, "Code").expect("the code box");
    type_into(app.as_ref(), &code_box, code_at(&key, step + 1).as_str());
    click(app.as_ref(), &unlock_button(&app));
    pump_until(&vm, |v| !v.unlock_in_flight());

    let lock = app.global::<rl_gui::Lock>();
    let secs = vm.lock().expect("vm lock").lock_wait_secs();
    assert!(
        (1..=60).contains(&secs),
        "a used code waits 1-60 s, got {secs}"
    );
    assert_eq!(u64::try_from(lock.get_wait_secs()).ok(), Some(secs));
    let unit = if secs == 1 { "second" } else { "seconds" };
    assert_eq!(
        lock.get_code_error().as_str(),
        format!("Wait {secs} {unit}, then enter a new code.")
    );
    assert_eq!(
        unlock_button(&app).accessible_enabled(),
        Some(false),
        "Unlock is disabled during the wait"
    );
    assert!(!vm.lock().expect("vm lock").is_unlocked(), "still locked");

    // Return in the code box is refused while the wait runs.
    let code_box = shown(&app, "Code").expect("the code box");
    type_into(app.as_ref(), &code_box, "000000");
    press_key(app.as_ref(), Key::Return);
    assert!(
        !vm.lock().expect("vm lock").unlock_in_flight(),
        "no unlock fires during the wait"
    );

    // The wait ends (a tick past it): Unlock works, the line clears.
    vm.lock()
        .expect("vm lock")
        .on_lock_tick(Instant::now() + Duration::from_secs(61));
    assert_eq!(vm.lock().expect("vm lock").lock_wait_secs(), 0);
    assert_eq!(lock.get_wait_secs(), 0);
    assert_ne!(unlock_button(&app).accessible_enabled(), Some(false));
    assert_eq!(lock.get_code_error().as_str(), "");

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 011: after five wrong passwords in a row Unlock waits 1 s (Return
/// is refused even with the right password), the sixth waits 2 s, and the
/// right password after the wait unlocks. A password-only wallet shows no
/// code box.
#[test]
fn five_wrong_passwords_start_the_unlock_delay() {
    use crate::support::input::{click, press_key, type_into};
    init_no_event_loop();
    let (handle, dir) = locked_wallet("ui-lock-delay");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let (app, vm) = lock_screen_app(&handle);
    let lock = app.global::<rl_gui::Lock>();
    let try_password = |pw: &str| {
        let field = shown(&app, "Password").expect("the password box");
        type_into(app.as_ref(), &field, pw);
        click(app.as_ref(), &unlock_button(&app));
        pump_until(&vm, |v| !v.unlock_in_flight());
    };

    for i in 1..=4 {
        try_password(&format!("wrong-{i}"));
        assert_eq!(lock.get_error().as_str(), "Wrong password", "try {i}");
        assert_eq!(lock.get_wait_secs(), 0, "no delay after {i}");
    }
    assert!(
        shown(&app, "Code").is_none(),
        "no code box without two-step"
    );

    try_password("wrong-5");
    assert_eq!(
        lock.get_error().as_str(),
        "Wrong password. Try again in 1 second."
    );
    assert_eq!(vm.lock().expect("vm lock").lock_wait_secs(), 1);
    assert_eq!(unlock_button(&app).accessible_enabled(), Some(false));

    // Return during the delay is refused, even with the right password.
    let field = shown(&app, "Password").expect("the password box");
    type_into(app.as_ref(), &field, WORD);
    press_key(app.as_ref(), Key::Return);
    assert!(!vm.lock().expect("vm lock").unlock_in_flight());
    assert!(!vm.lock().expect("vm lock").is_unlocked());

    vm.lock()
        .expect("vm lock")
        .on_lock_tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(lock.get_wait_secs(), 0, "the delay ends");
    assert_ne!(unlock_button(&app).accessible_enabled(), Some(false));

    try_password("wrong-6");
    assert_eq!(
        lock.get_error().as_str(),
        "Wrong password. Try again in 2 seconds."
    );
    assert_eq!(vm.lock().expect("vm lock").lock_wait_secs(), 2);

    vm.lock()
        .expect("vm lock")
        .on_lock_tick(Instant::now() + Duration::from_secs(2));
    try_password(WORD);
    assert!(
        vm.lock().expect("vm lock").is_unlocked(),
        "the right password unlocks"
    );
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 011: a sleep or hibernation over 60 s locks at once, even with an
/// hour's idle limit. The tick sees the wall clock jump past the monotonic
/// one (chosen instants through `on_auto_lock_tick_at`): 59 s does not lock,
/// 61 s does.
#[test]
fn a_resume_gap_over_60_seconds_locks() {
    init_no_event_loop();
    let (app, vm, handle, dir) = unlocked_wallet(Duration::from_secs(3600));
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);
    let t0 = Instant::now();
    let w0 = SystemTime::now();
    let tick = Duration::from_millis(200);
    let before = {
        let mut v = vm.lock().expect("vm lock");
        v.on_auto_lock_tick_at(t0, w0);
        v.on_auto_lock_tick_at(t0 + tick, w0 + tick + Duration::from_secs(59));
        assert!(v.is_unlocked(), "a 59 s gap does not lock");
        v.core_lock_requests()
    };
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_auto_lock_tick_at(t0 + tick * 2, w0 + tick * 2 + Duration::from_secs(59 + 61));
        assert_eq!(v.core_lock_requests(), before + 1, "a 61 s gap locks");
    }
    pump_until(&vm, |v| v.route() == Screen::Lock);
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(!vm.lock().expect("vm lock").is_unlocked());

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The fullest lock screen — the notice, the code box with its wait line,
/// the password's delay line, Unlock and the reset link — fits inside the
/// 480x360 minimum window and at 1024x700, top to bottom without overlap.
/// (A layout check: the globals are set directly, like a screenshot's.)
#[test]
fn the_two_step_lock_screen_fits_480x360_and_1024x700() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::Home,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    steady_autolock(&app, &vm);
    vm.lock().expect("vm lock").show_lock();
    let notice = rl_core::api::CoreError::WalletFileChanged.to_string();
    let lock = app.global::<rl_gui::Lock>();
    lock.set_code_shown(true);
    lock.set_notice(SharedString::from(notice.as_str()));
    lock.set_error(SharedString::from(
        "Wrong password. Try again in 30 seconds.",
    ));
    lock.set_code_error(SharedString::from(
        "Wait 60 seconds, then enter a new code.",
    ));
    lock.set_wait_secs(60);

    for (w, h) in [(480.0_f32, 360.0_f32), (1024.0, 700.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(w, h)));
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
        }
        let column = [
            "Raptor Lite",
            notice.as_str(),
            "Password",
            "Code",
            "Unlock",
            "Lost your authenticator?",
        ];
        let mut last_bottom = 0.0_f32;
        for (i, label) in column.iter().enumerate() {
            let el = shown(&app, label).unwrap_or_else(|| panic!("{w}x{h}: {label} shows"));
            let p = el.absolute_position();
            let s = el.size();
            assert!(
                p.x >= 0.0 && p.y >= 0.0 && p.x + s.width <= w && p.y + s.height <= h,
                "{w}x{h}: {label} at ({}, {}) size {}x{} is outside the window",
                p.x,
                p.y,
                s.width,
                s.height
            );
            // Unlock and the link share a row; every other item starts
            // below the one before.
            if i < 5 {
                assert!(
                    p.y >= last_bottom,
                    "{w}x{h}: {label} overlaps the item above"
                );
                last_bottom = p.y + s.height;
            }
        }
    }
}

// ── P6-X04 (closing review 119): the lock screen holds against late results ──
//
// A draft or a broadcast runs off the UI thread (a broadcast up to 30 s) and
// its result rides the VM's result channel. These tests post the markers the
// production closures post, after the wallet locked: the lock screen must
// stay, and only an unlock may take it away.

/// A node-less app on Home (the wallet counts as locked: the Lock button
/// shows the lock screen without a Core round trip).
fn node_less_home() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Home,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    (app, vm)
}

/// Post one result on the VM's channel and pump it, as the app's tick does.
fn deliver(vm: &Rc<Mutex<AppVm>>, r: vm::VmResult) {
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(r).expect("the result queues");
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the posted result pumped"
    );
}

fn assert_lock_screen(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, why: &str) {
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Lock, "{why}");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "{why} (the shown route)"
    );
}

/// 119: `SendConfirmed` lands after a lock. The lock screen stays (no
/// Home, no "Sent" toast over it); the unlock then lands on Home, the
/// stack `[Home]`, with the "Sent …" toast, as the send would have ended
/// without the lock.
#[test]
fn a_send_confirmed_after_a_lock_keeps_the_lock_screen() {
    let (app, vm) = node_less_home();
    vm.lock().expect("vm lock").navigate(Screen::Send);
    // Unlocked behaviour is unchanged: a landed draft opens the sheet.
    deliver(&vm, vm::VmResult::SendSheetOpen { future: false });
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::SendReview);

    // The wallet locks while the broadcast runs.
    vm.lock().expect("vm lock").lock_pressed();
    assert_lock_screen(&app, &vm, "the Lock button shows the lock screen");

    let txid = rl_core::Txid::of(&[7]);
    deliver(&vm, vm::VmResult::SendConfirmed { txid });
    assert_lock_screen(&app, &vm, "a late SendConfirmed keeps the lock screen");
    assert_eq!(
        app.get_toast_message().as_str(),
        "",
        "no Sent toast over the lock screen"
    );
    // Any later result still writes the lock screen.
    deliver(
        &vm,
        vm::VmResult::FiatPrice {
            epoch: 0,
            reply: rl_gui::vm::price::PriceReply::off(),
        },
    );
    assert_lock_screen(&app, &vm, "a later pump keeps the lock screen");

    // The unlock finishes the send's flow.
    deliver(&vm, vm::VmResult::Unlock(Ok(())));
    let v = vm.lock().expect("vm lock");
    assert_eq!(v.route(), Screen::Home, "the unlock lands on Home");
    assert_eq!(v.route_depth(), 1, "the stack is [Home]");
    drop(v);
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert_eq!(
        app.get_toast_message().to_string(),
        send::sent_toast_message(txid),
        "the Sent toast shows after the unlock"
    );
}

/// 119: `SendSheetOpen` (plain and future) and `ReviewSheetClosed` land
/// after a lock. No sheet is pushed over the lock screen; the unlock
/// returns to the Send form the user left.
#[test]
fn a_send_sheet_open_after_a_lock_keeps_the_lock_screen() {
    let (app, vm) = node_less_home();
    vm.lock().expect("vm lock").navigate(Screen::Send);
    vm.lock().expect("vm lock").lock_pressed();
    assert_lock_screen(&app, &vm, "the Lock button shows the lock screen");
    let depth = vm.lock().expect("vm lock").route_depth();
    assert_eq!(depth, 3, "[Home, Send, Lock]");

    for (r, what) in [
        (vm::VmResult::SendSheetOpen { future: false }, "plain sheet"),
        (vm::VmResult::SendSheetOpen { future: true }, "future sheet"),
        (vm::VmResult::ReviewSheetClosed, "asset sheet closed"),
    ] {
        deliver(&vm, r);
        assert_lock_screen(&app, &vm, what);
        assert_eq!(
            vm.lock().expect("vm lock").route_depth(),
            depth,
            "{what}: nothing pushed on the lock screen"
        );
    }

    deliver(&vm, vm::VmResult::Unlock(Ok(())));
    let v = vm.lock().expect("vm lock");
    assert_eq!(v.route(), Screen::Send, "back on the form");
    assert_eq!(v.route_depth(), 2, "[Home, Send]");
}
