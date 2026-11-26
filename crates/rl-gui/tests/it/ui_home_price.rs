//! P6-X39: Home's fiat line follows the wallet's currency, and holds `≈ —`
//! (with a hover tip) while no price is available, through the real
//! controls: the Settings rail item, the currency chips, the "Show RTM
//! prices" switch + "Save services", the Home rail item and a pointer hover.
//!
//! Before: a currency change never looked the price up again (the 5-minute
//! gate kept the old currency's figure), and a lookup that failed hid the
//! line until a Home visit after the gate — switching back to USD did not
//! bring it back (Michael, 11-26, Windows build b60c928f).
//!
//! One real node-less Core per test (the `ui_security` pattern: a fresh
//! regtest dir, a created wallet, nothing listening on the port) and a fake
//! price source (`AppVm::set_price_source`): it reads the wallet's real price
//! setting through Core and answers from a table per currency — no network.
//! A currency missing from the table fails, as CoinGecko's HTTP 429 does.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core_guard::StopOnDrop;
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CoreError, CreateWallet, FiatPrice, SecretString, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::price::{PriceSource, price_reply_with};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, PRICE_RETRY};
use slint::ComponentHandle;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{LogicalPosition, LogicalSize, WindowSize};

const PLACEHOLDER: &str = "≈ —";
const TIP: &str = "Price not available right now. Trying again in a few minutes.";

/// The fake price server: one price per currency; a currency without one
/// fails the lookup. `asked` counts the lookups (no hammering on a failure).
#[derive(Default)]
struct FakePrices {
    table: HashMap<String, f64>,
    asked: usize,
}

type Prices = Arc<Mutex<FakePrices>>;

fn prices(table: &[(&str, f64)]) -> Prices {
    Arc::new(Mutex::new(FakePrices {
        table: table.iter().map(|(c, p)| ((*c).to_owned(), *p)).collect(),
        asked: 0,
    }))
}

/// The fake source: the wallet's real price setting (off: no lookup), then
/// the table for the wallet's currency.
fn fake_source(prices: &Prices) -> PriceSource {
    let prices = Arc::clone(prices);
    Arc::new(move |core, rt| {
        price_reply_with(core, rt, |_, _, currency| {
            let mut p = prices.lock().expect("prices lock");
            p.asked += 1;
            p.table.get(currency).map(|&price| FiatPrice {
                price,
                currency: currency.to_owned(),
            })
        })
    })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rl-gui-ui-home-price-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// One real node-less Core on a fresh regtest dir with a created (open)
/// wallet. Price lookups are on by default (Settings → Services).
fn real_core(tag: &str) -> (CoreHandle, PathBuf) {
    let dir = temp_dir(tag);
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 18446)]))
        .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let (ctx, crx) = std::sync::mpsc::channel::<Result<WalletInfo, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "price-test".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = ctx.send(res.and_then(|r| r));
        },
    );
    crx.recv_timeout(Duration::from_secs(60))
        .expect("create_wallet returns")
        .expect("the wallet is created");
    (handle, dir)
}

/// The wallet's persisted currency, read through Core.
fn persisted_currency(handle: &CoreHandle) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    handle.call(
        |core, rt| {
            rt.block_on(core.settings())
                .map(|s| s.services.fiat_currency)
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    rx.recv_timeout(Duration::from_secs(30))
        .expect("the settings read returns")
        .expect("the call runs")
        .expect("the settings read")
}

fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// The app on Home, wired to `handle`, with the fake price source installed
/// before anything looks a price up. Tall enough for the Services card.
fn app_on_home(handle: &CoreHandle, prices: &Prices) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: 1024.0,
        height: 1600.0,
    }));
    for _ in 0..8 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_price_source(fake_source(prices));
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

/// Apply the VM's results (and let the UI run) until `pred` holds.
fn pump_until(
    app: &rl_gui::App,
    vm: &Rc<Mutex<AppVm>>,
    what: &str,
    pred: impl Fn(&rl_gui::App, &AppVm) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let done = {
            let mut v = vm.lock().expect("vm lock");
            let _ = v.pump_results();
            pred(app, &v)
        };
        pump();
        if done {
            return;
        }
        assert!(Instant::now() < deadline, "not reached within 20 s: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Apply results for a while (no condition): lets a landed Core answer in.
fn settle(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    let until = Instant::now() + Duration::from_millis(400);
    pump_until(app, vm, "settle", |_, _| Instant::now() >= until);
}

fn fiat_text(app: &rl_gui::App) -> String {
    app.global::<rl_gui::Home>().get_fiat_text().to_string()
}

/// The fiat line on screen reads `text` (the Home card shows it).
fn wait_for_line(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, text: &str, what: &str) {
    pump_until(app, vm, what, |app, _| {
        let g = app.global::<rl_gui::Home>();
        g.get_fiat_visible() && g.get_fiat_text().as_str() == text
    });
    assert!(
        line(app, text).is_some(),
        "{what}: the line \"{text}\" renders on Home"
    );
}

/// The fiat line element reading `text` (role text; its description is the tip).
fn line(app: &rl_gui::App, text: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, text)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
}

fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

/// A rail item ("Home", "Settings"): a real click.
fn go(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, item: &str, screen: Screen) {
    by_label(app, item, AccessibleRole::ListItem).mock_single_click(PointerEventButton::Left);
    pump_until(app, vm, item, |app, _| {
        app.get_route_mirror() == screen.discriminant()
    });
}

/// A currency chip on Settings ("EUR", "USD"): a real click, then wait for
/// Core to persist it and for the VM to take the answer in.
fn pick_currency(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, handle: &CoreHandle, chip: &str) {
    by_label(app, chip, AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    let code = chip.to_lowercase();
    let deadline = Instant::now() + Duration::from_secs(20);
    while persisted_currency(handle) != code {
        settle(app, vm);
        assert!(Instant::now() < deadline, "{chip} was not saved");
    }
    settle(app, vm);
}

fn hover(app: &rl_gui::App, el: &ElementHandle) {
    let p = el.absolute_position();
    let s = el.size();
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    });
}

/// The placeholder's tip box is on screen (the search skips hidden items).
fn tip_showing(app: &rl_gui::App) -> bool {
    ElementHandle::find_by_element_id(app, "AvailableCard::fiat-tip-box")
        .next()
        .is_some()
}

fn finish(handle: CoreHandle, dir: PathBuf) {
    handle.stop();
    let _ = std::fs::remove_dir_all(dir);
}

/// Change the currency (Settings chip), back on Home the line shows the new
/// currency's figure. Red on base: the 5-minute gate kept "≈ $0.00".
#[test]
fn a_currency_change_shows_the_new_currencys_figure() {
    let (handle, dir) = real_core("change");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042), ("eur", 0.0039)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    go(&app, &vm, "Settings", Screen::Settings);
    pick_currency(&app, &vm, &handle, "EUR");
    go(&app, &vm, "Home", Screen::Home);
    wait_for_line(
        &app,
        &vm,
        "≈ €0.00",
        "Home shows the EUR figure after the change",
    );
    finish(handle, dir);
}

/// Michael's case: the new currency's lookup fails (as CoinGecko's 429 did)
/// after a while on Settings, so the line holds `≈ —`; switching back to USD
/// brings the USD figure back at once. Red on base: the failed lookup hid the
/// line, and switching back did not look again (the gate after a failure).
#[test]
fn b_switching_back_to_usd_after_a_failed_lookup_brings_usd_back() {
    let (handle, dir) = real_core("back");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    go(&app, &vm, "Settings", Screen::Settings);
    pick_currency(&app, &vm, &handle, "EUR");
    // Five minutes on Settings: the old schedule's gate is open again.
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(vm::PRICE_REFRESH);
    go(&app, &vm, "Home", Screen::Home);
    wait_for_line(
        &app,
        &vm,
        PLACEHOLDER,
        "no EUR price: the placeholder holds the line",
    );

    go(&app, &vm, "Settings", Screen::Settings);
    pick_currency(&app, &vm, &handle, "USD");
    go(&app, &vm, "Home", Screen::Home);
    wait_for_line(
        &app,
        &vm,
        "≈ $0.00",
        "switching back to USD brings the USD figure back",
    );
    finish(handle, dir);
}

/// No price at all (offline, the server refusing): `≈ —` with the tip as its
/// description and, on hover (after the kit's 300 ms), the tip box. The
/// lookup is not repeated at once; on the retry schedule (no navigation) a
/// recovered source replaces the placeholder and the tip goes away.
#[test]
fn c_no_price_shows_the_placeholder_and_tip_and_d_a_retry_replaces_it() {
    let (handle, dir) = real_core("placeholder");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, PLACEHOLDER, "no price: the placeholder");
    pump_until(&app, &vm, "the failed lookup landed", |_, _| {
        prices.lock().expect("prices lock").asked >= 1
    });
    settle(&app, &vm);
    assert_eq!(fiat_text(&app), PLACEHOLDER);
    assert_eq!(app.global::<rl_gui::Home>().get_fiat_tip().as_str(), TIP);
    let el = line(&app, PLACEHOLDER).expect("the placeholder line");
    assert_eq!(el.accessible_description().as_deref(), Some(TIP));

    // The tip box: hidden at rest, shown after the hover delay.
    assert!(!tip_showing(&app), "no tip at rest");
    hover(&app, &el);
    mock_elapsed_time(Duration::from_millis(10));
    assert!(!tip_showing(&app), "the kit's 300 ms delay first");
    mock_elapsed_time(Duration::from_millis(300));
    assert!(tip_showing(&app), "the tip shows on hover");
    // Under the line, inside the window (one line, no wrap) at the design
    // width and at the 480 px minimum.
    for (w, h) in [(1024.0, 1600.0), (480.0, 360.0)] {
        app.window().set_size(WindowSize::Logical(LogicalSize {
            width: w,
            height: h,
        }));
        for _ in 0..4 {
            pump();
        }
        let el = line(&app, PLACEHOLDER).expect("the placeholder line");
        let tip = ElementHandle::find_by_element_id(app.as_ref(), "AvailableCard::fiat-tip-box")
            .next()
            .expect("the tip box");
        let (tp, ts) = (tip.absolute_position(), tip.size());
        let lp = el.absolute_position();
        assert!(
            tp.y >= lp.y + el.size().height,
            "{w}: the tip sits under the line"
        );
        assert!(
            tp.x >= 0.0 && tp.x + ts.width <= w,
            "{w}: the tip fits the window ({tp:?} {ts:?})"
        );
    }
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: 1024.0,
        height: 1600.0,
    }));
    pump();

    // No hammering: the failed lookup waits for the retry schedule.
    let asked = prices.lock().expect("prices lock").asked;
    settle(&app, &vm);
    assert_eq!(
        prices.lock().expect("prices lock").asked,
        asked,
        "no lookup before the retry"
    );
    assert_eq!(fiat_text(&app), PLACEHOLDER);

    // The server answers again; PRICE_RETRY later the pump looks again by
    // itself (Home stays shown) and the figure replaces the placeholder.
    prices
        .lock()
        .expect("prices lock")
        .table
        .insert("usd".to_owned(), 0.0042);
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(PRICE_RETRY);
    wait_for_line(&app, &vm, "≈ $0.00", "the retry replaces the placeholder");
    assert_eq!(app.global::<rl_gui::Home>().get_fiat_tip().as_str(), "");
    let el = line(&app, "≈ $0.00").expect("the figure line");
    assert_eq!(el.accessible_description().as_deref(), Some(""));
    mock_elapsed_time(Duration::from_millis(310));
    assert!(!tip_showing(&app), "no tip over a figure");
    finish(handle, dir);
}

/// Lookups off (Settings → Services "Show RTM prices", saved): no line at
/// all — no placeholder, no tip (the honest answer: nothing is looked up).
/// Back on, the saved switch looks the price up at once and Home shows the
/// figure again.
#[test]
fn e_lookups_off_hides_the_line_and_on_brings_it_back() {
    let (handle, dir) = real_core("off");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    for on in [false, true] {
        go(&app, &vm, "Settings", Screen::Settings);
        pump_until(&app, &vm, "the services section loads", |_, v| {
            let s = v.settings().services();
            s.load_state() == LoadState::Loaded && !s.save_in_flight()
        });
        by_label(&app, "Show RTM prices", AccessibleRole::Switch)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(
            app.global::<rl_gui::Settings>().get_services_fiat_price(),
            on
        );
        let asked = prices.lock().expect("prices lock").asked;
        by_label(&app, "Save services", AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump_until(&app, &vm, "the save lands", |_, v| {
            let s = v.settings().services();
            s.load_state() == LoadState::Loaded && !s.save_in_flight()
        });
        go(&app, &vm, "Home", Screen::Home);
        if on {
            pump_until(&app, &vm, "the saved switch looks again at once", |_, _| {
                prices.lock().expect("prices lock").asked > asked
            });
            wait_for_line(&app, &vm, "≈ $0.00", "lookups on again: the figure");
        } else {
            pump_until(&app, &vm, "off: the line goes", |app, _| {
                !app.global::<rl_gui::Home>().get_fiat_visible()
            });
            let g = app.global::<rl_gui::Home>();
            assert_eq!(g.get_fiat_text().as_str(), "", "off: no placeholder");
            assert_eq!(g.get_fiat_tip().as_str(), "", "off: no tip");
            assert!(line(&app, PLACEHOLDER).is_none());
            assert_eq!(
                prices.lock().expect("prices lock").asked,
                asked,
                "off: no lookup"
            );
        }
    }
    finish(handle, dir);
}
