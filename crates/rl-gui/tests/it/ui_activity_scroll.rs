//! P6-V34b (finding 063, the follow-up P6-V34 left): scrolling and the
//! remaining controls count as activity for auto-lock.
//!
//! P6-V34 made auto-lock count only real input and hooked five scroll areas.
//! This card hooks the rest (every Flickable / ScrollView / ListView outside
//! the cookbook, which `cargo xtask gate card --crate rl-gui` now checks), the
//! kit toggle's click (the Send form's Fee included, Send all and fiat
//! switches) and the kit field's edit. Hover still does not count.
//!
//! Every test drives a real control: a wheel event at the Send form, a click
//! on the Fee included switch, the field's accessible set-value (the
//! documented headless stand-in for typing, as in P6-V34 / P6-W19), and
//! pointer moves for hover.
//!
//! Timing (the P6-W19 / P6-G32 style, made load-proof): the window's own
//! auto-lock timer is switched off, and the test ticks the idle clock itself
//! through `AppVm::on_auto_lock_tick_at` at instants it captured, never past
//! the phase end it is waiting for (see [`tick_through`]). Each wait is a
//! bounded wait on the condition "the auto-lock fired" (the VM's `Core::lock`
//! request count); sleeps are only poll intervals. So a slow machine moves
//! when a tick runs, never the instant it reads, and the result depends only
//! on the input stamps against the phase ends.
//!
//! `Core` tests run one at a time (`-- --test-threads=1`) on a fresh regtest
//! data dir, node-less; the process-wide Core slot is freed by
//! `handle.stop()` at the end and by the P6-G32 guard on a panic.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::StopOnDrop;
use crate::support::input;
use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CreateWallet, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, SendVm};
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};

/// The vault password for this file's wallets (a test constant, never printed).
const WORD: &str = "Kp4!zW9#mQ2x";

/// The idle limit every test here runs with.
const LIMIT: Duration = Duration::from_secs(2);

/// Past a limit by this much, the tick is decisive (the lock is due).
const SLACK: Duration = Duration::from_millis(300);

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
        assert!(
            Instant::now() < deadline,
            "pump_until: the expected state was not reached within 30 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn settle() {
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
}

/// The wall reading for a captured instant: it moves only with the monotonic
/// clock (the P6-W26 steady pair). The base is taken once, before any input
/// stamp (see [`unlocked_send`]), so a forward step of WSL's wall clock can
/// only make the wall reading smaller than the monotonic one, never lock
/// early.
fn wall_at(at: Instant) -> SystemTime {
    thread_local! {
        static BASE: (Instant, SystemTime) = (Instant::now(), SystemTime::now());
    }
    BASE.with(|&(m0, w0)| w0 + at.saturating_duration_since(m0))
}

/// Tick the idle clock until `until`; true as soon as a tick requested the
/// Core lock. Each poll first calls `each_poll` (the input a test keeps
/// making, or nothing), then ticks at the instant it captured, capped at
/// `until`: the last tick is exactly at `until`, however late the poll
/// runs. The wallets here are unlocked on the lock screen and locked by nothing
/// else, so any request is the auto-lock's.
fn tick_through(vm: &Rc<Mutex<AppVm>>, until: Instant, mut each_poll: impl FnMut()) -> bool {
    loop {
        each_poll();
        let at = Instant::now().min(until);
        let fired = {
            let mut v = vm.lock().expect("vm lock");
            v.on_auto_lock_tick_at(at, wall_at(at));
            v.core_lock_requests() > 0
        };
        if fired {
            return true;
        }
        if at >= until {
            return false;
        }
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The user clicks into the amount box and presses a key (Shift: the box
/// types nothing). The window's key hook counts the key press, so a test's
/// idle clock starts here. The click first: right after Home's Send button
/// a bare key press did not count (the hover test locked before the limit;
/// most likely no item under the window's key-capture scope held focus, so
/// the capture hook never saw the key).
fn user_key_press(app: &Rc<rl_gui::App>) {
    input::click(app.as_ref(), &find(app, "Amount (RTM)"));
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Shift.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    slint::platform::update_timers_and_animations();
}

fn centre(e: &ElementHandle) -> slint::LogicalPosition {
    let (p, s) = (e.absolute_position(), e.size());
    slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
}

fn find(app: &Rc<rl_gui::App>, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

/// A node-less regtest wallet, unlocked on the lock screen (password box +
/// Unlock) and on the Send screen through Home's Send button, with the Send
/// VM wired (the P6-V34 Send-all test's setup), auto-lock at [`LIMIT`]. The
/// window's auto-lock timer is a no-op here: the tests tick the idle clock
/// themselves (see [`tick_through`]).
fn unlocked_send(
    tag: &str,
) -> (
    Rc<rl_gui::App>,
    Rc<Mutex<AppVm>>,
    CoreHandle,
    StopOnDrop,
    PathBuf,
) {
    // The steady wall base, before any input stamp (see `wall_at`).
    let _ = wall_at(Instant::now());
    let dir = temp_dir(tag);
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // P6-G32: a panic anywhere from here on (the setup included) still frees
    // the process-wide Core slot; the caller holds the guard to the end of
    // the test (its explicit `handle.stop()` makes the guard a no-op).
    let guard = StopOnDrop::new(&handle);

    // Create (the wallet comes up unlocked), then lock it, so the VM's
    // unlock is a real round trip (the ui_lock shape).
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "ui-activity".to_owned(),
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
        LIMIT,
        Screen::Home,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    app.global::<rl_gui::AutoLock>().on_tick(|| {});
    let send_vm = Arc::new(Mutex::new(SendVm::new(Chain::Regtest)));
    vm.lock().expect("vm lock").set_send_vm(send_vm.clone());
    send::wire(&app, &send_vm);

    // The lock screen, as the app shows it for a locked wallet; the user
    // types the password into its box and clicks Unlock.
    vm.lock().expect("vm lock").show_lock();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    find(&app, "Password").set_accessible_value(WORD);
    let unlock = ElementHandle::find_by_accessible_label(app.as_ref(), "Unlock")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("the Unlock button");
    input::click(app.as_ref(), &unlock);
    pump_until(&vm, |v| v.is_unlocked() && v.route() == Screen::Home);

    // Home's Send button opens the Send screen (the rail has no Send row).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    settle();
    let send_button = ElementHandle::find_by_accessible_label(app.as_ref(), "Send")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("Home's Send button");
    input::click(app.as_ref(), &send_button);
    settle();
    assert_eq!(app.get_route_mirror(), Screen::Send.discriminant());
    (app, vm, handle, guard, dir)
}

/// Wheel-scrolling the Send form (one of the screens P6-V34 left without the
/// hook) postpones the auto-lock: a scroll every 250 ms for the limit plus
/// 1.5 s holds it off (the last key press alone would lock at 2 s), and once
/// the scrolling stops it locks within the limit. Red before P6-V34b: the
/// Send form's Flickable had no `flicked` hook, so the tick at 2.3 s locked.
#[test]
fn wheel_scrolling_the_send_form_postpones_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v34b-wheel");
    // The minimum window: the form is taller than its viewport there, so the
    // wheel moves it (the kit bar shows).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    settle();
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "SendScreen::scroll-bar")
            .next()
            .is_some(),
        "the Send form scrolls at 480x360 (its bar shows)"
    );
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "SendScreen::flick")
        .next()
        .expect("the Send form's Flickable");
    let over = centre(&flick);

    user_key_press(&app);
    let t0 = Instant::now();
    let mut down = true;
    let mut sent = Instant::now();
    while sent < t0 + LIMIT + Duration::from_millis(1500) {
        sent = Instant::now();
        // A negative delta scrolls down in Slint 1.18; down then back up, so
        // every event moves the form.
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over,
            delta_x: 0.0,
            delta_y: if down { -60.0 } else { 60.0 },
        });
        down = !down;
        assert!(
            !tick_through(&vm, sent + Duration::from_millis(250), || {}),
            "locked while the user was scrolling the Send form ({} ms in)",
            t0.elapsed().as_millis()
        );
    }
    // The scrolling stops: idle from the last scroll still locks.
    let last = Instant::now();
    assert!(
        tick_through(&vm, last + LIMIT + SLACK, || {}),
        "idle after the last scroll still locks"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A click on a Send-form switch (Fee included) postpones the auto-lock.
/// The click lands 1 s after the last key press; the tick at the limit plus
/// 0.3 s must not lock, and the lock still comes within the limit of the
/// click. Red before P6-V34b: the switch's own TouchArea took the press (the
/// window's pointer hook never saw it) and nothing counted it, so that tick
/// locked.
#[test]
fn a_send_switch_click_postpones_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v34b-switch");
    let switch = find(&app, "Fee included");
    let form = app.global::<rl_gui::SendForm>();
    let before = form.get_fee_included();

    user_key_press(&app);
    let t0 = Instant::now();
    assert!(
        !tick_through(&vm, t0 + Duration::from_millis(1000), || {}),
        "locked before the limit"
    );
    input::click(app.as_ref(), &switch);
    let clicked = Instant::now();
    assert_ne!(
        form.get_fee_included(),
        before,
        "the click flipped the switch"
    );

    assert!(
        !tick_through(&vm, t0 + LIMIT + SLACK, || {}),
        "the switch click did not postpone the auto-lock"
    );
    assert!(
        tick_through(&vm, clicked + LIMIT + SLACK, || {}),
        "the postponed interval still ends in a lock"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// An edit in a kit field (the Send form's Label) postpones the auto-lock,
/// like the kit amount and address inputs since P6-V34. Red before P6-V34b:
/// KitField's `edited` / set-value handlers did not call the hook, so only a
/// key press counted and the tick at the limit plus 0.3 s locked.
#[test]
fn an_edit_in_a_kit_field_postpones_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v34b-field");
    let field = find(&app, "Label");

    user_key_press(&app);
    let t0 = Instant::now();
    assert!(
        !tick_through(&vm, t0 + Duration::from_millis(1000), || {}),
        "locked before the limit"
    );
    field.set_accessible_value("rent");
    let edited = Instant::now();
    assert_eq!(
        app.global::<rl_gui::SendForm>().get_label_value(),
        "rent",
        "the edit reached the field"
    );

    assert!(
        !tick_through(&vm, t0 + LIMIT + SLACK, || {}),
        "an edit in a kit field did not postpone the auto-lock"
    );
    assert!(
        tick_through(&vm, edited + LIMIT + SLACK, || {}),
        "the postponed interval still ends in a lock"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A kit-field edit while the caller holds the VM never deadlocks (P6-V34b
/// fix): the field's edit raises `AutoLock.activity()`, whose handler used
/// to block on the VM Mutex the caller already held, so the UI thread hung
/// for good (the asset_live harness fills the create flow's verify fields
/// inside a VM lock). Red before the fix: this test hangs at the
/// set-value (shown with `timeout`, rc 124).
#[test]
fn a_kit_field_edit_while_the_vm_is_held_does_not_hang() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v34b-held");
    {
        let _held = vm.lock().expect("vm lock");
        find(&app, "Label").set_accessible_value("held");
    }
    assert_eq!(
        app.global::<rl_gui::SendForm>().get_label_value(),
        "held",
        "the edit reached the field"
    );
    // The VM still answers once the caller lets go.
    assert!(vm.lock().expect("vm lock").is_unlocked());
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hover is not input (P6-V34's rule): the pointer moving over the Send
/// form's switches, the amount box and the page, right up to and past the
/// limit, does not hold the auto-lock off. Shown red with a scratch edit
/// (not committed) that made the kit switch count hover.
#[test]
fn hovering_the_send_form_does_not_postpone_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v34b-hover");
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "SendScreen::flick")
        .next()
        .expect("the Send form's Flickable");
    let page = flick.absolute_position();
    let spots = [
        centre(&find(&app, "Send all")),
        centre(&find(&app, "Fee included")),
        centre(&find(&app, "Amount (RTM)")),
        slint::LogicalPosition::new(page.x + 2.0, page.y + 2.0),
    ];
    let mut i = 0;
    let mut hover = || {
        app.window().dispatch_event(WindowEvent::PointerMoved {
            position: spots[i % spots.len()],
        });
        i += 1;
    };

    user_key_press(&app);
    let t0 = Instant::now();
    assert!(
        !tick_through(&vm, t0 + LIMIT - SLACK, &mut hover),
        "locked before the limit"
    );
    // The pointer keeps moving past the limit; counted, the latest move
    // would hold the lock past the decisive tick.
    assert!(
        tick_through(&vm, t0 + LIMIT + SLACK, &mut hover),
        "hovering postponed the auto-lock"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The element labelled `label` with role `role`.
fn find_role(app: &Rc<rl_gui::App>, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

/// P6-V46b (the P6-V44 builder's find): a click on a kit drop-down (Settings
/// → Time's "Time zone" `KitSelect`, opened) postpones the auto-lock, like
/// the kit switch since P6-V34b. The click lands 1 s after the switch click
/// that turned the drop-down on; the tick at the limit plus 0.3 s must not
/// lock, and the lock still comes within the limit of the click. Red before
/// P6-V46b: the select button's TouchArea took the press and nothing counted
/// it, so that tick locked.
#[test]
fn a_kit_select_click_postpones_auto_lock() {
    init_no_event_loop();
    let (app, vm, handle, _stop_guard, dir) = unlocked_send("v46b-select");
    // A gui.toml, so the switch can save and turn the drop-down on; the
    // window tall enough for the whole Settings form.
    vm.lock()
        .expect("vm lock")
        .apply_gui_config(rl_gui::config::GuiConfig::defaults(dir.join("gui")));
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1600.0,
        }));
    settle();
    // Escape leaves the Send screen (no rail there) for Home; the rail's
    // Settings row.
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    settle();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    input::click(
        app.as_ref(),
        &find_role(&app, "Settings", AccessibleRole::ListItem),
    );
    settle();
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    let switch = find_role(&app, "Manually adjust time zone", AccessibleRole::Switch);
    input::click(app.as_ref(), &switch);
    settle();
    let t0 = Instant::now();
    let select = find_role(&app, "Time zone", AccessibleRole::Combobox);
    assert_eq!(select.accessible_enabled(), Some(true), "the switch is on");

    assert!(
        !tick_through(&vm, t0 + Duration::from_millis(1000), || {}),
        "locked before the limit"
    );
    input::click(app.as_ref(), &select);
    let clicked = Instant::now();
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Search Time zone")
            .next()
            .is_some(),
        "the click opened the list"
    );

    assert!(
        !tick_through(&vm, t0 + LIMIT + SLACK, || {}),
        "the drop-down click did not postpone the auto-lock"
    );
    assert!(
        tick_through(&vm, clicked + LIMIT + SLACK, || {}),
        "the postponed interval still ends in a lock"
    );
    handle.stop();
    rl_gui::vm::format::reset_time_settings();
    let _ = std::fs::remove_dir_all(&dir);
}
