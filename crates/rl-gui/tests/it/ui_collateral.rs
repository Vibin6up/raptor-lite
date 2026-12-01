//! P6-X88 (SMARTNODE-CORE-SPEC F5, T1-1): the Tools page's "Smartnode
//! collateral" list, driven through the real controls (`support::input`:
//! clicks on visible, enabled elements) at 1024x700 and 480x360.
//!
//! The Core calls go through a fake `CollateralDoor` (the Tools card's door
//! pattern; rl-gui reaches no wallet ledger to mine a coin into): it holds
//! the coins and records each lock change. Core's own side of the lock
//! (`collateral_coins`, `set_collateral_locked`, the draft refusals) is
//! rl-core's `tests/it/collateral_lock.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{CollateralCoin, CoreError};
use rl_core::{OutPoint, Txid};
use rl_gui::vm::collateral::{CollateralDone, CollateralDoor};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use rl_gui::{App, ToolsCollateral};
use slint::ComponentHandle;
use slint::platform::WindowEvent;

use crate::support::input::click;

const TITLE: &str = "Smartnode collateral";
const WARN: &str = "Spending this coin ends its smartnode: the smartnode stops and earns no more rewards. Unlock it only if you mean to end that smartnode.";
const CONFIRM: &str = "Unlock this coin";
const CANCEL: &str = "Keep it locked";
const LOCKED: &str = "Locked";
const UNLOCKED: &str = "Unlocked: a send can spend it";
const GONE: &str = "That coin is no longer a smartnode collateral in this wallet.";

thread_local! {
    /// This test thread set the testing platform already.
    static PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The fake door: the wallet's collateral coins and every lock change.
#[derive(Default)]
struct Fake {
    coins: Mutex<Vec<CollateralCoin>>,
    calls: Mutex<Vec<(OutPoint, bool)>>,
    /// The next lock change is refused (the coin moved meanwhile).
    refuse: AtomicBool,
}

impl CollateralDoor for Fake {
    fn coins(&self, done: CollateralDone<Vec<CollateralCoin>>) {
        done(Ok(self.coins.lock().unwrap().clone()));
    }

    fn set_locked(&self, outpoint: OutPoint, locked: bool, done: CollateralDone<()>) {
        self.calls.lock().unwrap().push((outpoint, locked));
        if self.refuse.swap(false, Ordering::SeqCst) {
            done(Err(CoreError::Other(GONE.to_string())));
            return;
        }
        for c in self.coins.lock().unwrap().iter_mut() {
            if c.outpoint == outpoint {
                c.locked = locked;
            }
        }
        done(Ok(()));
    }
}

fn outpoint() -> OutPoint {
    let txid =
        Txid::from_display_hex("1a2b3c4d00000000000000000000000000000000000000000000000000009f8e")
            .unwrap();
    OutPoint { txid, vout: 1 }
}

fn coin() -> CollateralCoin {
    CollateralCoin {
        outpoint: outpoint(),
        address: "RKnownAddressForTheTestOnly1111111".into(),
        amount_sats: 1_800_000 * 100_000_000,
        locked: true,
    }
}

fn tick(n: usize) {
    for _ in 0..n {
        mock_elapsed_time(Duration::from_millis(10));
    }
}

/// The production wiring with the fake door, on Home, in a `w`×`h` window.
fn setup(fake: &Arc<Fake>, w: f32, h: f32) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    PLATFORM.with(|done| {
        if !done.replace(true) {
            init_no_event_loop();
        }
    });
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    tick(4);
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        let mut v = vm.lock().unwrap();
        v.start();
        let door: Arc<dyn CollateralDoor> = fake.clone();
        v.set_collateral_door(door);
    }
    vm::wire(&app, &vm);
    tick(2);
    (app, vm)
}

/// Apply the door's answers, then let the UI settle.
fn pump(vm: &Rc<Mutex<AppVm>>) {
    for _ in 0..4 {
        let _ = vm.lock().unwrap().pump_results();
        tick(1);
    }
}

/// Tools: through the rail where it is in flow (1024 px), else the
/// narrow window's menu button, then its Tools row.
fn open_tools(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, w: f32) {
    if w < 1024.0 {
        click(app.as_ref(), &get(app, "Menu", AccessibleRole::Button));
        tick(2);
    }
    click(app.as_ref(), &get(app, "Tools", AccessibleRole::ListItem));
    tick(2);
    pump(vm);
    assert_eq!(vm.lock().unwrap().route(), Screen::Tools);
}

fn shown(app: &App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    let l = label.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(role)
                && e.accessible_label().is_some_and(|x| x.as_str() == l)
        })
        .find_first()
}

fn get(app: &App, label: &str, role: AccessibleRole) -> ElementHandle {
    shown(app, label, role).unwrap_or_else(|| panic!("no visible {role:?} labelled {label:?}"))
}

fn says(app: &App, text: &str) -> bool {
    let t = text.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == t))
        .find_first()
        .is_some()
}

/// One wheel step over the page (`dy` < 0 scrolls down).
fn wheel(app: &App, (w, h): (f32, f32), dy: f32) {
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position: slint::LogicalPosition::new(w / 2.0, h * 0.75),
        delta_x: 0.0,
        delta_y: dy,
    });
}

/// Scroll the page to its top, then down (wheel steps over it) until the
/// element's centre is in view; then check it is no wider than the window.
/// The testing backend finds only what the page does not clip.
fn reach(app: &App, label: &str, role: AccessibleRole, (w, h): (f32, f32)) {
    for _ in 0..40 {
        wheel(app, (w, h), 60.0);
    }
    tick(2);
    for _ in 0..=40 {
        if let Some(el) = shown(app, label, role) {
            let p = el.absolute_position();
            let size = el.size();
            let cy = p.y + size.height / 2.0;
            // Clear of the page's end, where a click would miss it.
            if cy >= 0.0 && cy < h - 24.0 {
                assert!(
                    p.x >= 0.0 && p.x + size.width <= w + 0.5,
                    "{label}: x {} + {} within {w}",
                    p.x,
                    size.width
                );
                return;
            }
        }
        wheel(app, (w, h), -60.0);
        tick(2);
    }
    panic!("{label}: not in view at {w}x{h}");
}

/// The text is on the page (scrolled into view).
fn see(app: &App, text: &str, size: (f32, f32)) {
    reach(app, text, AccessibleRole::Text, size);
}

/// No unlock question is open (the global, and no warning on the page).
fn no_question(app: &App) -> bool {
    app.global::<ToolsCollateral>().get_confirm_index() == -1 && !says(app, WARN)
}

/// Scroll to the button, then click it.
fn press(app: &Rc<App>, label: &str, size: (f32, f32)) {
    reach(app, label, AccessibleRole::Button, size);
    click(app.as_ref(), &get(app, label, AccessibleRole::Button));
}

fn calls(fake: &Fake) -> Vec<(OutPoint, bool)> {
    fake.calls.lock().unwrap().clone()
}

/// The whole list flow at one window size: the row, Unlock asks first and
/// "Keep it locked" changes nothing, "Unlock this coin" unlocks, Lock locks
/// at once, a refused change shows Core's sentence.
fn the_list_flow_at(w: f32, h: f32) {
    let size = (w, h);
    let fake = Arc::new(Fake::default());
    fake.coins.lock().unwrap().push(coin());
    let (app, vm) = setup(&fake, w, h);
    open_tools(&app, &vm, w);

    see(&app, TITLE, size);
    see(&app, "1,800,000 RTM", size);
    see(&app, "1a2b3c4d…9f8e:1", size);
    see(&app, LOCKED, size);
    assert!(no_question(&app), "no question yet");

    // Unlock asks first; "Keep it locked" closes the question.
    press(&app, "Unlock", size);
    tick(2);
    see(&app, WARN, size);
    assert!(calls(&fake).is_empty(), "nothing changes before the answer");
    reach(&app, CONFIRM, AccessibleRole::Button, size);
    press(&app, CANCEL, size);
    tick(2);
    assert!(no_question(&app), "the question closed");
    assert!(calls(&fake).is_empty(), "kept locked");
    see(&app, LOCKED, size);

    // Unlock, confirmed.
    press(&app, "Unlock", size);
    tick(2);
    press(&app, CONFIRM, size);
    pump(&vm);
    assert_eq!(calls(&fake), vec![(outpoint(), false)]);
    see(&app, UNLOCKED, size);
    assert!(no_question(&app));

    // Lock goes at once.
    press(&app, "Lock", size);
    pump(&vm);
    assert_eq!(calls(&fake), vec![(outpoint(), false), (outpoint(), true)]);
    see(&app, LOCKED, size);

    // A refused change: Core's sentence under the list.
    fake.refuse.store(true, Ordering::SeqCst);
    press(&app, "Unlock", size);
    tick(2);
    press(&app, CONFIRM, size);
    pump(&vm);
    see(&app, GONE, size);
    see(&app, LOCKED, size);
}

#[test]
fn the_collateral_list_unlocks_and_locks_at_1024x700() {
    the_list_flow_at(1024.0, 700.0);
}

#[test]
fn the_collateral_list_unlocks_and_locks_at_480x360() {
    the_list_flow_at(480.0, 360.0);
}

/// A wallet with no collateral coin shows no section.
#[test]
fn no_collateral_coin_no_section() {
    let fake = Arc::new(Fake::default());
    let (app, vm) = setup(&fake, 1024.0, 700.0);
    open_tools(&app, &vm, 1024.0);
    assert!(!says(&app, TITLE), "the section stays hidden");
    assert!(shown(&app, "Unlock", AccessibleRole::Button).is_none());
}

/// Send's refusal line for a send only the locked collateral could pay is
/// Core's own sentence, as it is (no "Send failed:" frame).
#[test]
fn send_shows_cores_collateral_sentence_as_is() {
    let e = CoreError::CollateralLocked {
        outpoint: outpoint(),
    };
    assert_eq!(
        rl_gui::vm::send::confirm_error_message(&e),
        e.to_string(),
        "word for word Core's sentence"
    );
    assert_eq!(
        rl_gui::vm::send::confirm_error_message(&e),
        "Not enough funds: this send needs the locked smartnode collateral. Unlock it in Tools only if you mean to end that smartnode."
    );
}
