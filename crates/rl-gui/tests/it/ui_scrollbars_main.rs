//! P6-MT1b (the owner's Windows test, FINDINGS M1 + M7): every main screen
//! shows the kit scrollbar (`KitScrollbar`, cookbook pattern 30) beside its
//! page Flickable while the content is taller than the window, and a pointer
//! scroll reaches the screen's last element; at the design size with the
//! default content the bar is hidden wherever the content fits. Tx detail
//! with 11 inputs (the owner's receive) opens with Back and the title in view
//! and scrolls to its last output at both sizes.
//!
//! Node-less: every screen is reached and filled through the product's own
//! VM entry points — the app VM started on the screen (or `open_tx_detail` /
//! `open_asset_detail` / `apply_plain_draft`, which route themselves) and the
//! command thread's results (`handle_flush`, `apply_*`) — never a direct
//! global write (the gate's click-rule 2). Geometry from the testing
//! backend, never a screenshot. One `#[test]` per screen and size: the
//! testing platform initializes once per thread (Fable 047).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
use rl_core::api::{
    AssetBalance, Balances, Draft, DraftId, FutureDirection, FutureLock, ScriptView, TxStatus,
    TxSummary,
};
use rl_core::{Address, AssetMeta, Chain, MetaSource, Params, Txid};
use rl_gui::App;
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::qr::qr_to_pixels;
use rl_gui::vm::receive::ReceiveData;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, ReviewVm, SendVm};
use rl_gui::vm::{self, AppVm};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, WindowSize};

const MIN: (f32, f32) = (480.0, 360.0);
const DESIGN: (f32, f32) = (1024.0, 700.0);

// ── harness ─────────────────────────────────────────────────────────────────

/// One platform tick (fires change handlers and Timers, synchronously).
fn flush() {
    mock_elapsed_time(Duration::ZERO);
}

fn settle() {
    for _ in 0..10 {
        flush();
    }
}

/// An absolute rectangle (x, y, width, height) from the testing backend.
#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn of(e: &ElementHandle) -> Self {
        let p = e.absolute_position();
        let s = e.size();
        Self {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        }
    }
    fn bottom(&self) -> f32 {
        self.y + self.h
    }
    fn right(&self) -> f32 {
        self.x + self.w
    }
    /// Fully inside `outer` (half a pixel of rounding either way).
    fn inside(&self, outer: &Rect) -> bool {
        self.x >= outer.x - 0.5
            && self.y >= outer.y - 0.5
            && self.right() <= outer.right() + 0.5
            && self.bottom() <= outer.bottom() + 0.5
    }
}

/// The visible element with this id (the backend skips hidden and clipped ones).
fn by_id(app: &App, id: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_element_id(app, id).next()
}

fn by_label(app: &App, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).next()
}

/// A screen's last element: a control found by its label, or the row (by
/// element id) that contains the uniquely labelled text.
enum Last {
    Label(String),
    In { row: &'static str, label: String },
}

impl Last {
    fn find(&self, app: &App) -> Option<ElementHandle> {
        match self {
            Last::Label(l) => by_label(app, l),
            Last::In { row, label } => {
                let inner = Rect::of(&by_label(app, label)?);
                ElementHandle::find_by_element_id(app, row).find(|r| inner.inside(&Rect::of(r)))
            }
        }
    }
    fn what(&self) -> String {
        match self {
            Last::Label(l) => format!("{l:?}"),
            Last::In { row, label } => format!("{row} holding {label:?}"),
        }
    }
}

/// The screen's page Flickable and its bar.
struct Page {
    flick: &'static str,
    bar: &'static str,
}

/// The bar's thumb (the KitScrollbar's own child).
fn thumb(bar: &ElementHandle) -> Rect {
    Rect::of(
        &bar.query_descendants()
            .match_id("KitScrollbar::thumb")
            .find_first()
            .expect("the bar's thumb"),
    )
}

/// Wheel-scroll the Flickable toward the end (a NEGATIVE delta_y scrolls
/// down in Slint) until the thumb rests at the bottom of its track. Each
/// wheel event runs a 180 ms animation (flickable.rs WHEEL_SCROLL_DURATION),
/// so the mock clock is advanced past it before looking again.
fn wheel_to_end(flick: &ElementHandle, bar: &ElementHandle) {
    for _ in 0..60 {
        flick.scroll(0.0, -240.0);
        mock_elapsed_time(Duration::from_millis(250));
        settle();
        if (thumb(bar).bottom() - Rect::of(bar).bottom()).abs() < 1.0 {
            return;
        }
    }
}

/// The minimum-window contract: the content is taller than the window, so
/// the bar shows beside the Flickable (as tall as its viewport, inside the
/// window, the thumb at the top); the last element starts outside the
/// viewport; a pointer scroll brings it fully into view and the thumb rests
/// at the bottom of its travel.
fn assert_bar_and_last_reachable(app: &App, page: &Page, last: &Last, size: (f32, f32)) {
    let flick = by_id(app, page.flick).unwrap_or_else(|| panic!("{} is on screen", page.flick));
    let bar = by_id(app, page.bar).unwrap_or_else(|| {
        panic!(
            "{} shows at {size:?}: the content is taller (viewport {:?})",
            page.bar,
            Rect::of(&flick)
        )
    });
    let (fr, br) = (Rect::of(&flick), Rect::of(&bar));
    eprintln!("[{size:?}] {}: {fr:?}  {}: {br:?}", page.flick, page.bar);
    assert!(
        (br.y - fr.y).abs() < 1.0 && (br.h - fr.h).abs() < 1.0 && br.h > 0.0,
        "the bar spans the Flickable's viewport (bar {br:?}, viewport {fr:?})"
    );
    assert!(
        br.x >= 0.0 && br.right() <= size.0 + 0.5 && br.x >= fr.right() - br.w - 0.5,
        "the bar sits at the viewport's right edge, inside the window (bar {br:?}, viewport {fr:?})"
    );
    assert!(
        (thumb(&bar).y - br.y).abs() < 1.0,
        "the thumb starts at the top of its track"
    );
    if let Some(el) = last.find(app) {
        assert!(
            !Rect::of(&el).inside(&fr),
            "{} is not yet fully in view before scrolling",
            last.what()
        );
    }

    wheel_to_end(&flick, &bar);

    let el = last
        .find(app)
        .unwrap_or_else(|| panic!("{} is on screen after the pointer scroll", last.what()));
    let er = Rect::of(&el);
    assert!(
        er.inside(&Rect::of(&flick)),
        "{} ({er:?}) is fully inside the viewport ({:?}) after the pointer scroll",
        last.what(),
        Rect::of(&flick)
    );
    let (t, b) = (thumb(&bar), Rect::of(&bar));
    assert!(
        (t.bottom() - b.bottom()).abs() < 1.0,
        "the thumb rests at the bottom of its track (thumb {t:?}, track {b:?})"
    );
}

/// The design-size contract for content that fits: no bar, and the last
/// element is fully in view without scrolling.
fn assert_fits_without_bar(app: &App, page: &Page, last: &Last) {
    let flick = by_id(app, page.flick).unwrap_or_else(|| panic!("{} is on screen", page.flick));
    let fr = Rect::of(&flick);
    assert!(
        by_id(app, page.bar).is_none(),
        "{} is hidden at 1024x700: the content fits (viewport {fr:?})",
        page.bar
    );
    let el = last
        .find(app)
        .unwrap_or_else(|| panic!("{} is on screen unscrolled", last.what()));
    let er = Rect::of(&el);
    assert!(
        er.inside(&fr),
        "{} ({er:?}) is in view unscrolled (viewport {fr:?})",
        last.what()
    );
}

// ── fixtures (VM-fed: the click-rule allows no direct global writes here) ──

/// A bare app at `size` (no VM yet).
fn new_app(size: (f32, f32)) -> Rc<App> {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: size.0,
        height: size.1,
    }));
    settle();
    app
}

/// The app at `size` with the node-less app VM started on `screen` (the
/// `ui_home` / `ui_assets` shape); the caller feeds the content through the
/// VM's own entry points, exactly as the command thread delivers it.
fn app_on(screen: Screen, size: (f32, f32)) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    let app = new_app(size);
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips in these tests
        screen,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    settle();
    assert_eq!(app.get_route_mirror(), screen.discriminant());
    (app, vm)
}

fn tip(height: u32) -> TipInfo {
    TipInfo {
        height,
        hash: rl_core::BlockHash::of(&[9]),
        chainlocked: true,
    }
}

fn txid(n: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = n;
    Txid::from_stored(b)
}

/// The node-captured mainnet vector addresses (the `ui_tx_detail` /
/// `ui_address_book` fixtures).
fn addr(which: usize) -> Address {
    let s = match which % 3 {
        0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh
        1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh
        _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ",
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

const HOME: Page = Page {
    flick: "HomeScreen::page-flick",
    bar: "HomeScreen::scroll-bar",
};

/// Home with a balance and five recent rows (the VM's cap), fed through the
/// pump's flush; the last element is the oldest of the five rows.
fn home_at(size: (f32, f32)) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Home, size);
    let txs = (1..=5u8)
        .map(|i| TxSummary {
            txid: txid(i),
            status: TxStatus::Confirmed,
            net_sats: 150_000_000,
            height: Some(90 + u32::from(i)),
            timestamp: 1_700_000_000 + i64::from(i) * 600,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        })
        .collect();
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 1_250_000_000,
            unconfirmed_sats: 0,
            future_locked_sats: 0,
            maturing_sats: 0,
        }),
        tip: Some(tip(102)),
        txs,
        ..Default::default()
    });
    settle();
    let rows = app.global::<rl_gui::Home>().get_rows();
    assert_eq!(rows.row_count(), 5);
    let r = rows.row_data(4).expect("the fifth row");
    let last = Last::Label(format!("{} {} {}", r.title, r.subtitle, r.trailing));
    (app, last)
}

const SEND: Page = Page {
    flick: "SendScreen::flick",
    bar: "SendScreen::scroll-bar",
};

/// The send form (its default content); the last element is Next.
fn send_at(size: (f32, f32)) -> (Rc<App>, Last) {
    let (app, _vm) = app_on(Screen::Send, size);
    (app, Last::Label("Next".into()))
}

const SEND_REVIEW: Page = Page {
    flick: "SendReviewSheet::flick",
    bar: "SendReviewSheet::scroll-bar",
};

/// A regtest payee and change address (the `ui_send_form` fixtures).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
const OTHER_ADDR: &str = "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns";

/// The plain review of a 2 RTM send with change (the `send-review` shot's
/// shape), opened through the product's `apply_plain_draft` (it routes to
/// the sheet); the last element of the scrolling body is the future toggle.
fn send_review_at(size: (f32, f32)) -> (Rc<App>, Last) {
    let app = new_app(size);
    let mut send_vm = SendVm::new(Chain::Regtest);
    send_vm.set_spendable(500_000_000);
    send_vm.set_address(REGTEST_ADDR);
    send_vm.set_amount("2");
    let req = send_vm.build_request().expect("request");
    let mut review = ReviewVm::new(req, Chain::Regtest);
    let out = |a: &str, sats: u64| ScriptView {
        script: vec![0x76, 0xa9, 0x14, 0x00],
        address: Some(Address::parse(a, &Params::REGTEST).expect("address")),
        value_sats: Some(sats),
        is_ours: false,
        asset: None,
    };
    let draft = Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![out(REGTEST_ADDR, 200_000_000), out(OTHER_ADDR, 50_000_000)],
        miner_fee_sats: 20_000,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: Some(1),
        asset_change_index: None,
    };
    send::apply_plain_draft(&app, &mut send_vm, &mut review, Ok(draft), false);
    settle();
    assert_eq!(app.get_route_mirror(), Screen::SendReview.discriminant());
    (app, Last::Label("Make this a Future".into()))
}

const RECEIVE: Page = Page {
    flick: "ReceiveScreen::flick",
    bar: "ReceiveScreen::scroll-bar",
};

/// Receive with an address and its QR (the `receive_address` result shape);
/// the last element is "New address".
fn receive_at(size: (f32, f32)) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Receive, size);
    let address = addr(0);
    let qr = qr_to_pixels(&address.display(&Params::MAINNET)).expect("the address encodes");
    vm.lock().expect("vm lock").apply_receive(Ok(ReceiveData {
        address,
        qr,
        label: None,
    }));
    settle();
    (app, Last::Label("New address".into()))
}

const TX_DETAIL: Page = Page {
    flick: "TxDetailScreen::flick",
    bar: "TxDetailScreen::scroll-bar",
};

/// A received payment with `inputs` payer coins in, our output + the
/// payer's change out (the owner's M7 receive had 11 inputs).
fn received_with(inputs: usize) -> rl_core::api::TxDetail {
    let coin = |value: u64, address: Address, is_ours: bool| ScriptView {
        script: vec![0x76, 0x41],
        address: Some(address),
        value_sats: Some(value),
        is_ours,
        asset: None,
    };
    rl_core::api::TxDetail {
        summary: TxSummary {
            txid: txid(7),
            status: TxStatus::Confirmed,
            net_sats: 100_000_000,
            height: Some(100),
            timestamp: 1_700_000_000,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: (0..inputs)
            .map(|i| coin(10_000_000 + i as u64, addr(1), false))
            .collect(),
        outputs: vec![
            coin(100_000_000, addr(2), true),
            coin(9_990_000, addr(1), false),
        ],
        miner_fee_sats: Some(10_000),
        special_fee_sats: None,
    }
}

/// The app on Home, then a tx detail opened from it (so Back stands, as in
/// the product) with `inputs` inputs; the last element is the last output
/// row, by the accessible label the screen builds from the VM's formatted
/// row (address, "(yours)", value).
fn tx_detail_at(size: (f32, f32), inputs: usize) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Home, size);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        tip: Some(tip(102)),
        ..Default::default()
    });
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(txid(7).to_display_hex());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(received_with(inputs)));
    settle();
    assert_eq!(app.get_route_mirror(), Screen::TxDetail.discriminant());
    let g = app.global::<rl_gui::TxDetail>();
    assert_eq!(g.get_inputs().row_count(), inputs);
    let outs = g.get_outputs();
    let row = outs
        .row_data(outs.row_count() - 1)
        .expect("the detail has outputs");
    let yours = if row.ours { " (yours)" } else { "" };
    let last = Last::Label(format!("{}{yours} {}", row.address, row.value));
    (app, last)
}

/// M7: on open the page is top-aligned — Back and the title sit inside the
/// window — then the bar shows and a pointer scroll reaches the last output.
fn assert_tx_detail_opens_and_scrolls(size: (f32, f32)) {
    let (app, last) = tx_detail_at(size, 11);
    let window = Rect {
        x: 0.0,
        y: 0.0,
        w: size.0,
        h: size.1,
    };
    for label in ["Back", "Transaction detail"] {
        let el = by_label(&app, label)
            .unwrap_or_else(|| panic!("{label:?} is on screen on open at {size:?}"));
        let r = Rect::of(&el);
        assert!(
            r.inside(&window),
            "{label:?} ({r:?}) is inside the {size:?} window on open"
        );
    }
    assert_bar_and_last_reachable(&app, &TX_DETAIL, &last, size);
}

const ASSETS: Page = Page {
    flick: "AssetsScreen::flick",
    bar: "AssetsScreen::scroll-bar",
};

/// `unverified` freshly received assets (no metadata: the assets-long shot's
/// rows — short id + sentence caption, the badge on the second line), then
/// one verified asset whose unique title marks the last row.
fn assets_at(size: (f32, f32), unverified: usize) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Assets, size);
    let bal = |id: String, meta: Option<AssetMeta>, balance: i64| AssetBalance {
        asset_id: id,
        meta,
        balance,
        unique_ids: Vec::new(),
    };
    let mut balances: Vec<AssetBalance> = (1..=unverified)
        .map(|i| bal(format!("{i:0<64}"), None, 100_000_000 * i as i64))
        .collect();
    let zz = format!("{:f<64}", "ee");
    balances.push(bal(
        zz.clone(),
        Some(AssetMeta {
            name: "ZZTOP".into(),
            decimals: 0,
            unique: false,
        }),
        42,
    ));
    vm.lock()
        .expect("vm lock")
        .apply_assets(balances, HashMap::from([(zz, MetaSource::Verified)]));
    settle();
    let last = Last::In {
        row: "AssetListRow::touch",
        label: "ZZTOP".into(),
    };
    (app, last)
}

const ASSET_DETAIL: Page = Page {
    flick: "AssetDetailScreen::flick",
    bar: "AssetDetailScreen::scroll-bar",
};

/// The detail of a freshly received asset (no metadata — the asset-detail
/// shot), opened from the list; the last element is Send.
fn asset_detail_at(size: (f32, f32)) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Assets, size);
    let id = format!("{:0<64}", "a1b2");
    vm.lock().expect("vm lock").apply_assets(
        vec![AssetBalance {
            asset_id: id.clone(),
            meta: None,
            balance: 1_000_000_000,
            unique_ids: Vec::new(),
        }],
        HashMap::new(),
    );
    vm.lock().expect("vm lock").open_asset_detail(id);
    settle();
    assert_eq!(app.get_route_mirror(), Screen::AssetDetail.discriminant());
    (app, Last::Label("Send".into()))
}

const FUTURES: Page = Page {
    flick: "FuturesScreen::flick",
    bar: "FuturesScreen::scroll-bar",
};

/// `n` incoming and `n` outgoing confirmed height locks; the last element
/// is the last outgoing row (found by its full recipient, which the VM
/// formats per row).
fn futures_at(size: (f32, f32), n: usize) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::Futures, size);
    let lock = |i: usize, direction: FutureDirection| FutureLock {
        txid: txid(i as u8),
        amount_sats: 150_000_000,
        maturity: Some(100),
        lock_time: None,
        confirmed_height: Some(1_000),
        confirmed_time: Some(1_700_000_000),
        spendable: false,
        recipient: match direction {
            FutureDirection::Outgoing => Some(addr(i).display(&Params::MAINNET)),
            FutureDirection::Incoming => None,
        },
        direction,
    };
    let mut locks: Vec<FutureLock> = (1..=n)
        .map(|i| lock(i, FutureDirection::Incoming))
        .collect();
    locks.extend((1..=n).map(|i| lock(10 + i, FutureDirection::Outgoing)));
    vm.lock()
        .expect("vm lock")
        .apply_futures(locks, 1_002, Vec::new());
    settle();
    let out = app.global::<rl_gui::Futures>().get_outgoing();
    assert_eq!(out.row_count(), n);
    let r = out.row_data(n - 1).expect("the last outgoing row");
    let last = Last::In {
        row: "FuturesScreen::outgoing-row",
        label: r.recipient_full.to_string(),
    };
    (app, last)
}

const ADDRESS_BOOK: Page = Page {
    flick: "AddressBookScreen::flick",
    bar: "AddressBookScreen::scroll-bar",
};

/// `n` saved contacts (the `address_book` result shape); the last element
/// is the last contact's row.
fn address_book_at(size: (f32, f32), n: usize) -> (Rc<App>, Last) {
    let (app, vm) = app_on(Screen::AddressBook, size);
    let rows = (1..=n).map(|i| (addr(i), format!("Contact {i}"))).collect();
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));
    settle();
    let last = Last::In {
        row: "AddressBookScreen::row",
        label: format!("Contact {n}"),
    };
    (app, last)
}

// ── P6-W31 (finding 301): a thumb drag follows the pointer ─────────────────

/// One pointer move with the left button held (the drag's move events).
fn pointer_to(app: &App, x: f32, y: f32) {
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    settle();
}

/// Home's bar at 480x360: press on the thumb, then three moves at +10, +20
/// and +30 px from the press point — the thumb follows the pointer, 30 px
/// down (the old drag added the whole press distance again on every event:
/// +10, +30, +60). Back at the press point the thumb is where it started.
#[test]
fn home_bar_thumb_drag_follows_the_pointer_at_the_minimum_window() {
    let (app, _last) = home_at(MIN);
    let bar = by_id(&app, HOME.bar).expect("Home's bar renders at 480x360");
    let start = thumb(&bar);
    let track = Rect::of(&bar);
    assert!(
        track.bottom() - start.bottom() >= 70.0,
        "the thumb has room to travel 60+ px (track {track:?}, thumb {start:?})"
    );
    let (px, py) = (start.x + start.w / 2.0, start.y + 4.0);
    pointer_to(&app, px, py);
    app.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(px, py),
        button: PointerEventButton::Left,
    });
    settle();
    for dy in [10.0, 20.0, 30.0] {
        pointer_to(&app, px, py + dy);
    }
    let moved = thumb(&bar).y - start.y;
    assert!(
        (moved - 30.0).abs() <= 1.0,
        "the thumb follows the pointer: 30 px down, not {moved:.1} px"
    );
    pointer_to(&app, px, py);
    let back = thumb(&bar).y - start.y;
    assert!(
        back.abs() <= 1.0,
        "back at the press point the thumb is where it started (off by {back:.1} px)"
    );
    app.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(px, py),
        button: PointerEventButton::Left,
    });
    settle();
}

// ── 480x360: the bar shows and the pointer scroll reaches the last element ──

#[test]
fn home_shows_the_bar_and_scrolls_to_the_last_row_at_the_minimum_window() {
    let (app, last) = home_at(MIN);
    assert_bar_and_last_reachable(&app, &HOME, &last, MIN);
}

#[test]
fn send_shows_the_bar_and_scrolls_to_next_at_the_minimum_window() {
    let (app, last) = send_at(MIN);
    assert_bar_and_last_reachable(&app, &SEND, &last, MIN);
}

#[test]
fn send_review_shows_the_bar_and_scrolls_to_the_future_toggle_at_the_minimum_window() {
    let (app, last) = send_review_at(MIN);
    assert_bar_and_last_reachable(&app, &SEND_REVIEW, &last, MIN);
}

#[test]
fn receive_shows_the_bar_and_scrolls_to_new_address_at_the_minimum_window() {
    let (app, last) = receive_at(MIN);
    assert_bar_and_last_reachable(&app, &RECEIVE, &last, MIN);
}

#[test]
fn tx_detail_with_11_inputs_opens_with_back_in_view_and_scrolls_to_the_last_output_at_the_minimum_window()
 {
    assert_tx_detail_opens_and_scrolls(MIN);
}

#[test]
fn assets_show_the_bar_and_scroll_to_the_last_row_at_the_minimum_window() {
    let (app, last) = assets_at(MIN, 5);
    assert_bar_and_last_reachable(&app, &ASSETS, &last, MIN);
    // The rows keep their own height in the scrolling list (not squashed to
    // the s8 minimum): every visible badge and caption sits inside a row.
    let rows: Vec<Rect> = ElementHandle::find_by_element_id(app.as_ref(), "AssetListRow::touch")
        .map(|r| Rect::of(&r))
        .collect();
    for label in ["Unverified", "Asset caption"] {
        let mut seen = 0;
        for el in ElementHandle::find_by_accessible_label(app.as_ref(), label) {
            seen += 1;
            let r = Rect::of(&el);
            assert!(
                rows.iter().any(|row| r.inside(row)),
                "{label:?} ({r:?}) sits inside its row (rows {rows:?})"
            );
        }
        assert!(seen > 0, "some {label:?} is on screen after the scroll");
    }
}

#[test]
fn asset_detail_shows_the_bar_and_scrolls_to_send_at_the_minimum_window() {
    let (app, last) = asset_detail_at(MIN);
    assert_bar_and_last_reachable(&app, &ASSET_DETAIL, &last, MIN);
}

#[test]
fn futures_show_the_bar_and_scroll_to_the_last_outgoing_row_at_the_minimum_window() {
    let (app, last) = futures_at(MIN, 2);
    assert_bar_and_last_reachable(&app, &FUTURES, &last, MIN);
}

#[test]
fn address_book_shows_the_bar_and_scrolls_to_the_last_contact_at_the_minimum_window() {
    let (app, last) = address_book_at(MIN, 6);
    assert_bar_and_last_reachable(&app, &ADDRESS_BOOK, &last, MIN);
}

// ── 1024x700, the default content: it fits, so no bar ───────────────────────

#[test]
fn home_fits_the_design_window_without_the_bar() {
    let (app, last) = home_at(DESIGN);
    assert_fits_without_bar(&app, &HOME, &last);
}

#[test]
fn send_fits_the_design_window_without_the_bar() {
    let (app, last) = send_at(DESIGN);
    assert_fits_without_bar(&app, &SEND, &last);
}

#[test]
fn send_review_fits_the_design_window_without_the_bar() {
    let (app, last) = send_review_at(DESIGN);
    assert_fits_without_bar(&app, &SEND_REVIEW, &last);
}

/// P6-V11 (Fable 015): Receive now carries the address list below its
/// actions, so at the design size the page scrolls (the bar shows) — but the
/// request part (address, copy icon, amount, label, "New address") is fully in
/// view unscrolled; only the list runs below the fold.
#[test]
fn receive_shows_new_address_unscrolled_and_the_bar_for_the_list_at_the_design_window() {
    let (app, last) = receive_at(DESIGN);
    let flick = by_id(&app, RECEIVE.flick).expect("ReceiveScreen::flick is on screen");
    assert!(
        by_id(&app, RECEIVE.bar).is_some(),
        "the bar shows at 1024x700: the address list makes the page taller"
    );
    let el = last
        .find(&app)
        .expect("New address is on screen unscrolled");
    assert!(
        Rect::of(&el).inside(&Rect::of(&flick)),
        "New address is fully in view unscrolled"
    );
}

#[test]
fn tx_detail_fits_the_design_window_without_the_bar() {
    let (app, last) = tx_detail_at(DESIGN, 1);
    assert_fits_without_bar(&app, &TX_DETAIL, &last);
}

#[test]
fn assets_fit_the_design_window_without_the_bar() {
    let (app, last) = assets_at(DESIGN, 1);
    assert_fits_without_bar(&app, &ASSETS, &last);
}

#[test]
fn asset_detail_fits_the_design_window_without_the_bar() {
    let (app, last) = asset_detail_at(DESIGN);
    assert_fits_without_bar(&app, &ASSET_DETAIL, &last);
}

#[test]
fn futures_fit_the_design_window_without_the_bar() {
    let (app, last) = futures_at(DESIGN, 1);
    assert_fits_without_bar(&app, &FUTURES, &last);
}

#[test]
fn address_book_fits_the_design_window_without_the_bar() {
    let (app, last) = address_book_at(DESIGN, 3);
    assert_fits_without_bar(&app, &ADDRESS_BOOK, &last);
}

// ── P6-X59 (rc.1 polish item 3): Welcome ────────────────────────────────────

const WELCOME: Page = Page {
    flick: "OnboardingWelcomeScreen::welcome-flick",
    bar: "OnboardingWelcomeScreen::welcome-bar",
};

/// Welcome's last choice (the third button, since P6-X165).
fn welcome_last() -> Last {
    Last::Label("Import a Key or Wallet".into())
}

/// P6-X59 (rc.1 polish item 3, `app-*` / `onboarding-welcome-*-480x360`),
/// retargeted by P6-X165: with exactly three choices, Welcome's content
/// FITS the 480x360 minimum window — the three buttons and the language row
/// are all fully in view unscrolled — but just barely: the bottom padding
/// puts the content a few pixels over the window, so the bar still shows
/// beside the Flickable, and a pointer scroll moves its thumb to the bottom
/// of the track with every element still fully in view (the last choice,
/// "Import a Key or Wallet", among them). Red before: no Flickable and no
/// bar (rc.1 cut a button off at the bottom).
#[test]
fn welcome_fits_at_the_minimum_window_and_the_bar_reaches_its_bottom() {
    let (app, _vm) = app_on(Screen::OnboardingWelcome, MIN);
    let flick = by_id(&app, WELCOME.flick).expect("the Flickable");
    let fr = Rect::of(&flick);

    // Every element fits unscrolled (the P6-X59 "must fit" contract).
    let ids = [
        "OnboardingWelcomeScreen::create-btn",
        "OnboardingWelcomeScreen::restore-btn",
        "OnboardingWelcomeScreen::import-choose-btn",
        "OnboardingWelcomeScreen::language-select",
    ];
    for id in ids {
        let el = by_id(&app, id).unwrap_or_else(|| panic!("{id} is on screen"));
        let er = Rect::of(&el);
        assert!(
            er.inside(&fr),
            "{id} ({er:?}) is fully inside the viewport ({fr:?}) unscrolled"
        );
    }

    // The bottom padding overflows a few pixels: the bar shows, the thumb
    // at the top of its track; a pointer scroll moves it to the bottom,
    // and every element stays fully in view.
    let bar = by_id(&app, WELCOME.bar).unwrap_or_else(|| {
        panic!(
            "{} shows at {MIN:?}: the content overflows a few pixels (viewport {fr:?})",
            WELCOME.bar
        )
    });
    let br = Rect::of(&bar);
    assert!(
        (br.y - fr.y).abs() < 1.0 && (br.h - fr.h).abs() < 1.0 && br.h > 0.0,
        "the bar spans the Flickable's viewport (bar {br:?}, viewport {fr:?})"
    );
    assert!(
        (thumb(&bar).y - br.y).abs() < 1.0,
        "the thumb starts at the top of its track"
    );
    wheel_to_end(&flick, &bar);
    for id in ids {
        let el =
            by_id(&app, id).unwrap_or_else(|| panic!("{id} is on screen after the pointer scroll"));
        let er = Rect::of(&el);
        assert!(
            er.inside(&Rect::of(&flick)),
            "{id} ({er:?}) is fully inside the viewport ({:?}) after the pointer scroll",
            Rect::of(&flick)
        );
    }
    let (t, b) = (thumb(&bar), Rect::of(&bar));
    assert!(
        (t.bottom() - b.bottom()).abs() < 1.0,
        "the thumb rests at the bottom of its track (thumb {t:?}, track {b:?})"
    );
}

/// P6-X59: at 1024x700 Welcome fits — no bar, all three choices in view — and
/// stays centred in the window as before (the gap above the mark equals the
/// gap below the language list, the column's last line since P6-L0).
#[test]
fn welcome_fits_the_design_window_without_the_bar_and_stays_centred() {
    let (app, _vm) = app_on(Screen::OnboardingWelcome, DESIGN);
    assert_fits_without_bar(&app, &WELCOME, &welcome_last());
    let flick = Rect::of(&by_id(&app, WELCOME.flick).expect("the Flickable"));
    let mark = Rect::of(&by_id(&app, "OnboardingWelcomeScreen::mark").expect("the mark"));
    let last =
        Rect::of(&by_id(&app, "OnboardingWelcomeScreen::language-select").expect("the list"));
    let (above, below) = (mark.y - flick.y, flick.bottom() - last.bottom());
    assert!(
        above > 0.0 && (above - below).abs() <= 1.0,
        "centred: {above:.1} px above the mark, {below:.1} px below the language list"
    );
}

// ── M7 at the design size: 11 inputs still scroll, Back in view on open ─────

#[test]
fn tx_detail_with_11_inputs_opens_with_back_in_view_and_scrolls_to_the_last_output_at_the_design_window()
 {
    assert_tx_detail_opens_and_scrolls(DESIGN);
}
