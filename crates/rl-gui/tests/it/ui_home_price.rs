//! P6-X39: Home's fiat line follows the wallet's currency, and holds `≈ —`
//! (with a hover tip) while no price is available, through the real
//! controls: the Settings rail item, the currency chips, the "Show RTM
//! prices" switch + "Save services", the Home rail item and a pointer hover.
//!
//! Before: a currency change never looked the price up again (the 5-minute
//! gate kept the old currency's figure), and a lookup that failed hid the
//! line until a Home visit after the gate — switching back to USD did not
//! bring it back (the owner, 11-26, Windows build b60c928f).
//!
//! One real node-less Core per test (the `ui_security` pattern: a fresh
//! regtest dir, a created wallet, nothing listening on the port) and a fake
//! price source (`AppVm::set_price_source`): it reads the wallet's real price
//! setting through Core and answers from a table per currency — no network.
//! A currency missing from the table fails, as CoinGecko's HTTP 429 does.
//!
//! Review fixes (P6-X39-R, money): a fiat number typed on the Send form never
//! turns into an RTM amount. The price going away (a failed lookup, a
//! currency change) empties the box; the form is not on the lookup schedule;
//! a late answer for the old currency is dropped (the fake source can hold a
//! lookup on its Core lane until the test lets it go); lookups off make no
//! request however long Home is shown; "Save services" keeps a currency
//! picked in the same visit; an unreadable setting shows no line.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_into};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CoreError, CreateWallet, FiatPrice, SecretString, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::price::{PriceReply, PriceSource, price_reply_with};
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{CoreDoor, ReviewDoor};
use rl_gui::vm::{self, AppVm, PRICE_RETRY};
use slint::ComponentHandle;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{LogicalPosition, LogicalSize, WindowSize};

const PLACEHOLDER: &str = "≈ —";
const TIP: &str = "Price not available right now. Trying again in a few minutes.";

/// The fake price server: one price per currency; a currency without one
/// fails the lookup. `asked` counts the lookups (no hammering on a failure).
///
/// Blockable: while `hold` is set a lookup takes its answer from the table
/// as it arrives, then waits on its Core lane for a permit for its currency
/// (`release`): the answer reaches the app late, as a slow server's does.
#[derive(Default)]
struct FakePrices {
    table: HashMap<String, f64>,
    asked: usize,
    hold: bool,
    permits: HashMap<String, usize>,
    /// Lookups that arrived, per currency.
    arrived: HashMap<String, usize>,
    /// Lookups that answered, per currency.
    answered: HashMap<String, usize>,
}

impl FakePrices {
    fn arrived(&self, currency: &str) -> usize {
        self.arrived.get(currency).copied().unwrap_or(0)
    }
    fn answered(&self, currency: &str) -> usize {
        self.answered.get(currency).copied().unwrap_or(0)
    }
    /// Let one held lookup for `currency` answer.
    fn release(&mut self, currency: &str) {
        *self.permits.entry(currency.to_owned()).or_default() += 1;
    }
}

type Prices = Arc<Mutex<FakePrices>>;

fn prices(table: &[(&str, f64)]) -> Prices {
    Arc::new(Mutex::new(FakePrices {
        table: table.iter().map(|(c, p)| ((*c).to_owned(), *p)).collect(),
        ..FakePrices::default()
    }))
}

/// The fake source: the wallet's real price setting (off: no lookup), then
/// the table for the wallet's currency.
fn fake_source(prices: &Prices) -> PriceSource {
    let prices = Arc::clone(prices);
    Arc::new(move |core, rt| {
        price_reply_with(core, rt, |_, _, currency| {
            let answer = {
                let mut p = prices.lock().expect("prices lock");
                p.asked += 1;
                *p.arrived.entry(currency.to_owned()).or_default() += 1;
                p.table.get(currency).map(|&price| FiatPrice {
                    price,
                    currency: currency.to_owned(),
                })
            };
            // Held: wait for this currency's permit (60 s at most, so a
            // failing test still ends).
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                {
                    let mut p = prices.lock().expect("prices lock");
                    if !p.hold || Instant::now() >= deadline {
                        break;
                    }
                    if let Some(n) = p.permits.get_mut(currency).filter(|n| **n > 0) {
                        *n -= 1;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            *prices
                .lock()
                .expect("prices lock")
                .answered
                .entry(currency.to_owned())
                .or_default() += 1;
            answer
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
        height: 2400.0,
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
    // The Send flow as `main` wires it (the production door over this Core).
    let door: Arc<dyn ReviewDoor> = Arc::new(CoreDoor::new(handle.clone()));
    let (_send, review) = vm::wire_send(&app, Chain::Regtest, door, Some(&vm));
    vm.lock().expect("vm lock").set_asset_review(review);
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

/// P6-X71: Home's balance tip box, while it is on screen.
fn balance_tip(app: &rl_gui::App) -> Option<ElementHandle> {
    ElementHandle::find_by_element_id(app, "HomeScreen::balance-tip").next()
}

fn finish(handle: CoreHandle, dir: PathBuf) {
    handle.stop();
    let _ = std::fs::remove_dir_all(dir);
}

/// P6-X71 (the owner, 11-27): beside a figure, Available's tip carries its whole
/// sentence (the ≈ line explained), on the Available amount and on the figure
/// line itself (a figure has no tip of its own); over the `≈ —` placeholder
/// the placeholder's tip shows instead (test c). Red on base: no balance tip.
#[test]
fn i_the_available_tip_explains_the_figure_line() {
    const TIP_AVAILABLE: &str =
        "Coins you can spend now. The ≈ line is an estimate in your chosen currency.";
    let (handle, dir) = real_core("availtip");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure");
    settle(&app, &vm);
    let amount = ElementHandle::find_by_element_id(app.as_ref(), "AvailableCard::amount-t")
        .next()
        .expect("the Available amount");
    let figure = line(&app, "≈ $0.00").expect("the figure line");
    for (what, el) in [("the amount", amount), ("the ≈ line", figure)] {
        app.window().dispatch_event(WindowEvent::PointerExited);
        pump();
        assert!(balance_tip(&app).is_none(), "{what}: no tip at rest");
        hover(&app, &el);
        mock_elapsed_time(Duration::from_millis(310));
        let t = balance_tip(&app).unwrap_or_else(|| panic!("{what}: Available's tip shows"));
        assert_eq!(
            t.accessible_label().as_deref(),
            Some(TIP_AVAILABLE),
            "{what}"
        );
        assert!(
            !tip_showing(&app),
            "{what}: no placeholder tip beside a figure"
        );
    }
    finish(handle, dir);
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

/// The owner's case: the new currency's lookup fails (as CoinGecko's 429 did)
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
    // P6-X71: the placeholder's own tip, not Available's on top of it.
    assert!(balance_tip(&app).is_none(), "one tip at a time");
    // Under the line, inside the window (one line, no wrap) at the design
    // width and at the 480 px minimum.
    for (w, h) in [(1024.0, 2400.0), (480.0, 360.0)] {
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
        height: 2400.0,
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

// ── P6-X39-R: the review's findings ─────────────────────────────────────────

fn send_form(app: &rl_gui::App) -> rl_gui::SendForm<'_> {
    app.global::<rl_gui::SendForm>()
}

/// Any element with this accessible label (the Send form's boxes, switches
/// and buttons).
fn find(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no element labelled \"{label}\" renders"))
}

/// The text in the box labelled `label`.
fn shown(app: &rl_gui::App, label: &str) -> String {
    find(app, label)
        .accessible_value()
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Home's "Send" button: a real click, the form opens.
fn go_send(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    by_label(app, "Send", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump_until(app, vm, "Send", |app, _| {
        app.get_route_mirror() == Screen::Send.discriminant()
    });
}

/// The Send form's "Back": a real click, Home shows again (the form has no
/// nav rail).
fn back_home(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    by_label(app, "Back", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump_until(app, vm, "Back to Home", |app, _| {
        app.get_route_mirror() == Screen::Home.discriminant()
    });
}

/// Home → Send, the Fiat switch on, `amount` typed into the box.
fn type_a_fiat_amount(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, amount: &str) {
    go_send(app, vm);
    pump_until(app, vm, "the price reaches the Send form", |app, _| {
        send_form(app).get_fiat_available()
    });
    click(app, &find(app, "Fiat"));
    pump();
    assert!(send_form(app).get_fiat_mode(), "Fiat mode is on");
    type_into(app, &find(app, "Amount (fiat)"), amount);
    pump();
    assert_eq!(shown(app, "Amount (fiat)"), amount);
    assert_eq!(send_form(app).get_amount_value().as_str(), amount);
}

/// The Send form is in RTM mode with an empty amount box and Next disabled:
/// nothing a fiat number could be sent as.
fn assert_no_amount_left(app: &rl_gui::App, what: &str) {
    let g = send_form(app);
    assert!(!g.get_fiat_mode(), "{what}: the form left Fiat mode");
    assert_eq!(
        shown(app, "Amount (RTM)"),
        "",
        "{what}: the fiat number is not in the RTM box"
    );
    assert_eq!(g.get_amount_value().as_str(), "", "{what}: no amount");
    assert!(
        !find(app, "Next").accessible_enabled().unwrap_or(false),
        "{what}: Next is disabled"
    );
}

/// Review C1 (money): Fiat mode, "250" typed, then a price refresh fails. The
/// box empties and the form says why; when the price is back there is still
/// no amount. Red without the fix: "250" stays in the box under "Amount
/// (RTM)" and is read as 250 RTM.
#[test]
fn f_a_failed_lookup_clears_a_typed_fiat_amount() {
    let (handle, dir) = real_core("fiat-cleared");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");
    type_a_fiat_amount(&app, &vm, "250");

    // The price server starts refusing; five minutes later Home refreshes.
    prices.lock().expect("prices lock").table.clear();
    back_home(&app, &vm);
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(vm::PRICE_REFRESH);
    vm.lock()
        .expect("vm lock")
        .backdate_kept_price(vm::PRICE_KEEP);
    wait_for_line(&app, &vm, PLACEHOLDER, "the refresh failed");

    go_send(&app, &vm);
    settle(&app, &vm);
    assert_no_amount_left(&app, "after the failed lookup");
    assert_eq!(
        send_form(&app).get_amount_error().as_str(),
        "No price available",
        "the form says why"
    );
    assert!(
        !find(&app, "Fiat").accessible_enabled().unwrap_or(false),
        "no price: the Fiat switch is off limits"
    );

    // The server answers again (the 2-minute retry on Home): Fiat is on
    // offer again, and there is still nothing to send.
    prices
        .lock()
        .expect("prices lock")
        .table
        .insert("usd".to_owned(), 0.0042);
    back_home(&app, &vm);
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(PRICE_RETRY);
    wait_for_line(&app, &vm, "≈ $0.00", "the retry brings the figure back");
    go_send(&app, &vm);
    pump_until(&app, &vm, "the price is back on the form", |app, _| {
        send_form(app).get_fiat_available()
    });
    settle(&app, &vm);
    assert_no_amount_left(&app, "after the price came back");
    finish(handle, dir);
}

/// P6-X134 (the owner, 11-30): a refresh that fails keeps the last price on
/// Home for 30 minutes; the Send form does not use it. After that the
/// placeholder holds the line, and a price that comes back replaces it.
#[test]
fn x134_a_failed_refresh_keeps_the_last_price_for_30_minutes() {
    let (handle, dir) = real_core("kept");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    prices.lock().expect("prices lock").table.clear();
    let look_again = |kept_for: std::time::Duration| {
        let asked = prices.lock().expect("prices lock").asked;
        {
            let mut v = vm.lock().expect("vm lock");
            v.backdate_kept_price(kept_for);
            v.backdate_price_lookup(vm::PRICE_REFRESH);
        }
        pump_until(&app, &vm, "the lookup went out", |_, _| {
            prices.lock().expect("prices lock").asked > asked
        });
        settle(&app, &vm);
        settle(&app, &vm);
    };
    let minute = std::time::Duration::from_secs(60);
    for _ in 0..2 {
        look_again(14 * minute);
        assert_eq!(fiat_text(&app), "≈ $0.00", "kept after a failed refresh");
    }
    go_send(&app, &vm);
    settle(&app, &vm);
    assert!(
        !send_form(&app).get_fiat_available(),
        "the form has no price of its own"
    );
    back_home(&app, &vm);
    look_again(3 * minute);
    wait_for_line(&app, &vm, PLACEHOLDER, "31 minutes old: no figure");

    prices
        .lock()
        .expect("prices lock")
        .table
        .insert("usd".to_owned(), 0.0042);
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(PRICE_RETRY);
    wait_for_line(&app, &vm, "≈ $0.00", "the price is back");
    finish(handle, dir);
}

/// Review C1 (money): the Send form is not on the lookup schedule. Past the
/// 5-minute mark with a failing server, staying on the form makes no lookup
/// and the typed fiat amount stays as typed. Red without the fix: the pump
/// looks again from the form, the lookup fails and takes Fiat mode away.
#[test]
fn g_staying_on_send_makes_no_scheduled_lookup() {
    let (handle, dir) = real_core("send-no-schedule");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");
    type_a_fiat_amount(&app, &vm, "250");

    let asked = {
        let mut p = prices.lock().expect("prices lock");
        p.table.clear();
        p.asked
    };
    for wait in [vm::PRICE_REFRESH, PRICE_RETRY] {
        vm.lock().expect("vm lock").backdate_price_lookup(wait);
        settle(&app, &vm);
        settle(&app, &vm);
    }
    assert_eq!(
        prices.lock().expect("prices lock").asked,
        asked,
        "no lookup while the Send form is shown"
    );
    assert!(send_form(&app).get_fiat_mode(), "still in Fiat mode");
    assert_eq!(shown(&app, "Amount (fiat)"), "250", "the amount stays");
    finish(handle, dir);
}

/// Review C2 (money): a currency change with a fiat amount typed. The form
/// leaves Fiat mode and the box empties at once, before the new currency's
/// price is in (its lookup is held here), so the USD rate never converts a
/// number meant in EUR; Fiat is on offer again when the EUR price lands.
/// Red without the fix: the form stays in Fiat mode with "250" at the USD
/// rate, and the sats change silently when the EUR price lands.
#[test]
fn h_a_currency_change_clears_a_typed_fiat_amount() {
    let (handle, dir) = real_core("fiat-currency");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042), ("eur", 0.0039)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");
    type_a_fiat_amount(&app, &vm, "250");

    back_home(&app, &vm);
    go(&app, &vm, "Settings", Screen::Settings);
    settle(&app, &vm);
    prices.lock().expect("prices lock").hold = true;
    by_label(&app, "EUR", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump_until(&app, &vm, "the EUR lookup is out (held)", |_, _| {
        prices.lock().expect("prices lock").arrived("eur") == 1
    });
    go(&app, &vm, "Home", Screen::Home);
    go_send(&app, &vm);
    settle(&app, &vm);
    assert_eq!(prices.lock().expect("prices lock").answered("eur"), 0);
    assert_no_amount_left(&app, "after the currency change");
    assert!(
        !send_form(&app).get_fiat_available(),
        "the USD price is gone from the form"
    );
    assert_eq!(
        send_form(&app).get_amount_error().as_str(),
        "No price available"
    );

    prices.lock().expect("prices lock").hold = false;
    pump_until(&app, &vm, "the EUR price reaches the form", |app, _| {
        send_form(app).get_fiat_available()
    });
    settle(&app, &vm);
    assert_no_amount_left(&app, "after the EUR price landed");
    finish(handle, dir);
}

/// The next Core call from this thread goes to the lane that the held lookup
/// does NOT block. Since P6-X31 the handle deals each call to the least loaded
/// lane, so while the lookup holds one lane every call runs on the free one; a
/// probe that answers proves it (the old round-robin helper expected every
/// second call to park behind the held lookup).
fn next_call_misses_the_held_lane(handle: &CoreHandle) {
    let (tx, rx) = std::sync::mpsc::channel();
    handle.call(
        |_, _| (),
        move |res| {
            let _ = tx.send(res.is_ok());
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "a call made while the lookup is held runs on the free lane"
    );
}

/// A late answer for the old currency (the focus's check-first item 1): a
/// USD lookup is still out when EUR is picked and saved; its answer lands
/// after the change. It is dropped: Home keeps `≈ —` (never a "$" figure in
/// a EUR wallet) and the Send form gets no USD price. Then the EUR answer
/// lands. Red without the epoch check: the USD answer shows "≈ $0.00".
#[test]
fn i_a_late_answer_for_the_old_currency_is_dropped() {
    let (handle, dir) = real_core("late-answer");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042), ("eur", 0.0039)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");
    settle(&app, &vm);

    // The 5-minute refresh goes out for USD and hangs at the server.
    let usd_before = {
        let mut p = prices.lock().expect("prices lock");
        p.hold = true;
        p.arrived("usd")
    };
    vm.lock()
        .expect("vm lock")
        .backdate_price_lookup(vm::PRICE_REFRESH);
    pump_until(&app, &vm, "the USD refresh is out (held)", |_, _| {
        prices.lock().expect("prices lock").arrived("usd") == usd_before + 1
    });

    go(&app, &vm, "Settings", Screen::Settings);
    settle(&app, &vm);
    // The chip's save must not queue behind the held lookup.
    next_call_misses_the_held_lane(&handle);
    by_label(&app, "EUR", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    // Saved: Home drops the USD figure for the placeholder.
    go(&app, &vm, "Home", Screen::Home);
    wait_for_line(&app, &vm, PLACEHOLDER, "EUR is saved: the placeholder");
    assert_eq!(
        prices.lock().expect("prices lock").answered("usd"),
        usd_before,
        "the USD lookup is still out"
    );

    // Now the old lookup answers, with the USD price.
    let answered = {
        let mut p = prices.lock().expect("prices lock");
        p.release("usd");
        p.answered("usd")
    };
    pump_until(&app, &vm, "the late USD answer lands", |_, _| {
        prices.lock().expect("prices lock").answered("usd") == answered + 1
    });
    settle(&app, &vm);
    settle(&app, &vm);
    assert_eq!(
        fiat_text(&app),
        PLACEHOLDER,
        "the late USD answer is dropped"
    );
    assert!(
        line(&app, PLACEHOLDER).is_some(),
        "Home holds the placeholder"
    );
    assert!(line(&app, "≈ $0.00").is_none(), "no USD figure on Home");
    go_send(&app, &vm);
    settle(&app, &vm);
    assert!(
        !send_form(&app).get_fiat_available()
            && !find(&app, "Fiat").accessible_enabled().unwrap_or(false),
        "the Send form gets no USD price either"
    );
    back_home(&app, &vm);

    // The EUR lookup answers: its figure shows.
    prices.lock().expect("prices lock").hold = false;
    wait_for_line(&app, &vm, "≈ €0.00", "the EUR figure");
    finish(handle, dir);
}

/// Privacy: with lookups off, staying on Home past the 5-minute and the
/// 2-minute marks sends no request (the schedule only reads the setting).
#[test]
fn j_lookups_off_makes_no_request_however_long_home_is_shown() {
    let (handle, dir) = real_core("off-idle");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    go(&app, &vm, "Settings", Screen::Settings);
    pump_until(&app, &vm, "the services section loads", |_, v| {
        let s = v.settings().services();
        s.load_state() == LoadState::Loaded && !s.save_in_flight()
    });
    by_label(&app, "Show RTM prices", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    pump();
    by_label(&app, "Save services", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump_until(&app, &vm, "the save lands", |_, v| {
        let s = v.settings().services();
        s.load_state() == LoadState::Loaded && !s.save_in_flight()
    });
    go(&app, &vm, "Home", Screen::Home);
    pump_until(&app, &vm, "off: the line goes", |app, _| {
        !app.global::<rl_gui::Home>().get_fiat_visible()
    });

    let asked = prices.lock().expect("prices lock").asked;
    for wait in [vm::PRICE_REFRESH, PRICE_RETRY, vm::PRICE_REFRESH] {
        vm.lock().expect("vm lock").backdate_price_lookup(wait);
        settle(&app, &vm);
        settle(&app, &vm);
        assert_eq!(
            prices.lock().expect("prices lock").asked,
            asked,
            "off: no request after {wait:?} on Home"
        );
        assert!(!app.global::<rl_gui::Home>().get_fiat_visible());
    }
    finish(handle, dir);
}

/// Review C3: pick EUR, then flip "Check for updates" and press "Save
/// services" in the same Settings visit. The wallet keeps EUR and Home shows
/// the EUR figure. Red without the fix: the save writes the currency loaded
/// when Settings opened (USD) and Home shows "$" under a EUR chip.
#[test]
fn k_save_services_keeps_a_currency_picked_in_the_same_visit() {
    let (handle, dir) = real_core("same-visit");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042), ("eur", 0.0039)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    go(&app, &vm, "Settings", Screen::Settings);
    pump_until(&app, &vm, "the services section loads", |_, v| {
        let s = v.settings().services();
        s.load_state() == LoadState::Loaded && !s.save_in_flight()
    });
    pick_currency(&app, &vm, &handle, "EUR");
    by_label(&app, "Check for updates", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    pump();
    by_label(&app, "Save services", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump_until(&app, &vm, "the save lands", |_, v| {
        let s = v.settings().services();
        s.load_state() == LoadState::Loaded && !s.save_in_flight()
    });
    settle(&app, &vm);
    assert_eq!(
        persisted_currency(&handle),
        "eur",
        "Save services kept the picked currency"
    );
    go(&app, &vm, "Home", Screen::Home);
    wait_for_line(&app, &vm, "≈ €0.00", "Home shows the EUR figure");
    finish(handle, dir);
}

/// Review C4: the price setting cannot be read (a lost Core call). Nothing
/// is known, so no line shows: no `≈ —`, no "Trying again" tip. The Send
/// form drops its price, and the lookup is tried again on the 2-minute
/// retry. Red without the fix: the placeholder and its tip show.
#[test]
fn l_an_unreadable_setting_shows_no_line() {
    let (handle, dir) = real_core("unknown");
    let _stop = StopOnDrop::new(&handle);
    let prices = prices(&[("usd", 0.0042)]);
    let (app, vm) = app_on_home(&handle, &prices);
    wait_for_line(&app, &vm, "≈ $0.00", "the USD figure on first show");

    {
        let mut v = vm.lock().expect("vm lock");
        v.set_price_source(Arc::new(|_, _| PriceReply::unknown()));
        v.backdate_price_lookup(vm::PRICE_REFRESH);
    }
    pump_until(&app, &vm, "unknown: the line goes", |app, _| {
        !app.global::<rl_gui::Home>().get_fiat_visible()
    });
    let g = app.global::<rl_gui::Home>();
    assert_eq!(g.get_fiat_text().as_str(), "", "unknown: no placeholder");
    assert_eq!(g.get_fiat_tip().as_str(), "", "unknown: no tip");
    assert!(line(&app, PLACEHOLDER).is_none());
    go_send(&app, &vm);
    settle(&app, &vm);
    assert!(
        !send_form(&app).get_fiat_available()
            && !find(&app, "Fiat").accessible_enabled().unwrap_or(false),
        "unknown: the Send form has no price"
    );
    back_home(&app, &vm);

    // The setting reads again: the 2-minute retry brings the figure back.
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_price_source(fake_source(&prices));
        v.backdate_price_lookup(PRICE_RETRY);
    }
    wait_for_line(&app, &vm, "≈ $0.00", "the retry brings the figure back");
    finish(handle, dir);
}
