//! P6-V28 (findings 031 / 032): keyboard focus is visible, every control a
//! pointer can press is reachable by keyboard, and a screen change gives the
//! new screen the focus (screens are only hidden, so a focus left in a hidden
//! box swallowed Escape and Enter).
//!
//! The testing backend has no focus query, so the focus is read the way a
//! user sees it: the visible `KitFocusRing` elements (element queries skip
//! hidden items) plus the App's `root-focused` mirror (the root scope — the
//! one with the Escape KeyBinding — holds the focus, no control does).
//! "Exactly one focused" = one ring, or no ring and the root scope.
//!
//! Every key is a real key event through the window (`press_key`), every
//! click a real pointer press. Each test was shown red against its guard by
//! a mutation build (the card report lists them): the theme token
//! (`focus-ring-color`), the kit ring (`KitFocusRing.visible`), the new tab
//! stops (`focus-on-tab-navigation`), the app's route watcher (`changed
//! route-seen => focus-current()`), and the Home row wiring
//! (`Home.row-clicked` in `vm::wire`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetBalance, AssetSendRequest, CoreError, Draft, DraftId, ScriptView, SecretString,
    SendRequest, TxStatus, TxSummary,
};
use rl_core::{Address, AssetMeta, Chain, Params, Txid};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, ReviewDoor};
use rl_gui::vm::{self, AppVm};
use rl_gui::{
    AddressInputHost, AmountInputHost, App, ButtonHost, ChipHost, FieldHost, IconButtonHost,
    ListRowHost, Theme, ToggleHost,
};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

use crate::support::input::{click, press_key, type_into, type_keys_focused};

/// One event-loop pass: the `changed` handlers (the route watcher) run here.
pub(crate) fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// An element's box in window coordinates (P6-W31: the second-factor tests
/// read the focus with these helpers too).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bx {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
}

impl Bx {
    pub(crate) fn of(e: &ElementHandle) -> Self {
        let p = e.absolute_position();
        let s = e.size();
        Self {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        }
    }
    pub(crate) fn holds(&self, o: &Bx) -> bool {
        const T: f32 = 0.75;
        o.x >= self.x - T
            && o.y >= self.y - T
            && o.x + o.w <= self.x + self.w + T
            && o.y + o.h <= self.y + self.h + T
    }
    fn same(&self, o: &Bx) -> bool {
        self.holds(o) && o.holds(self)
    }
    /// The ring marks `control`: an outline around it, or an underline
    /// inside its box (KitTextButton).
    pub(crate) fn marks(&self, control: &Bx) -> bool {
        self.holds(control) || control.holds(self)
    }
}

/// The visible focus rings.
pub(crate) fn rings(c: &impl ElementRoot) -> Vec<Bx> {
    ElementHandle::find_by_element_type_name(c, "KitFocusRing")
        .map(|e| Bx::of(&e))
        .filter(|b| b.w > 0.0 && b.h > 0.0)
        .collect()
}

/// The roles a Tab sweep must reach (a pointer can press them).
const STOP_ROLES: [AccessibleRole; 6] = [
    AccessibleRole::Button,
    AccessibleRole::Checkbox,
    AccessibleRole::ListItem,
    AccessibleRole::Switch,
    AccessibleRole::RadioButton,
    AccessibleRole::Combobox,
];
/// The title bar's window controls: the OS reaches them (Alt+F4, Alt+Space),
/// not the app's Tab order (left out — the card report says so).
const WINDOW_CONTROLS: [&str; 4] = ["Minimize", "Maximize", "Restore", "Close"];
/// A row list is ONE tab stop; its rows are reached with Up/Down.
const LIST_ROWS: [&str; 2] = ["Open transaction details", "Open asset details"];

/// The control labelled `label` (a stop role or a text box).
pub(crate) fn control(c: &impl ElementRoot, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(c, label)
        .find(|e| {
            e.accessible_role()
                .is_some_and(|r| STOP_ROLES.contains(&r) || r == AccessibleRole::TextInput)
        })
        .unwrap_or_else(|| panic!("no control labelled {label:?} renders"))
}

fn assert_one_focus(app: &App, at: &str) {
    let r = rings(app);
    let root = app.get_root_focused();
    assert_eq!(
        r.len() + usize::from(root),
        1,
        "{at}: exactly one element holds the focus (rings {r:?}, root scope {root})"
    );
}

/// The one ring (and the root scope does not hold the focus).
pub(crate) fn one_ring(app: &App, at: &str) -> Bx {
    let r = rings(app);
    assert_eq!(
        r.len(),
        1,
        "{at}: exactly one focus ring shows (rings {r:?}, root scope {})",
        app.get_root_focused()
    );
    assert!(
        !app.get_root_focused(),
        "{at}: the root scope holds the focus"
    );
    r[0]
}

/// Tab until one ring marks `el` (at most `max` presses).
fn tab_until<C: ComponentHandle + ElementRoot>(c: &C, el: &ElementHandle, what: &str, max: usize) {
    let at = Bx::of(el);
    for _ in 0..max {
        press_key(c, Key::Tab);
        pump();
        let r = rings(c);
        assert!(r.len() <= 1, "{what}: two rings at once: {r:?}");
        if r.first().is_some_and(|b| b.marks(&at)) {
            return;
        }
    }
    panic!("{what}: {max} Tab presses never put a ring on it");
}

// ── The token ───────────────────────────────────────────────────────────────

fn luminance(c: slint::Color) -> f64 {
    let lin = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.red()) + 0.7152 * lin(c.green()) + 0.0722 * lin(c.blue())
}

fn contrast(a: slint::Color, b: slint::Color) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The ring colour is ≥ 3:1 (WCAG 1.4.11, non-text) against `bg` and
/// `surface` in every scheme, light and dark; the ring is 2 px. The token is
/// the active palette's `accent-text` (`focus-ring-color: p.accent-text`):
/// the test pins it to the active palette, then reads all six palettes (the
/// click-rule keeps a test from writing the Theme global; switching schemes
/// is ui_theme's test).
#[test]
fn focus_ring_token_meets_3_to_1_in_every_scheme() {
    init_no_event_loop();
    let app = App::new().expect("app");
    let theme = app.global::<Theme>();
    assert!(
        (theme.get_focus_ring_width() - 2.0).abs() < f32::EPSILON,
        "2 px"
    );
    assert_eq!(
        theme.get_scheme(),
        0,
        "the default scheme: Raptoreum Classic"
    );
    let active = if theme.get_dark() {
        theme.get_classic_dark()
    } else {
        theme.get_classic_light()
    };
    assert_eq!(
        theme.get_focus_ring_color(),
        active.accent_text,
        "the ring token is the active palette's accent-text"
    );
    let palettes = [
        ("classic light", theme.get_classic_light()),
        ("classic dark", theme.get_classic_dark()),
        ("blue light", theme.get_blue_light()),
        ("blue dark", theme.get_blue_dark()),
        ("ink light", theme.get_ink_light()),
        ("ink dark", theme.get_ink_dark()),
    ];
    for (name, p) in palettes {
        for (base_name, base) in [("bg", p.bg), ("surface", p.surface)] {
            let ratio = contrast(p.accent_text, base);
            assert!(
                ratio >= 3.0,
                "{name}: the focus ring on {base_name} is {ratio:.2}:1"
            );
        }
    }
}

// ── Each kit control: a ring under keyboard focus, none otherwise ──────────

/// No ring before the keyboard reaches the control; Tab shows exactly one
/// ring around it; a pointer press hides it on a button-like control (the
/// ring is keyboard focus only) and keeps it on a text box (its caret is
/// the keyboard's).
fn kit_case<C: ComponentHandle + ElementRoot>(host: &C, label: &str, ring_after_click: bool) {
    host.show().expect("show");
    pump();
    assert!(rings(host).is_empty(), "{label}: a ring before any focus");
    let el = control(host, label);
    tab_until(host, &el, label, 4);
    assert_eq!(rings(host).len(), 1, "{label}: one ring");
    el.mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        rings(host).len(),
        usize::from(ring_after_click),
        "{label}: the ring after a pointer press"
    );
}

#[test]
fn ring_kit_button() {
    init_no_event_loop();
    kit_case(&ButtonHost::new().expect("new"), "OK", false);
}

#[test]
fn ring_kit_chip_row() {
    init_no_event_loop();
    kit_case(&ChipHost::new().expect("new"), "A", false);
}

#[test]
fn ring_kit_toggle() {
    init_no_event_loop();
    kit_case(&ToggleHost::new().expect("new"), "Sound", false);
}

#[test]
fn ring_kit_list_row() {
    init_no_event_loop();
    kit_case(&ListRowHost::new().expect("new"), "Raptoreum", false);
}

#[test]
fn ring_kit_icon_button() {
    init_no_event_loop();
    kit_case(&IconButtonHost::new().expect("new"), "add item", false);
}

#[test]
fn ring_kit_field() {
    init_no_event_loop();
    kit_case(&FieldHost::new().expect("new"), "Address", true);
}

#[test]
fn ring_kit_amount_input() {
    init_no_event_loop();
    kit_case(&AmountInputHost::new().expect("new"), "Amount", true);
}

#[test]
fn ring_kit_address_input() {
    init_no_event_loop();
    kit_case(&AddressInputHost::new().expect("new"), "Address", true);
}

// ── The app ─────────────────────────────────────────────────────────────────

pub(crate) fn app_at(initial: Screen, w: f32, h: f32) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..8 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips here
        initial,
    )));
    vm.lock().expect("vm").start();
    vm::wire(&app, &vm);
    pump();
    (app, vm)
}

fn tx(id: u8) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[id]),
        height: Some(100 + u32::from(id)),
        timestamp: 1_700_000_000 + i64::from(id),
        status: TxStatus::Confirmed,
        net_sats: 10_000_000,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
    }
}

fn feed_home(vm: &Rc<Mutex<AppVm>>, ids: &[u8]) {
    vm.lock().expect("vm").handle_flush(&UiFlush {
        txs: ids.iter().map(|&i| tx(i)).collect(),
        ..Default::default()
    });
    pump();
}

fn feed_activity(vm: &Rc<Mutex<AppVm>>, ids: &[u8]) {
    let page: Vec<TxSummary> = ids.iter().map(|&i| tx(i)).collect();
    vm.lock().expect("vm").apply_activity_page(None, &page);
    pump();
}

fn feed_assets(vm: &Rc<Mutex<AppVm>>) {
    let bal = |p: &str, name: &str| AssetBalance {
        asset_id: format!("{p:0<64}"),
        meta: Some(AssetMeta {
            name: name.to_owned(),
            decimals: 8,
            unique: false,
        }),
        balance: 100_000_000,
        unique_ids: Vec::new(),
    };
    vm.lock()
        .expect("vm")
        .apply_assets(vec![bal("a1", "ALPHA"), bal("b2", "BETA")], HashMap::new());
    pump();
}

/// The rail rows, the Home "See all" text button and the Home rows each show
/// the ring under keyboard focus (the KitIconButton pattern).
#[test]
fn ring_rail_row_text_button_and_home_row() {
    let (app, vm) = app_at(Screen::Home, 1024.0, 900.0);
    feed_home(&vm, &[1, 2]);
    assert_one_focus(&app, "Home on arrival");
    assert!(rings(app.as_ref()).is_empty(), "no ring before a key");

    let rail = rail_row(&app, "Activity");
    tab_until(app.as_ref(), &rail, "the rail's Activity row", 40);
    tab_until(
        app.as_ref(),
        &control(app.as_ref(), "See all"),
        "See all",
        40,
    );
    tab_until(
        app.as_ref(),
        &control(app.as_ref(), "Open transaction details"),
        "a Home row",
        40,
    );
}

/// Below the rail breakpoint the rail folds into the Menu button: it shows
/// the ring under keyboard focus.
#[test]
fn ring_menu_button() {
    let (app, _vm) = app_at(Screen::Activity, 600.0, 900.0);
    tab_until(
        app.as_ref(),
        &control(app.as_ref(), "Menu"),
        "the Menu button",
        40,
    );
}

// ── The Tab sweep ──────────────────────────────────────────────────────────

struct Stop {
    label: String,
    at: Bx,
}

/// Every pressable control on screen (the accessibility tree): a stop role,
/// enabled, a box inside the window, not a window control.
fn stops(app: &App) -> Vec<Stop> {
    let win = app.window().size().to_logical(app.window().scale_factor());
    app.root_element()
        .query_descendants()
        .find_all()
        .into_iter()
        .filter_map(|e| {
            let role = e.accessible_role()?;
            if !STOP_ROLES.contains(&role) || e.accessible_enabled() == Some(false) {
                return None;
            }
            let label = e
                .accessible_label()
                .map(|s| s.to_string())
                .unwrap_or_default();
            if WINDOW_CONTROLS.contains(&label.as_str()) {
                return None;
            }
            let at = Bx::of(&e);
            let (cx, cy) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
            if at.w <= 0.0
                || at.h <= 0.0
                || cx < 0.0
                || cy < 0.0
                || cx >= win.width
                || cy >= win.height
            {
                return None;
            }
            Some(Stop { label, at })
        })
        .collect()
}

const MAX_TABS: usize = 80;

/// Tab through the whole screen: every Tab shows exactly one ring; the rings
/// mark every control of the accessibility tree (a row list's rows by
/// Up/Down from its stop); the order comes back to its first stop.
fn tab_sweep(app: &App, what: &str) {
    pump();
    let all = stops(app);
    assert!(!all.is_empty(), "{what}: no controls render");
    let mut reached = vec![false; all.len()];
    let mark = |ring: &Bx, reached: &mut Vec<bool>| {
        for (i, s) in all.iter().enumerate() {
            if ring.marks(&s.at) {
                reached[i] = true;
            }
        }
    };
    let mut start = rings(app).first().copied();
    if let Some(s) = start {
        mark(&s, &mut reached);
    }
    // A KitField takes two stops on one box (its wrapper scope, then the box; the
    // lock screen's mirror reads the wrapper), so the sweep is back only once the
    // ring has left the first stop's box.
    let mut back = false;
    let mut moved = false;
    for n in 1..=MAX_TABS {
        press_key(app, Key::Tab);
        pump();
        let cur = one_ring(app, &format!("{what}, Tab {n}"));
        match start {
            None => start = Some(cur),
            Some(s) if s.same(&cur) => {
                if moved {
                    back = true;
                    break;
                }
            }
            Some(_) => moved = true,
        }
        mark(&cur, &mut reached);
        let list = all
            .iter()
            .find(|s| LIST_ROWS.contains(&s.label.as_str()) && cur.marks(&s.at))
            .map(|s| s.label.clone());
        if let Some(label) = list {
            let n_rows = all.iter().filter(|s| s.label == label).count();
            for k in 1..n_rows {
                press_key(app, Key::DownArrow);
                pump();
                let row = one_ring(app, &format!("{what}, {label} row {k}"));
                mark(&row, &mut reached);
            }
            for _ in 1..n_rows {
                press_key(app, Key::UpArrow);
                pump();
            }
        }
    }
    assert!(
        back,
        "{what}: {MAX_TABS} Tab presses never came back to the first stop"
    );
    let missed: Vec<&str> = all
        .iter()
        .zip(&reached)
        .filter(|(_, r)| !**r)
        .map(|(s, _)| s.label.as_str())
        .collect();
    assert!(missed.is_empty(), "{what}: Tab never reaches {missed:?}");
}

/// A tall window: every control above the fold (the testing backend does not
/// report clipped elements).
const SWEEP_W: f32 = 1100.0;
const SWEEP_H: f32 = 2200.0;

#[test]
fn tab_sweep_home() {
    let (app, vm) = app_at(Screen::Home, SWEEP_W, SWEEP_H);
    feed_home(&vm, &[1, 2, 3]);
    tab_sweep(&app, "Home");
}

#[test]
fn tab_sweep_activity() {
    let (app, vm) = app_at(Screen::Activity, SWEEP_W, SWEEP_H);
    feed_activity(&vm, &[1, 2, 3]);
    tab_sweep(&app, "Activity");
}

#[test]
fn tab_sweep_assets() {
    let (app, vm) = app_at(Screen::Assets, SWEEP_W, SWEEP_H);
    feed_assets(&vm);
    tab_sweep(&app, "Assets");
}

#[test]
fn tab_sweep_futures() {
    let (app, _vm) = app_at(Screen::Futures, SWEEP_W, SWEEP_H);
    tab_sweep(&app, "Futures");
}

#[test]
fn tab_sweep_send() {
    let (app, _vm) = app_at(Screen::Send, SWEEP_W, SWEEP_H);
    tab_sweep(&app, "Send");
}

#[test]
fn tab_sweep_receive() {
    let (app, _vm) = app_at(Screen::Receive, SWEEP_W, SWEEP_H);
    tab_sweep(&app, "Receive");
}

#[test]
fn tab_sweep_settings() {
    let (app, _vm) = app_at(Screen::Settings, SWEEP_W, SWEEP_H);
    tab_sweep(&app, "Settings");
}

#[test]
fn tab_sweep_settings_network() {
    let (app, _vm) = app_at(Screen::SettingsNetwork, SWEEP_W, SWEEP_H);
    tab_sweep(&app, "Network and peers");
}

// ── 032: a screen change moves the focus; Escape and Enter keep working ─────

fn route(app: &App) -> i32 {
    app.get_route_mirror()
}

/// Activity: the focus in the search box, a row opens the detail (the box
/// is hidden with its screen); Escape (a real key) goes back, and the row
/// list holds the focus again — on the row that was opened — so Enter
/// opens it again.
#[test]
fn activity_search_then_tx_detail_escape_and_enter_work() {
    let (app, vm) = app_at(Screen::Activity, 1024.0, 900.0);
    feed_activity(&vm, &[1, 2, 3]);
    click(app.as_ref(), &control(app.as_ref(), "Search labels"));
    pump();
    assert_one_focus(&app, "the search box");

    let rows: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details").collect();
    assert_eq!(rows.len(), 3);
    let opened = Bx::of(&rows[1]);
    click(app.as_ref(), &rows[1]);
    pump();
    assert_eq!(
        route(&app),
        Screen::TxDetail.discriminant(),
        "the row opens the detail"
    );
    assert_one_focus(&app, "the tx detail");

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        route(&app),
        Screen::Activity.discriminant(),
        "Escape goes back"
    );
    let ring = one_ring(&app, "back on Activity");
    assert!(
        ring.marks(&opened),
        "the ring is on the row that was opened"
    );

    press_key(app.as_ref(), Key::Return);
    pump();
    assert_eq!(
        route(&app),
        Screen::TxDetail.discriminant(),
        "Enter opens it again"
    );
}

/// The rail row labelled `label` (a ListItem; a screen title may share it).
fn rail_row(app: &App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .unwrap_or_else(|| panic!("no rail row {label:?}"))
}

/// Settings → Network: Tab puts the focus on the page's SOCKS5 switch;
/// Escape (a real key) goes back to Settings, which holds the focus (the
/// switch is hidden with its page), and the next Escape goes Home.
#[test]
fn settings_network_and_back_escape_works() {
    let (app, _vm) = app_at(Screen::Home, 1024.0, 900.0);
    click(app.as_ref(), &rail_row(&app, "Settings"));
    pump();
    assert_eq!(route(&app), Screen::Settings.discriminant());
    assert_one_focus(&app, "Settings");
    click(app.as_ref(), &control(app.as_ref(), "Network and peers"));
    pump();
    assert_eq!(route(&app), Screen::SettingsNetwork.discriminant());
    assert_one_focus(&app, "Network and peers");
    let socks = control(app.as_ref(), "Use a SOCKS5 proxy");
    tab_until(app.as_ref(), &socks, "the SOCKS5 switch", 40);

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        route(&app),
        Screen::Settings.discriminant(),
        "Escape goes back"
    );
    assert_one_focus(&app, "back on Settings");

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        route(&app),
        Screen::Home.discriminant(),
        "the next Escape goes Home"
    );
    assert_one_focus(&app, "Home");
}

/// The review door: counts the drafts; nothing else is used.
#[derive(Default)]
struct CountDoor {
    drafts: Mutex<usize>,
}

impl ReviewDoor for CountDoor {
    fn draft_send(
        &self,
        _req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        *self.drafts.lock().unwrap() += 1;
    }
    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }
    fn confirm(
        &self,
        _id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
    }
}

const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

/// Send: an amount typed (the focus in the amount box), Next, the Core's
/// draft opens the review sheet (the form is hidden); Escape (a real key)
/// cancels it, and the focus is back on Next, the sheet's opener.
#[test]
fn send_amount_then_review_sheet_escape_returns_to_next() {
    let (app, app_vm) = app_at(Screen::Home, 1024.0, 900.0);
    let door = Arc::new(CountDoor::default());
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn, Some(&app_vm));
    app_vm.lock().expect("vm").set_asset_review(review.clone());
    send_vm.lock().unwrap().set_spendable(500_000_000); // 5 RTM
    click(app.as_ref(), &control(app.as_ref(), "Send")); // Home's Send button
    pump();
    assert_eq!(route(&app), Screen::Send.discriminant());
    let first = one_ring(&app, "the Send form on arrival");
    assert!(
        first.marks(&Bx::of(&control(app.as_ref(), "Address"))),
        "the form's first field holds the focus"
    );

    type_into(
        app.as_ref(),
        &control(app.as_ref(), "Address"),
        REGTEST_ADDR,
    );
    type_into(app.as_ref(), &control(app.as_ref(), "Amount (RTM)"), "2");
    pump();
    let next = control(app.as_ref(), "Next");
    click(app.as_ref(), &next);
    assert_eq!(
        *door.drafts.lock().unwrap(),
        1,
        "Next asked the door for a draft"
    );

    // The Core's answer, the way production delivers it (P5-FX-010).
    let tx = app_vm.lock().expect("vm").results_sender();
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    {
        let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
        let draft = Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            outputs: vec![ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00],
                address: Some(address),
                value_sats: Some(200_000_000),
                is_ours: false,
                asset: None,
            }],
            miner_fee_sats: 20_000,
            special_fee_sats: None,
            size_bytes: 226,
            warnings: Vec::new(),
            change_index: None,
            asset_change_index: None,
        };
        let mut sg = send_vm.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(draft), true);
    }
    assert!(
        app_vm.lock().expect("vm").pump_results(),
        "the sheet-open result pumped"
    );
    pump();
    assert_eq!(
        route(&app),
        Screen::SendReview.discriminant(),
        "the review sheet"
    );
    // P6-W31 (the focus join): the sheet's password box holds the focus on
    // arrival (it was the root scope before — the sheet never joined
    // focus-current()).
    let arrived = one_ring(&app, "the review sheet on arrival");
    assert!(
        arrived.marks(&Bx::of(&control(app.as_ref(), "Password"))),
        "the review sheet's password box holds the focus (ring {arrived:?})"
    );

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        route(&app),
        Screen::Send.discriminant(),
        "Escape cancels the sheet"
    );
    let ring = one_ring(&app, "back on the form");
    assert!(
        ring.marks(&Bx::of(&control(app.as_ref(), "Next"))),
        "the focus is back on Next, the sheet's opener"
    );
}

// ── Home rows open the transaction ─────────────────────────────────────────

/// A Home recent-activity row opens its transaction by a click and by Enter
/// (Tab to the row list, Return).
#[test]
fn home_row_opens_the_tx_by_click_and_by_enter() {
    let (app, vm) = app_at(Screen::Home, 1024.0, 900.0);
    feed_home(&vm, &[4]);
    let row = control(app.as_ref(), "Open transaction details");
    click(app.as_ref(), &row);
    pump();
    assert_eq!(
        route(&app),
        Screen::TxDetail.discriminant(),
        "a click opens the transaction"
    );
    assert_one_focus(&app, "the tx detail");

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(route(&app), Screen::Home.discriminant());
    assert_one_focus(&app, "back Home");

    let row = control(app.as_ref(), "Open transaction details");
    tab_until(app.as_ref(), &row, "the Home row list", 40);
    press_key(app.as_ref(), Key::Return);
    pump();
    assert_eq!(
        route(&app),
        Screen::TxDetail.discriminant(),
        "Enter opens the transaction"
    );
}

// ── P6-W31: finding 309 (what was left of 031) ─────────────────────────────

/// Whether an element with this accessible label renders.
pub(crate) fn shown(c: &impl ElementRoot, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(c, label)
        .next()
        .is_some()
}

// ── P6-X121: a field is one Tab stop; a refused onboarding form ────────────

/// The label of the text box that holds the focus, `None` on another control.
pub(crate) fn focused_box(app: &App) -> Option<String> {
    let ring = one_ring(app, "focused_box");
    app.root_element()
        .query_descendants()
        .match_predicate(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .find_all()
        .iter()
        .find(|e| ring.holds(&Bx::of(e)))
        .and_then(|e| e.accessible_label())
        .map(|l| l.to_string())
}

/// One Tab press from each stop to the next, then one Shift+Tab press each
/// back. `stops` are the text boxes' labels, "" for any other control.
pub(crate) fn tab_walk(app: &App, stops: &[&str]) {
    let at = |want: &str, how: &str| {
        pump();
        assert_eq!(focused_box(app).unwrap_or_default(), want, "{how} {want:?}");
    };
    click(app, &control(app, stops[0]));
    at(stops[0], "the click focuses");
    for want in &stops[1..] {
        press_key(app, Key::Tab);
        at(want, "one Tab press to");
    }
    for want in stops.iter().rev().skip(1) {
        press_key(app, Key::Backtab);
        at(want, "one Shift+Tab press to");
    }
}

/// The text boxes of the onboarding forms are one Tab press apart, both ways
/// (the owner, 11-29: two or three); the rows between them keep their stop.
#[test]
fn create_boxes_are_one_tab_press_apart() {
    let (app, _vm) = app_at(Screen::OnboardingCreate, 1024.0, 1200.0);
    tab_walk(
        &app,
        &["Wallet name", "Vault password", "Repeat the password"],
    );
}

#[test]
fn restore_boxes_are_one_tab_press_apart() {
    let (app, _vm) = app_at(Screen::OnboardingRestore, 1024.0, 1200.0);
    // The word count chips are the stop before the passphrase.
    tab_walk(
        &app,
        &[
            "Wallet name",
            "Vault password",
            "Repeat the password",
            "Your 12 or 24 words",
            "",
            "Passphrase (optional)",
        ],
    );
}

#[test]
fn import_boxes_are_one_tab_press_apart() {
    let (app, _vm) = app_at(Screen::OnboardingImportChoose, 1024.0, 1200.0);
    // P6-X165: the source cards left the form — each page opens on one
    // source (the chooser's row), and the form's Cancel comes back for
    // the next. After the passwords come the source's own stops (the
    // Choose button, or its box and the date row), then Private, Fast and
    // Cancel ("" = a stop that is no text box).
    for (row, rest) in [
        ("Dump file", &["", "", "", ""][..]),
        ("WIF", &["WIF private key", "", "", "", "", ""][..]),
        ("xpub", &["Account xpub (watch-only)", "", "", "", ""][..]),
    ] {
        click(app.as_ref(), &control(app.as_ref(), row));
        pump();
        let head = ["Wallet name", "Vault password", "Repeat the password"];
        tab_walk(&app, &[&head[..], rest].concat());
        click(app.as_ref(), &control(app.as_ref(), "Cancel"));
        pump();
    }
}

/// The eye is no Tab stop; a click or the screen reader's press on it works
/// and leaves the focus in the box. A click beside the box's text line types
/// into the box as well.
#[test]
fn the_password_eye_is_no_tab_stop_and_keeps_its_button() {
    let (app, _vm) = app_at(Screen::OnboardingCreate, 1024.0, 900.0);
    let pw = control(app.as_ref(), "Vault password");
    click(app.as_ref(), &pw);
    press_key(app.as_ref(), Key::Tab);
    pump();
    assert_eq!(focused_box(&app).as_deref(), Some("Repeat the password"));
    let b = Bx::of(&pw);
    let position = slint::LogicalPosition::new(b.x - 6.0, b.y - 4.0);
    let button = PointerEventButton::Left;
    for e in [
        slint::platform::WindowEvent::PointerPressed { position, button },
        slint::platform::WindowEvent::PointerReleased { position, button },
    ] {
        app.window().dispatch_event(e);
    }
    pump();
    assert_eq!(focused_box(&app).as_deref(), Some("Vault password"));
    click(app.as_ref(), &control(app.as_ref(), "Show password"));
    pump();
    let eye = control(app.as_ref(), "Hide password");
    assert_eq!(focused_box(&app).as_deref(), Some("Vault password"));
    type_keys_focused(app.as_ref(), "typed-on");
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_password(),
        "typed-on"
    );
    eye.invoke_accessible_default_action();
    pump();
    assert!(shown(app.as_ref(), "Show password"), "hidden again");
}

/// Wheel the form (`scroll`, its Flickable's id) by `step` until the control
/// labelled `label` is whole inside it.
pub(crate) fn wheel_to(app: &App, scroll: &str, label: &str, step: f32) -> ElementHandle {
    let form = ElementHandle::find_by_element_id(app, scroll)
        .next()
        .expect("the form's Flickable");
    for _ in 0..80 {
        let el = ElementHandle::find_by_accessible_label(app, label)
            .find(|e| e.accessible_role() != Some(AccessibleRole::Text));
        if let Some(el) = el
            && Bx::of(&form).holds(&Bx::of(&el))
        {
            return el;
        }
        form.scroll(0.0, step);
        // Past the wheel's 180 ms glide: a click lands where it is measured.
        for _ in 0..10 {
            mock_elapsed_time(Duration::from_millis(30));
        }
    }
    panic!("{label:?} never came into view");
}

/// P6-X121 item 1 on one onboarding form (its `screen` component) at 480x360:
/// the repeat box says its mismatch when it loses the focus, which stays
/// where the user took it; a press on `button`, scrolled to, brings the whole
/// repeat field back into view with the keyboard focus, and the line beside
/// the button stands until the field is edited. `rest` fills what else the
/// form needs. `password` passes the checklist.
pub(crate) fn wrong_repeat_case(
    app: &App,
    screen: &str,
    button: &str,
    password: &str,
    rest: impl Fn(&str),
) {
    const REPEAT: &str = "Repeat the password";
    const LINE: &str = "Check the fields marked in red.";
    let scroll = format!("{screen}::steps-scroll");
    type_into(app, &control(app, "Wallet name"), "Test wallet");
    type_into(app, &control(app, "Vault password"), password);
    type_into(app, &control(app, REPEAT), "wrong-repeat");
    pump();
    let said = control(app, REPEAT).accessible_description();
    assert_eq!(said.as_deref(), Some(""), "nothing while it has the focus");
    press_key(app, Key::Tab);
    pump();
    pump();
    let after_tab = focused_box(app);
    assert_ne!(after_tab.as_deref(), Some(REPEAT), "the focus went on");
    let cf = wheel_to(app, &scroll, REPEAT, 24.0);
    let said = cf.accessible_description().unwrap_or_default();
    assert!(said.contains("match"), "the blur says it: {said:?}");
    rest(&scroll);

    // The button: in the form, or in the fixed footer below it (the restore
    // screen's bar, and P6-X135's import bar) — then it never needs a wheel.
    let press = || {
        let in_footer = [
            "OnboardingRestoreScreen::footer",
            "OnboardingImportScreen::footer",
        ]
        .iter()
        .any(|id| ElementHandle::find_by_element_id(app, id).count() > 0);
        if in_footer {
            control(app, button)
        } else {
            wheel_to(app, &scroll, button, -24.0)
        }
    };
    let btn = press();
    let before = Bx::of(&btn);
    assert!(shown(app, LINE), "the line stands from the blur on");
    click(app, &btn);
    pump();
    pump();
    assert_eq!(focused_box(app).as_deref(), Some(REPEAT), "the first error");
    let view = ElementHandle::find_by_element_id(app, &scroll)
        .next()
        .expect("the form");
    let field = ElementHandle::find_by_element_id(app, &format!("{screen}::cf-field"))
        .next()
        .expect("the repeat field");
    assert!(
        Bx::of(&view).holds(&Bx::of(&field)),
        "the whole field is in view: {:?} in {:?}",
        Bx::of(&field),
        Bx::of(&view)
    );
    let btn = press();
    assert!(shown(app, LINE), "the line stands after the press");
    let line = ElementHandle::find_by_accessible_label(app, LINE)
        .next()
        .expect("the line");
    let (b, l) = (Bx::of(&btn), Bx::of(&line));
    assert!(l.y < b.y + b.h && b.y < l.y + l.h, "beside: {b:?} {l:?}");
    assert!(
        l.x >= b.x + b.w && l.x + l.w <= 480.0,
        "beside: {b:?} {l:?}"
    );

    let cf = wheel_to(app, &scroll, REPEAT, 24.0);
    type_into(app, &cf, password);
    pump();
    let btn = press();
    assert!(!shown(app, LINE), "the line goes with the error");
    assert!(
        (Bx::of(&btn).x - before.x).abs() < 0.75,
        "the button keeps its place"
    );
}

/// Item 1: a disabled password box's Show/Hide stays shut — its accessible
/// action (the assistive-tech press) no longer flips it past `disabled`, and
/// Tab does not stop on it.
#[test]
fn a_disabled_password_box_keeps_show_hide_shut() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.set_password(true);
    host.set_reveal_toggle(true);
    host.set_disabled(true);
    host.show().expect("show");
    pump();
    let eye = ElementHandle::find_by_accessible_label(&host, "Show password")
        .next()
        .expect("the toggle renders");
    eye.invoke_accessible_default_action();
    pump();
    assert!(
        !host.get_revealed(),
        "the accessible press flips a disabled box's toggle"
    );
    for _ in 0..4 {
        press_key(&host, Key::Tab);
        pump();
        assert!(rings(&host).is_empty(), "Tab stops in a disabled field");
    }
}

/// Item 2: the selected rail row's focus ring shows against the row's
/// accent fill. On Home its row is the lit one; Tab reaches it, and the
/// ring's colour is ≥ 3:1 against the fill (it was the fill's own colour in
/// Classic Light, Blue Light and Blue Dark: 1:1). The selected ring is drawn
/// in `on-accent`, inside the fill; every palette's `on-accent` is ≥ 3:1
/// against its `accent` (the click-rule keeps a test from switching schemes,
/// so the six palettes are read, as the token test above does).
#[test]
fn the_selected_rail_rows_ring_differs_from_its_fill_in_every_scheme() {
    let (app, _vm) = app_at(Screen::Home, 1024.0, 900.0);
    let home = rail_row(&app, "Home");
    assert_eq!(home.accessible_checked(), Some(true), "Home is the lit row");
    tab_until(app.as_ref(), &home, "the lit Home row", 40);
    let (ring, fill) = (
        app.get_rail_home_ring_color(),
        app.get_rail_home_fill_color(),
    );
    let ratio = contrast(ring, fill);
    assert!(
        ratio >= 3.0,
        "the lit row's ring on its fill is {ratio:.2}:1 (ring {ring:?}, fill {fill:?})"
    );
    let theme = app.global::<Theme>();
    for (name, p) in [
        ("classic light", theme.get_classic_light()),
        ("classic dark", theme.get_classic_dark()),
        ("blue light", theme.get_blue_light()),
        ("blue dark", theme.get_blue_dark()),
        ("ink light", theme.get_ink_light()),
        ("ink dark", theme.get_ink_dark()),
    ] {
        let r = contrast(p.on_accent, p.accent);
        assert!(
            r >= 3.0,
            "{name}: the lit row's ring on its fill is {r:.2}:1"
        );
    }
}

/// Item 3: at 480x360 Home scrolls as one page, so the recent rows' inner
/// list never moves. Tab into the rows (the runtime scrolls the focused list
/// into view), then wheel the page back until only the first row is left
/// inside it, the others below the fold (the list keeps the focus while a
/// part of it shows; Slint drops the focus of an element scrolled wholly out
/// of view). Then Down through all five and Up back: the ringed row is inside
/// the page's viewport every time. The old `moved(i)` scrolled only the inner
/// list, so Down left the ring on a row below the fold, clipped away.
#[test]
fn home_rows_stay_in_view_at_480x360_while_the_keyboard_moves() {
    let (app, vm) = app_at(Screen::Home, 480.0, 360.0);
    feed_home(&vm, &[1, 2, 3, 4, 5]);
    let page_el = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::page-flick")
        .next()
        .expect("Home's page");
    let page = Bx::of(&page_el);
    // The rows the page shows whole (a row scrolled away is not found).
    let rows_in_page = || -> usize {
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
            .map(|e| Bx::of(&e))
            .filter(|b| page.holds(b))
            .count()
    };
    let row_ring = |at: &str| -> Bx {
        let r = rings(app.as_ref());
        assert_eq!(
            r.len(),
            1,
            "{at}: one ring shows (a ringed row below the fold is clipped away: rings {r:?})"
        );
        assert!(
            page.holds(&r[0]),
            "{at}: the ringed row is inside the page viewport (ring {:?}, page {page:?})",
            r[0]
        );
        r[0]
    };
    let mut entered = false;
    for _ in 0..40 {
        press_key(app.as_ref(), Key::Tab);
        pump();
        let rows: Vec<Bx> =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
                .map(|e| Bx::of(&e))
                .collect();
        if rings(app.as_ref())
            .first()
            .is_some_and(|r| rows.iter().any(|b| r.marks(b)))
        {
            entered = true;
            break;
        }
    }
    assert!(entered, "Tab reaches the recent rows");
    row_ring("the first row");
    assert_eq!(rows_in_page(), 5, "after the Tab all five rows show");
    // The wheel, a notch at a time (a positive delta scrolls up; each notch
    // animates 180 ms), until only the first row is left inside the page.
    for _ in 0..60 {
        if rows_in_page() == 1 {
            break;
        }
        page_el.scroll(0.0, 12.0);
        mock_elapsed_time(Duration::from_millis(250));
        pump();
    }
    assert_eq!(
        rows_in_page(),
        1,
        "the wheel leaves the first row inside the page, the rest below the fold"
    );
    row_ring("the first row after the wheel");
    for i in 1..5 {
        press_key(app.as_ref(), Key::DownArrow);
        pump();
        row_ring(&format!("Down to row {}", i + 1));
    }
    for i in (0..4).rev() {
        press_key(app.as_ref(), Key::UpArrow);
        pump();
        row_ring(&format!("Up to row {}", i + 1));
    }
}

// ── P6-W31: the screens that never joined focus-current() ──────────────────

/// A one-output regtest draft (2 RTM to `REGTEST_ADDR`); a future draft
/// carries its special fee.
fn regtest_draft(id: u64, special_fee_sats: Option<u64>) -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(id),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00],
            address: Some(address),
            value_sats: Some(200_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: 20_000,
        special_fee_sats,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: None,
        asset_change_index: None,
    }
}

/// The door posts the sheet-open result and the draft apart (vm/send.rs:
/// SendSheetOpen on the result channel, the draft through the event loop), so
/// the review's route can come before its draft. The panel is hidden then and
/// the root keeps the focus (Escape works); when the draft lands the panel
/// shows and its password box takes the focus (it stayed on the root before:
/// the route change had already asked, and found no panel).
#[test]
fn review_draft_landing_after_its_route_focuses_the_password_box() {
    let (app, app_vm) = app_at(Screen::Home, 1024.0, 900.0);
    let door = Arc::new(CountDoor::default());
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn, Some(&app_vm));
    app_vm.lock().expect("vm").set_asset_review(review.clone());
    send_vm.lock().unwrap().set_spendable(500_000_000); // 5 RTM
    click(app.as_ref(), &control(app.as_ref(), "Send")); // Home's Send button
    pump();
    type_into(
        app.as_ref(),
        &control(app.as_ref(), "Address"),
        REGTEST_ADDR,
    );
    type_into(app.as_ref(), &control(app.as_ref(), "Amount (RTM)"), "2");
    pump();
    click(app.as_ref(), &control(app.as_ref(), "Next"));
    // The sheet-open result first, the draft after it.
    let tx = app_vm.lock().expect("vm").results_sender();
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    assert!(
        app_vm.lock().expect("vm").pump_results(),
        "the sheet-open result pumped"
    );
    pump();
    assert_eq!(
        route(&app),
        Screen::SendReview.discriminant(),
        "the review sheet's route"
    );
    assert!(
        app.get_root_focused(),
        "before the draft is in, the root holds the focus"
    );
    {
        let mut sg = send_vm.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(regtest_draft(7, None)), true);
    }
    pump();
    let ring = one_ring(&app, "the review sheet once its draft is in");
    assert!(
        ring.marks(&Bx::of(&control(app.as_ref(), "Password"))),
        "the password box takes the focus when the draft lands (ring {ring:?})"
    );
}

/// Route 11 (the future review) never joined focus-current(). On the review
/// sheet, "Make this a Future", a block count and "Build future send" (real
/// clicks and typing) open the future review, and its password box holds
/// the focus on arrival, as route 10's does (it was the root scope before).
#[test]
fn future_review_arrival_focuses_the_password_box() {
    let (app, app_vm) = app_at(Screen::Home, 1024.0, 900.0);
    let door = Arc::new(CountDoor::default());
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn, Some(&app_vm));
    app_vm.lock().expect("vm").set_asset_review(review.clone());
    send_vm.lock().unwrap().set_spendable(500_000_000); // 5 RTM
    click(app.as_ref(), &control(app.as_ref(), "Send")); // Home's Send button
    pump();
    type_into(
        app.as_ref(),
        &control(app.as_ref(), "Address"),
        REGTEST_ADDR,
    );
    type_into(app.as_ref(), &control(app.as_ref(), "Amount (RTM)"), "2");
    pump();
    click(app.as_ref(), &control(app.as_ref(), "Next"));
    // The Core's answers, the way production delivers them (P5-FX-010).
    let tx = app_vm.lock().expect("vm").results_sender();
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    {
        let mut sg = send_vm.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(regtest_draft(7, None)), true);
    }
    assert!(app_vm.lock().expect("vm").pump_results());
    pump();
    assert_eq!(
        route(&app),
        Screen::SendReview.discriminant(),
        "the review sheet"
    );

    click(app.as_ref(), &control(app.as_ref(), "Make this a Future"));
    pump();
    type_into(
        app.as_ref(),
        &control(app.as_ref(), "Unlock after (blocks)"),
        "100",
    );
    pump();
    click(app.as_ref(), &control(app.as_ref(), "Build future send"));
    assert_eq!(
        *door.drafts.lock().unwrap(),
        2,
        "Build asked the door for the future draft"
    );
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: true });
    {
        let mut rg = review.lock().unwrap();
        send::apply_draft_result(&app, &mut rg, Ok(regtest_draft(8, Some(30_000))), true);
    }
    assert!(
        app_vm.lock().expect("vm").pump_results(),
        "the future sheet-open result pumped"
    );
    pump();
    assert_eq!(
        route(&app),
        Screen::SendReviewFuture.discriminant(),
        "the future review"
    );
    let ring = one_ring(&app, "the future review on arrival");
    assert!(
        ring.marks(&Bx::of(&control(app.as_ref(), "Password"))),
        "the future review's password box holds the focus (ring {ring:?})"
    );
}

/// Route 22 (P6-V26b), retargeted by P6-X165: the chooser's "Raptor Lite
/// backup file" row (a real click) opens the restore-from-backup screen
/// with the focus on its first control, "Choose wallet file…".
#[test]
fn restore_from_backup_arrival_focuses_choose_file() {
    let (app, _vm) = app_at(Screen::OnboardingWelcome, 1024.0, 900.0);
    click(
        app.as_ref(),
        &control(app.as_ref(), "Import a Key or Wallet"),
    );
    pump();
    click(
        app.as_ref(),
        &control(app.as_ref(), "Raptor Lite backup file"),
    );
    pump();
    assert_eq!(
        route(&app),
        Screen::OnboardingRestoreBackup.discriminant(),
        "the restore-from-backup screen"
    );
    let ring = one_ring(&app, "restore-from-backup on arrival");
    assert!(
        ring.marks(&Bx::of(&control(app.as_ref(), "Choose wallet file…"))),
        "\"Choose wallet file…\" holds the focus (ring {ring:?})"
    );
}

/// Left from V28: an onboarding screen's root is not a Tab stop of its own.
/// Every Tab on the screen, round the whole cycle, puts the ring on a
/// control — never on the ringless root scope.
fn onboarding_tab_cycle_has_no_ringless_stop(screen: Screen) {
    let (app, _vm) = app_at(screen, 1024.0, 900.0);
    for i in 1..=40 {
        press_key(app.as_ref(), Key::Tab);
        pump();
        let r = rings(app.as_ref());
        assert_eq!(
            r.len(),
            1,
            "{screen:?}: Tab {i} leaves one ring (rings {r:?}, root scope {})",
            app.get_root_focused()
        );
    }
}

#[test]
fn tab_cycle_create_has_no_ringless_stop() {
    onboarding_tab_cycle_has_no_ringless_stop(Screen::OnboardingCreate);
}

#[test]
fn tab_cycle_restore_has_no_ringless_stop() {
    onboarding_tab_cycle_has_no_ringless_stop(Screen::OnboardingRestore);
}

#[test]
fn tab_cycle_import_has_no_ringless_stop() {
    onboarding_tab_cycle_has_no_ringless_stop(Screen::OnboardingImport);
}

#[test]
fn tab_cycle_services_has_no_ringless_stop() {
    onboarding_tab_cycle_has_no_ringless_stop(Screen::OnboardingServices);
}

#[test]
fn tab_cycle_restore_backup_has_no_ringless_stop() {
    onboarding_tab_cycle_has_no_ringless_stop(Screen::OnboardingRestoreBackup);
}

/// Left from V28: the restore form's Private / Fast cards are reachable by
/// keyboard. Tab reaches Fast (the ring marks the card), Space picks it, and
/// Left / Right move the pick and the ring between the two.
#[test]
fn restore_mode_cards_take_tab_space_and_arrows() {
    let (app, _vm) = app_at(Screen::OnboardingRestore, 1024.0, 900.0);
    let checked = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .find(|e| e.accessible_role() == Some(AccessibleRole::RadioButton))
            .and_then(|e| e.accessible_checked())
    };
    let fast = control(app.as_ref(), "Fast");
    tab_until(app.as_ref(), &fast, "the Fast card", 60);
    press_key(app.as_ref(), Key::Space);
    pump();
    assert_eq!(checked("Fast"), Some(true), "Space picks Fast");
    assert_eq!(checked("Private"), Some(false));
    press_key(app.as_ref(), Key::LeftArrow);
    pump();
    assert_eq!(checked("Private"), Some(true), "Left picks Private");
    let ring = one_ring(&app, "after Left");
    assert!(
        ring.marks(&Bx::of(&control(app.as_ref(), "Private"))),
        "the ring moved to Private (ring {ring:?})"
    );
    press_key(app.as_ref(), Key::RightArrow);
    pump();
    assert_eq!(checked("Fast"), Some(true), "Right picks Fast again");
}

/// P6-W36 (delta review a3 F1): a pointer click on the other card leaves no
/// stale ring (Tab to Fast, then a click on Private: no ring on either card),
/// and each card's radio (role, label, state) is its keyboard stop, the
/// element that holds the focus, whose default action picks the card. Red:
/// `private-click` cleared only Private's flag, so Fast kept its ring; the
/// radio was the pointer TouchArea, which never holds the focus.
#[test]
fn restore_mode_cards_drop_a_stale_ring_and_the_radio_is_the_focused_stop() {
    let (app, _vm) = app_at(Screen::OnboardingRestore, 1024.0, 900.0);
    let fast = control(app.as_ref(), "Fast");
    tab_until(app.as_ref(), &fast, "the Fast card", 60);
    let private = control(app.as_ref(), "Private");
    click(app.as_ref(), &private);
    pump();
    assert_eq!(
        control(app.as_ref(), "Private").accessible_checked(),
        Some(true),
        "the click picks Private"
    );
    let cards = [Bx::of(&fast), Bx::of(&private)];
    let r = rings(app.as_ref());
    assert!(
        !r.iter().any(|b| cards.iter().any(|c| b.marks(c))),
        "no ring on either card after a pointer click (rings {r:?})"
    );

    for (label, other) in [("Fast", "Private"), ("Private", "Fast")] {
        let card = control(app.as_ref(), label);
        assert_eq!(
            card.type_name().as_deref(),
            Some("ModeCardKeys"),
            "the {label} radio is the card's keyboard stop"
        );
        card.invoke_accessible_default_action();
        pump();
        assert_eq!(
            control(app.as_ref(), label).accessible_checked(),
            Some(true),
            "the default action picks {label}"
        );
        assert_eq!(
            control(app.as_ref(), other).accessible_checked(),
            Some(false)
        );
    }
}
