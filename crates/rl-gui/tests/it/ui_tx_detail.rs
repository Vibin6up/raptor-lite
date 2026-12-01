//! Tx detail screen UI test (P5-B1-3, PLAN §7.2): the confirmed / instant /
//! final examples render their badge; a tx at height 100 under tip 102 shows
//! "3 of 6" toward Final; an unknown txid shows "not found"; the explorer
//! links follow the Settings switch at once and open only after the one-time
//! notice (P6-V13, finding 019); tapping an activity row opens the detail
//! (the route flips to `Screen::TxDetail`).
//!
//! Node-less: the screen never talks to a `Core` itself — the detail arrives
//! through the pump's `VmResult`s, so the tests feed it straight into the
//! app VM via [`AppVm::apply_tx_detail`] (exactly what the command thread
//! delivers). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::api::{FutureDirection, FutureLock, ScriptView, TxDetail, TxStatus, TxSummary};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::PointerEventButton;

// ── fixtures ────────────────────────────────────────────────────────────────

fn txid(n: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = n;
    Txid::from_stored(b)
}

/// A detail whose summary carries `status` at `height` (tip-102 test rows):
/// a +0.5 RTM receive — a foreign coin in (P6-V13: so rl-core knows no fee,
/// as for every incoming payment), the payment out.
fn detail(status: TxStatus, height: Option<u32>) -> TxDetail {
    TxDetail {
        summary: TxSummary {
            txid: txid(1),
            status,
            net_sats: 50_000_000,
            height,
            timestamp: 1_700_000_000,
            label: Some("alice".to_owned()),
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        }],
        outputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: Some(50_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: None,
        special_fee_sats: None,
    }
}

fn tip_flush(height: u32) -> UiFlush {
    UiFlush {
        tip: Some(TipInfo {
            height,
            hash: rl_core::BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    }
}

/// The app on TxDetail with the VM wired (node-less: no `Core`).
fn app_on_tx_detail() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::TxDetail,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the route mirror shows TxDetail"
    );
    (app, vm)
}

fn tx_detail(app: &rl_gui::App) -> rl_gui::TxDetail<'_> {
    app.global::<rl_gui::TxDetail>()
}

// ── 1. the confirmed example: the count folds into the badge ──────────────

#[test]
fn unconfirmed_row_folds_the_count_into_the_badge() {
    let (app, vm) = app_on_tx_detail();

    // Loading first (a tap opened the screen): nothing found yet.
    vm.lock()
        .expect("vm lock")
        .handle_flush(&UiFlush::default());
    assert!(!tx_detail(&app).get_found());
    assert!(!tx_detail(&app).get_loading());

    // The tip arrives, then the detail (height 100 under tip 102).
    vm.lock().expect("vm lock").handle_flush(&tip_flush(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));

    let g = tx_detail(&app);
    assert!(g.get_found(), "the detail is found");
    // P6-BADGE-2: three of six blocks — the user reads "Unconfirmed 3/6"
    // in the badge (no separate progress line any more).
    assert_eq!(
        g.get_badge_status(),
        rl_gui::BadgeStatus::Pending,
        "under six blocks → the Pending badge"
    );
    assert_eq!(
        g.get_badge_label().as_str(),
        "Unconfirmed 3/6",
        "102 − 100 + 1 confirmations fold into the badge"
    );
    assert!(!g.get_instant_locked(), "no InstantSend lock");
    assert_eq!(
        g.get_amount().as_str(),
        "+0.5 RTM",
        "the net amount renders"
    );
    assert_eq!(g.get_label().as_str(), "alice", "the label renders");
    // P6-V13 (finding 018, replaces "the fee line renders"): a receive's fee
    // is unknown — no fee card at all.
    assert_eq!(g.get_miner_fee().as_str(), "");
    assert!(!g.get_has_fee());
}

// ── 2. the instant and final examples carry their badges ───────────────────

#[test]
fn instant_and_final_badges() {
    let (app, vm) = app_on_tx_detail();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Instant, Some(100))));
    // P6-BADGE-2: an InstantSend-locked payment once in a block reads
    // "Confirmed" (no count) and carries the lock icon.
    assert_eq!(
        tx_detail(&app).get_badge_status(),
        rl_gui::BadgeStatus::Confirmed,
        "the lock + first block → Confirmed"
    );
    assert!(
        tx_detail(&app).get_instant_locked(),
        "the lock icon flag is set"
    );
    assert_eq!(
        tx_detail(&app).get_badge_label().as_str(),
        "Confirmed",
        "the word for a locked payment"
    );

    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Final, Some(100))));
    // The ledger's Final (a ChainLock) reads "Confirmed" too.
    assert_eq!(
        tx_detail(&app).get_badge_status(),
        rl_gui::BadgeStatus::Confirmed,
        "Final reads Confirmed — no separate Final word"
    );
    assert_eq!(
        tx_detail(&app).get_badge_label().as_str(),
        "Confirmed",
        "the word once confirmed"
    );
}

// ── 3. an unknown txid shows "not found" ────────────────────────────────────

#[test]
fn unknown_txid_is_not_found() {
    let (app, vm) = app_on_tx_detail();

    vm.lock().expect("vm lock").apply_tx_detail(None);
    let g = tx_detail(&app);
    assert!(!g.get_found(), "an unknown txid → not found");
    assert!(!g.get_loading(), "the fetch is done");
}

// ── 4. P6-V13 (finding 019): explorer links ───────────────────────────────

/// The explorer link labels the screen renders.
const TX_LINK: &str = "Open transaction in the explorer";

/// The address link label for `a`.
fn addr_link(a: &Address) -> String {
    format!(
        "Open address {} in the explorer",
        a.display(&Params::MAINNET)
    )
}

/// The element labelled `label` with role Button, if it renders.
fn button(app: &rl_gui::App, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
}

/// Click the Button labelled `label` (asserting it renders).
fn click(app: &rl_gui::App, label: &str) {
    button(app, label)
        .unwrap_or_else(|| panic!("no button \"{label}\" renders"))
        .mock_single_click(PointerEventButton::Left);
}

/// The notice card renders.
fn notice_up(app: &rl_gui::App) -> bool {
    ElementHandle::find_by_accessible_label(app, "Explorer notice")
        .next()
        .is_some()
}

/// A temp data dir holding `gui_toml` (removed by the caller).
fn temp_data_dir(tag: &str, gui_toml: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-v13-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("gui.toml"), gui_toml).expect("gui.toml");
    dir
}

/// The recorded browser launches (the opener seam — no browser starts).
type Launches = Rc<std::cell::RefCell<Vec<rl_gui::vm::tx_detail::BrowserCommand>>>;

/// The app on `initial` with gui.toml loaded from `dir` the way bootstrap
/// does it (`set_gui_settings` + `apply_gui_config`), a recording browser
/// opener, and a window tall enough for every row.
fn app_with_config(
    initial: Screen,
    dir: &std::path::Path,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Launches) {
    let cfg = rl_gui::config::GuiConfig::load(dir).expect("gui.toml loads");
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1400.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        initial,
    )));
    let launches: Launches = Rc::default();
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.set_gui_settings(cfg.network, cfg.explorer_links);
        v.apply_gui_config(cfg);
        let sink = launches.clone();
        v.set_browser_opener(Box::new(move |c| {
            sink.borrow_mut().push(c.clone());
            Ok(())
        }));
    }
    vm::wire(&app, &vm);
    (app, vm, launches)
}

/// Open the received payment with foreign inputs on the detail screen.
fn open_received(vm: &Rc<Mutex<AppVm>>) {
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(txid(2).to_display_hex());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(received_with_foreign_inputs()));
}

/// The last argument of each recorded launch (the URL).
fn launched_urls(l: &Launches) -> Vec<String> {
    l.borrow()
        .iter()
        .map(|c| c.args.last().cloned().unwrap_or_default())
        .collect()
}

/// Bug 1: the Settings switch reaches an open transaction at once — flip
/// the switch element, open a transaction: the links are there; flip it
/// back: they are gone. No restart. (Before, the tx detail read the value
/// once at startup.)
#[test]
fn the_settings_switch_shows_and_hides_the_links_without_a_restart() {
    let dir = temp_data_dir("switch", "explorer_links = false\n");
    let (app, vm, _l) = app_with_config(Screen::Settings, &dir);
    let switch = || {
        ElementHandle::find_by_accessible_label(app.as_ref(), "Explorer links")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Switch))
            .expect("the Explorer links switch")
    };

    // Off in gui.toml: a transaction shows no links.
    open_received(&vm);
    assert!(button(&app, TX_LINK).is_none(), "off: no txid link");

    // Settings: flip the switch on (a real click), back to the detail.
    // The detail's Back control returns to Settings (the screen it opened over).
    click(&app, "Back");
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    switch().mock_single_click(PointerEventButton::Left);
    open_received(&vm);
    assert!(button(&app, TX_LINK).is_some(), "on: the txid is a link");
    assert!(
        button(&app, &addr_link(&addr(1))).is_some(),
        "on: an output address is a link"
    );

    // Flip it off again: the links go.
    click(&app, "Back");
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    switch().mock_single_click(PointerEventButton::Left);
    open_received(&vm);
    assert!(button(&app, TX_LINK).is_none(), "off again: no txid link");
    assert!(button(&app, &addr_link(&addr(1))).is_none());
    // The plain id text is back in its place.
    let id_short = app.global::<rl_gui::TxDetail>().get_txid_short();
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            &format!("Transaction id {id_short}")
        )
        .next()
        .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fresh gui.toml (no key): the links are on (the owner, 11-22); regtest
/// shows none.
#[test]
fn links_are_on_by_default_and_regtest_shows_none() {
    let dir = temp_data_dir("default", "theme = \"light\"\n");
    let (app, vm, _l) = app_with_config(Screen::TxDetail, &dir);
    open_received(&vm);
    assert!(button(&app, TX_LINK).is_some(), "on by default");
    // One link per address row: the P2PKH input and both outputs.
    for a in [addr(0), addr(1), addr(2)] {
        assert!(button(&app, &addr_link(&a)).is_some(), "{a:?} is a link");
    }
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(Chain::Regtest, true);
    open_received(&vm);
    assert!(button(&app, TX_LINK).is_none(), "regtest: no explorer");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The one-time notice: the first click shows it and opens nothing; Cancel
/// closes it; Open opens the held link and persists "seen"; later clicks
/// open at once. Every step clicks the real elements.
#[test]
fn the_first_link_click_shows_the_notice_once() {
    let dir = temp_data_dir("notice", "");
    let (app, vm, launches) = app_with_config(Screen::TxDetail, &dir);
    open_received(&vm);

    click(&app, TX_LINK);
    assert!(notice_up(&app), "the first click shows the notice");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Explorer notice text")
            .next()
            .is_some()
    );
    assert!(launches.borrow().is_empty(), "nothing opened yet");

    click_id(&app, "notice-cancel-b");
    assert!(!notice_up(&app), "Cancel closes it");
    assert!(launches.borrow().is_empty(), "Cancel opens nothing");

    click(&app, &addr_link(&addr(1)));
    assert!(notice_up(&app), "not accepted yet: it asks again");
    click_id(&app, "notice-open-b");
    assert!(!notice_up(&app));
    assert_eq!(
        launched_urls(&launches),
        vec![format!(
            "https://explorer.raptoreum.com/address/{}",
            addr(1).display(&Params::MAINNET)
        )],
        "Open opened the clicked address"
    );
    let saved = rl_gui::config::GuiConfig::load(&dir).expect("reload");
    assert!(saved.explorer_notice_seen, "gui.toml remembers the notice");

    // Later: straight to the browser.
    click(&app, TX_LINK);
    assert!(!notice_up(&app), "never again");
    assert_eq!(
        launched_urls(&launches).last().map(String::as_str),
        Some(format!("https://explorer.raptoreum.com/transaction/{}", txid(2)).as_str())
    );
    // The command is the platform launcher, never a shell.
    for c in launches.borrow().iter() {
        assert!(!c.program.contains("cmd"), "no shell: {}", c.program);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A notice accepted in an earlier run (gui.toml) does not come back.
#[test]
fn an_accepted_notice_stays_accepted_across_runs() {
    let dir = temp_data_dir("seen", "explorer_notice_seen = true\n");
    let (app, vm, launches) = app_with_config(Screen::TxDetail, &dir);
    open_received(&vm);
    click(&app, TX_LINK);
    assert!(!notice_up(&app));
    assert_eq!(launches.borrow().len(), 1, "opened at once");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Accessibility: the links are buttons with names; the plain id text and
/// the copy icons stay.
#[test]
fn the_links_are_named_buttons_beside_the_copy_icons() {
    let dir = temp_data_dir("a11y", "");
    let (app, vm, _l) = app_with_config(Screen::TxDetail, &dir);
    open_received(&vm);
    let link = button(&app, TX_LINK).expect("the txid link");
    assert_eq!(link.accessible_role(), Some(AccessibleRole::Button));
    assert!(button(&app, "Copy transaction id").is_some(), "copy stays");
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Copy output address").count(),
        2,
        "the output copy icons stay"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-V13 (finding 018): the fee card ─────────────────────────────────────

/// The fee card is absent for a receive (no empty gap: the inputs heading
/// sits one column spacing under the time line) and present for an own
/// send.
#[test]
fn the_fee_card_shows_only_with_a_known_fee() {
    let (app, vm) = app_on_tx_detail();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1400.0,
        }));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));
    let card =
        || ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::fee-card").next();
    assert!(card().is_none(), "a receive has no fee card");
    // No gap where the card was: the label block follows the info lines at
    // one column spacing (s3). Review C2 put the height/confirmations line
    // under the time line, so the measurement starts at the LAST info line
    // (an unconfirmed tx leaves the time line last, as before this review).
    let time_val = app.global::<rl_gui::TxDetail>().get_time();
    let time = ElementHandle::find_by_accessible_label(
        app.as_ref(),
        &format!("Transaction time {time_val}"),
    )
    .next()
    .expect("the time line");
    let height_line = ElementHandle::find_by_accessible_label(app.as_ref(), "Block height: 100")
        .next()
        .expect("the height line (the last info line)");
    // The C2 stacking itself: the height line sits one s1 under the time
    // line (never inline).
    let s1 = app.global::<rl_gui::Theme>().get_s1();
    let stack =
        height_line.absolute_position().y - (time.absolute_position().y + time.size().height);
    assert!(
        (stack - s1).abs() <= 1.0,
        "the height line sits {stack:.1} px under the time line (want {s1:.0})"
    );
    let label = ElementHandle::find_by_accessible_label(app.as_ref(), "Label caption")
        .next()
        .expect("the label row");
    let gap = label.absolute_position().y
        - (height_line.absolute_position().y + height_line.size().height);
    let s3 = app.global::<rl_gui::Theme>().get_s3();
    assert!(
        (gap - s3).abs() <= 1.0,
        "the label row sits {gap:.1} px under the height line (want {s3:.0})"
    );

    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    assert!(card().is_some(), "an own send shows its fee card");
    assert_eq!(tx_detail(&app).get_miner_fee().as_str(), "0.0001 RTM");
}

// ── P6-V13 (finding 017): grouped inputs ───────────────────────────────────

/// The owner's receive: 11 coins from one sender ⇒ one row "×11 inputs", one
/// copy icon, the heading "Inputs (11)", and the count text fits at 480 px.
#[test]
fn eleven_inputs_from_one_address_render_as_one_row_that_fits() {
    let (app, vm) = app_on_tx_detail();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 1400.0,
        }));
    let mut d = received_with_foreign_inputs();
    d.inputs = vec![d.inputs[0].clone(); 11];
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(txid(2).to_display_hex());
    vm.lock().expect("vm lock").apply_tx_detail(Some(d));
    for _ in 0..4 {
        flush();
    }
    let g = tx_detail(&app);
    assert_eq!(g.get_inputs_title().as_str(), "Inputs (11)");
    let ids = |id: &str| -> Vec<ElementHandle> {
        ElementHandle::find_by_element_id(app.as_ref(), &format!("TxDetailScreen::{id}")).collect()
    };
    let (rows, icons, values) = (ids("input-row"), ids("copy-in-b"), ids("val-t"));
    assert_eq!(rows.len(), 1, "one row for the one address");
    assert_eq!(icons.len(), 1, "one copy icon");
    assert_eq!(values.len(), 1);
    let label = format!("{}, 11 inputs", addr(0).display(&Params::MAINNET));
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &label)
            .next()
            .is_some(),
        "the row reads \"<address>, 11 inputs\""
    );
    let (rp, rs) = (rows[0].absolute_position(), rows[0].size());
    let (vp, vs) = (values[0].absolute_position(), values[0].size());
    let (ip, is) = (icons[0].absolute_position(), icons[0].size());
    assert!(
        vs.width >= 40.0,
        "the count text is drawn whole ({:.1} px)",
        vs.width
    );
    assert!(
        vp.x + vs.width <= rp.x + rs.width + 0.5 && vp.x >= ip.x + is.width,
        "the count text ({:.1}..{:.1}) fits between the icon and the row edge ({:.1})",
        vp.x,
        vp.x + vs.width,
        rp.x + rs.width
    );
}

/// Click the screen element `id` (a KitButton by its element id — the
/// notice's buttons; their labels repeat elsewhere in the app).
fn click_id(app: &rl_gui::App, id: &str) {
    ElementHandle::find_by_element_id(app, &format!("TxDetailScreen::{id}"))
        .next()
        .unwrap_or_else(|| panic!("no {id} renders"))
        .mock_single_click(PointerEventButton::Left);
}

// ── 5. tapping an activity row opens the detail ────────────────────────────

#[test]
fn activity_row_tap_opens_detail() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Activity,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), Screen::Activity.discriminant());

    // One history row, then tap it.
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[TxSummary {
            txid: txid(3),
            status: TxStatus::Confirmed,
            net_sats: 25_000_000,
            height: Some(100),
            timestamp: 1_700_000_000,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        }],
    );
    ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
        .next()
        .expect("the row tap area")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the tap navigates to the tx detail"
    );
    // The fetch went in flight (node-less: no result until we feed one).
    assert!(tx_detail(&app).get_loading());

    // The result lands: the screen fills in.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));
    assert!(tx_detail(&app).get_found());
    assert_eq!(
        tx_detail(&app).get_badge_label().as_str(),
        "Unconfirmed 3/6",
        "the count folded into the badge (P6-BADGE-2)"
    );
}

// ── P5-FX-018: the label lands on the right address (the owner's D6) ─────────

/// The node-captured mainnet vector addresses (test-vectors/addresses/
/// mainnet.json — the same three the address-book tests use).
fn addr(which: u8) -> Address {
    let s = match which {
        0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh (the payee)
        1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh (the payer)
        _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ", // our receiving output
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

/// A RECEIVED payment (net +): the external payer's coin in, our receiving
/// output (decodable) out.
fn received_detail() -> TxDetail {
    TxDetail {
        summary: TxSummary {
            txid: txid(2),
            status: TxStatus::Confirmed,
            net_sats: 50_000_000,
            height: Some(100),
            timestamp: 1_700_000_001,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: Some(addr(1)),
            value_sats: Some(100_000_000),
            is_ours: false,
            asset: None,
        }],
        outputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: Some(addr(2)),
            value_sats: Some(50_000_000),
            is_ours: true,
            asset: None,
        }],
        miner_fee_sats: Some(10_000),
        special_fee_sats: None,
    }
}

/// A SENT payment (net −): our coin in; the payee's output first, change to
/// us after.
fn sent_detail() -> TxDetail {
    TxDetail {
        summary: TxSummary {
            txid: txid(3),
            status: TxStatus::Confirmed,
            net_sats: -50_000_000,
            height: Some(101),
            timestamp: 1_700_000_002,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: Some(addr(2)),
            value_sats: Some(100_000_000),
            is_ours: true,
            asset: None,
        }],
        outputs: vec![
            ScriptView {
                script: vec![0x76, 0x41],
                address: Some(addr(0)),
                value_sats: Some(45_000_000),
                is_ours: false,
                asset: None,
            },
            ScriptView {
                script: vec![0x76, 0x41],
                address: Some(addr(2)),
                value_sats: Some(44_990_000),
                is_ours: true,
                asset: None,
            },
        ],
        miner_fee_sats: Some(10_000),
        special_fee_sats: None,
    }
}

#[test]
fn a_received_tx_offers_label_edit_on_its_receiving_output() {
    let (app, vm) = app_on_tx_detail();
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(received_detail()));
    let g = tx_detail(&app);
    assert!(g.get_found(), "the detail loads");
    assert!(
        g.get_label_editable(),
        "a RECEIVED tx offers Edit label (the finding's received-tx gap)"
    );
    // The write target is our RECEIVING output — never the payer's input.
    assert_eq!(
        vm.lock().expect("vm lock").tx_detail().address(),
        Some(addr(2)),
        "the edit targets the receiving output"
    );
}

#[test]
fn a_sent_txs_label_lands_on_the_payee_and_survives_a_reread() {
    let (app, vm) = app_on_tx_detail();
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    let g = tx_detail(&app);
    assert!(g.get_label_editable(), "a sent tx offers Edit label");

    // Open the edit: the draft targets the PAYEE — not our change output,
    // not the spent input (the finding's "label moves to the funding
    // deposit").
    g.invoke_edit_label_requested();
    assert!(g.get_label_editing(), "the edit opens");
    assert_eq!(
        vm.lock()
            .expect("vm lock")
            .tx_detail()
            .label_draft()
            .map(|d| d.address),
        Some(addr(0)),
        "the draft targets the payee"
    );

    // Type and Save: the write lands (node-less: the landing is simulated),
    // the edit closes — and NO optimistic patch: the label stays what Core
    // last returned.
    g.invoke_set_label_text("Alice".into());
    g.invoke_save_label_clicked();
    vm.lock().expect("vm lock").apply_tx_label(Ok(()));
    assert!(!g.get_label_editing(), "the edit closes on success");
    assert_eq!(
        g.get_label().as_str(),
        "",
        "no optimistic patch before the re-read"
    );

    // The re-read settles the UI: Core now resolves the label from its
    // outputs (the payee's) — the detail shows it, and a further re-read of
    // the same read keeps it (it stands on Core's resolution, not on a UI
    // patch).
    let mut reread = sent_detail();
    reread.summary.label = Some("Alice".into());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(reread.clone()));
    assert_eq!(
        g.get_label().as_str(),
        "Alice",
        "the re-read shows the write"
    );
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(reread.clone()));
    assert_eq!(
        g.get_label().as_str(),
        "Alice",
        "the label survives a further re-read"
    );
}

// ── P5-V-F2 F8: the label value is not clipped at the window edge ───────────

/// One layout pass (the send-form UI tests' flush).
fn flush() {
    slint::platform::update_timers_and_animations();
}

/// The app on TxDetail at `(width, height)` with the confirmed detail applied
/// (the fixture's label "alice" renders the read-only label row).
fn labelled_at(width: f32, height: f32) -> Rc<rl_gui::App> {
    let (app, vm) = app_on_tx_detail();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..10 {
        flush();
    }
    vm.lock()
        .expect("vm lock")
        .handle_flush(&UiFlush::default());
    vm.lock().expect("vm lock").handle_flush(&tip_flush(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));
    for _ in 0..10 {
        flush();
    }
    app
}

/// P5-V-F2 (F8): the label value's right edge stays inside the window minus
/// one Theme padding (s4 = 16) at BOTH the default and the minimum window —
/// before, the label block bound to `parent.width` (the Flickable's viewport
/// in 1.18.1), overflowed the column's right padding by one padding and the
/// value ran to the window edge (the shot showed only "ali…" of "alice").
/// Geometry from the testing backend, never a screenshot (the P5-A3-2-F2
/// pattern). One `#[test]` per size: the testing platform initializes once
/// per thread (Fable 047).
fn assert_label_fits(app: &Rc<rl_gui::App>, window_w: f32) {
    let label_val = app.global::<rl_gui::TxDetail>().get_label();
    let label = ElementHandle::find_by_accessible_label(
        app.as_ref(),
        &format!("Transaction label {label_val}"),
    )
    .next()
    .unwrap_or_else(|| panic!("the label value element at {window_w}"));
    let p = label.absolute_position();
    let s = label.size();
    let right = p.x + s.width;
    let limit = window_w - 16.0; // Theme.s4
    assert!(
        right <= limit + 0.5,
        "label value right edge {right:.1} exceeds window − Theme.s4 ({limit:.0}) at {window_w}"
    );
    assert!(
        p.x >= 15.5,
        "label value left edge {:.1} clipped inside the window padding",
        p.x
    );
    // P5-FX-STY-R F1 (style call B5): the value sits BESIDE its caption too —
    // its left edge is one row spacing (Theme.s3) right of the caption's
    // right edge (±1 px), not merely in bounds. Before the fix both Texts
    // took half the row each and the value rendered at the row's centre.
    let caption = ElementHandle::find_by_accessible_label(app.as_ref(), "Label caption")
        .next()
        .unwrap_or_else(|| panic!("the label caption element at {window_w}"));
    let cp = caption.absolute_position();
    let cs = caption.size();
    let caption_right = cp.x + cs.width;
    let gap = p.x - caption_right;
    let spacing = app.global::<rl_gui::Theme>().get_s3();
    let value_left = p.x;
    // P5-FX-STY-R F1 (style call B5): the value must NOT sit at the row's
    // centre — its left edge stays in the window's left half (before the fix
    // it rendered at x≈510 at 1024 and x≈246 at 480, one row spacing right of
    // the row's mid-point). The gap check below alone cannot catch the old
    // equal-halves layout: two halves separated by the row spacing also give
    // a gap of exactly Theme.s3, so both assertions are needed.
    assert!(
        value_left < window_w / 2.0,
        "label value left edge {value_left:.1} sits past the window's mid-point \
         ({:.1} at {window_w}) — the value renders at the row's centre",
        window_w / 2.0
    );
    assert!(
        (gap - spacing).abs() <= 1.0,
        "value left edge {value_left:.1} is {gap:.1} px right of the caption's right \
         edge ({caption_right:.1}), want one row spacing (Theme.s3 = {spacing:.0} px) \
         ± 1 at {window_w}"
    );
}

#[test]
fn label_value_fits_at_default_size() {
    assert_label_fits(&labelled_at(1024.0, 700.0), 1024.0);
}

#[test]
fn label_value_fits_at_minimum_size() {
    let app = labelled_at(480.0, 360.0);
    scroll_detail_to(&app, "Transaction label alice", 360.0);
    assert_label_fits(&app, 480.0);
}

/// P6-V10: at the minimum window (480x360) the permanent top strip (finding
/// 016) puts the label row below the fold. The page SCROLLS there — nothing
/// is hidden or clipped: the kit bar shows, and a pointer scroll on the
/// page's Flickable (small steps; a negative delta scrolls down in 1.18)
/// brings `label` fully inside the viewport and the window.
fn scroll_detail_to(app: &Rc<rl_gui::App>, label: &str, window_h: f32) {
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::flick")
        .next()
        .expect("the detail page's Flickable");
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::scroll-bar")
            .next()
            .is_some(),
        "the bar shows (the page scrolls at this size)"
    );
    let (fp, fs) = (flick.absolute_position(), flick.size());
    for _ in 0..80 {
        if let Some(e) = ElementHandle::find_by_accessible_label(app.as_ref(), label).next() {
            let (p, s) = (e.absolute_position(), e.size());
            if s.height > 0.0
                && p.y >= fp.y - 0.5
                && p.y + s.height <= fp.y + fs.height + 0.5
                && p.y + s.height <= window_h + 0.5
            {
                return;
            }
        }
        flick.scroll(0.0, -24.0);
        flush();
    }
    panic!("{label:?} never scrolled fully into the detail page's viewport");
}

/// P6-UI1-F1 (UI1-R F1): the amount card's value is drawn at the minimum window. With the
/// 32 px amount and 24 px card padding, the Flickable column clamped to the 360 px viewport
/// squashed the card until the value had no room and vanished (pixel-verified by the
/// reviewer). The value element must be at least one amount line tall and inside its card.
#[test]
fn amount_value_visible_at_minimum_size() {
    let app = labelled_at(480.0, 360.0);
    let value = ElementHandle::find_by_element_id(app.as_ref(), "KitCard::value-t")
        .next()
        .expect("the amount card's value is visible at 480x360");
    let card = ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::amount-card")
        .next()
        .expect("the amount card");
    let (vp, vs) = (value.absolute_position(), value.size());
    let (cp, cs) = (card.absolute_position(), card.size());
    assert!(
        vs.height >= 30.0,
        "the amount value is {:.1} px tall (squashed; it needs one 32 px line)",
        vs.height
    );
    assert!(
        vp.y >= cp.y - 0.5 && vp.y + vs.height <= cp.y + cs.height + 0.5,
        "the amount value (y={:.1}..{:.1}) escapes its card (y={:.1}..{:.1})",
        vp.y,
        vp.y + vs.height,
        cp.y,
        cp.y + cs.height
    );
}

// ── Fable 031 (B5): the "Yours" chip and the received-tx special fee ────────

/// B5: our side of the detail reads "(yours)" in the rows' accessible
/// labels (before: "(us)"), and the other side carries no marker at all.
#[test]
fn our_side_reads_yours_not_us() {
    let (app, vm) = app_on_tx_detail();
    // Room for the whole screen first (the Flickable culls below the fold —
    // the outputs sit under the fee block; the ui_receive room pattern).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    let g = tx_detail(&app);
    assert!(g.get_found(), "the detail loads");
    // Our change output: address + " (yours)" + the formatted value.
    let ours = format!(
        "{} (yours) {}",
        addr(2).display(&Params::MAINNET),
        rl_gui::vm::format::amount_string(44_990_000)
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &ours)
            .next()
            .is_some(),
        "our change output's row reads \"… (yours)\" (before: \"(us)\")"
    );
    // The payee's row carries no marker between address and value.
    let payee = format!(
        "{} {}",
        addr(0).display(&Params::MAINNET),
        rl_gui::vm::format::amount_string(45_000_000)
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &payee)
            .next()
            .is_some(),
        "the payee's row is unmarked"
    );
}

/// B5: a RECEIVED tx never shows the special-fee row (the fee is charged to
/// the sender's tx); a sent tx with the same fee still shows it.
#[test]
fn a_received_tx_hides_the_special_fee_row() {
    let (app, vm) = app_on_tx_detail();
    let mut d = received_detail();
    d.special_fee_sats = Some(200_000_000);
    vm.lock().expect("vm lock").apply_tx_detail(Some(d));
    let g = tx_detail(&app);
    assert!(g.get_found(), "the detail loads");
    assert_eq!(
        g.get_special_fee(),
        "",
        "a received tx shows no special-fee row (Fable 031 B5)"
    );
    // The same fee on a SENT tx still renders its row.
    let mut s = sent_detail();
    s.special_fee_sats = Some(200_000_000);
    vm.lock().expect("vm lock").apply_tx_detail(Some(s));
    assert!(
        !g.get_special_fee().is_empty(),
        "a sent tx still shows its special fee"
    );
}

// ── P6-UI2b: the txid row (truncated form + Copy of the full id) ───────────

/// A distinctive fixture txid: head and tail differ, so a wrong truncation
/// cannot hide. Its DISPLAY hex is what the row renders and Copy copies
/// (AGENTS rule 7: stored bytes are the reverse of this string).
const FIXTURE_TXID_DISPLAY: &str =
    "8f091a2d00000000000000000000000000000000000000000000000014e4ba6e";

fn fixture_txid() -> Txid {
    Txid::from_display_hex(FIXTURE_TXID_DISPLAY).expect("fixture hex parses")
}

/// The row shows the middle-truncated id ("…", first 8 + last 8) while the
/// full hex rides along for Copy; both stand before the fetch lands (the
/// selection predates it) and after, when the row itself renders.
#[test]
fn the_txid_row_shows_the_truncated_form_of_the_full_hex() {
    let (app, vm) = app_on_tx_detail();
    // Room for the whole screen first (the Flickable culls below the fold —
    // the ui_receive room pattern).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(FIXTURE_TXID_DISPLAY.to_owned());

    // Loading: the global already carries both forms — the selection
    // predates the fetch.
    let g = tx_detail(&app);
    assert!(g.get_loading(), "the fetch is in flight");
    assert_eq!(g.get_txid().as_str(), FIXTURE_TXID_DISPLAY, "the full hex");
    assert_eq!(
        g.get_txid_short().as_str(),
        "8f091a2d…14e4ba6e",
        "middle-truncated: first 8 + last 8"
    );

    // Found: the row renders — the truncated text (content info) + the copy
    // icon — and both forms stand.
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));
    assert!(g.get_found());
    assert_eq!(g.get_txid().as_str(), FIXTURE_TXID_DISPLAY);
    assert_eq!(g.get_txid_short().as_str(), "8f091a2d…14e4ba6e");
    // P6-V13: with explorer links on (the default) the id is the link.
    let link = button(&app, TX_LINK).expect("the txid link renders");
    assert_eq!(link.accessible_role(), Some(AccessibleRole::Button));
    // Links off: the plain id text (content info) takes its place.
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(Chain::Mainnet, false);
    let id_short = app.global::<rl_gui::TxDetail>().get_txid_short();
    let row = ElementHandle::find_by_accessible_label(
        app.as_ref(),
        &format!("Transaction id {id_short}"),
    )
    .next()
    .expect("the txid row's text renders");
    assert_eq!(row.accessible_role(), Some(AccessibleRole::ContentInfo));
    let copy = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy transaction id")
        .next()
        .expect("the copy icon renders");
    assert_eq!(copy.accessible_role(), Some(AccessibleRole::Button));
}

/// The copy icon's outcome path (node-less): with a selection the click
/// runs AppVm::copy_txid without a `Core` handle — the clipboard write
/// cannot run, the typed error toasts (pattern 25's outcome path, as the
/// receive screen's copy test). The full-hex write itself is pinned by
/// the VM unit tests with a fake clipboard (the production ArboardClipboard
/// is created on the command thread there).
#[test]
fn the_copy_icon_toasts_the_typed_error_and_copies_the_full_id_path() {
    let (app, vm) = app_on_tx_detail();
    // Room for the whole screen first (the Flickable culls below the fold).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    // A selection, so the icon has something to copy.
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(FIXTURE_TXID_DISPLAY.to_owned());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));

    // Node-less: the click runs AppVm::copy_txid without a `Core` handle —
    // the clipboard write cannot run, the typed error lands as a toast
    // (the full-hex write itself is pinned by the VM unit tests with a
    // fake clipboard; the production ArboardClipboard is created on the
    // command thread there).
    let copy = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy transaction id")
        .next()
        .expect("the copy icon renders");
    copy.mock_single_click(PointerEventButton::Left);
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the copy result is pending"
    );
    assert!(
        app.get_toast_visible(),
        "a toast appears for the failed copy"
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Copy failed",
        "the toast announces the failure"
    );
}

/// An output's value reads in the TEXT colour (was success green): the
/// pin is the `TxDetail.out-value-color` binding the rows read — one
/// place, pinned against the theme token (Fable 031 B1's "money is the
/// text colour" extended to the detail rows; direction is the "Yours"
/// badge alone).
#[test]
fn an_output_value_reads_in_the_text_colour() {
    let (app, vm) = app_on_tx_detail();
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(fixture_txid().to_display_hex());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    let g = tx_detail(&app);
    assert!(g.get_found());
    let theme = app.global::<rl_gui::Theme>();
    assert_eq!(
        g.get_out_value_color(),
        theme.get_text(),
        "the output values bind to the text colour, not success green"
    );
}

// ── P6-M9: copy icons on the address rows ──────────────────────────────────

/// A fake clipboard (pattern 25's seam): records what it was asked to copy.
#[derive(Default)]
struct FakeClipboard {
    copied: Vec<String>,
}

impl rl_gui::clipboard::Clipboard for FakeClipboard {
    fn copy_text(&mut self, text: &str) -> Result<(), rl_gui::clipboard::ClipboardError> {
        self.copied.push(text.to_owned());
        Ok(())
    }
}

/// The owner's receive shape (FINDINGS M9/M12): a foreign P2PKH input (rl-core
/// named its address from the scriptSig; no value), a foreign input whose
/// script names no address, the payer's change and our receiving output.
fn received_with_foreign_inputs() -> TxDetail {
    TxDetail {
        inputs: vec![
            ScriptView {
                script: vec![0x47, 0x30, 0x44],
                address: Some(addr(0)),
                value_sats: None,
                is_ours: false,
                asset: None,
            },
            ScriptView {
                script: vec![0x00, 0x47, 0x30],
                address: None,
                value_sats: None,
                is_ours: false,
                asset: None,
            },
        ],
        outputs: vec![
            ScriptView {
                script: vec![0x76, 0xa9],
                address: Some(addr(1)),
                value_sats: Some(40_000_000),
                is_ours: false,
                asset: None,
            },
            ScriptView {
                script: vec![0x76, 0xa9],
                address: Some(addr(2)),
                value_sats: Some(50_000_000),
                is_ours: true,
                asset: None,
            },
        ],
        miner_fee_sats: None,
        ..received_detail()
    }
}

/// The app on a loaded `received_with_foreign_inputs` detail, tall enough
/// for every row (the Flickable culls below the fold).
fn app_on_foreign_inputs() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let (app, vm) = app_on_tx_detail();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1400.0,
        }));
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(txid(2).to_display_hex());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(received_with_foreign_inputs()));
    assert!(tx_detail(&app).get_found());
    (app, vm)
}

#[test]
fn every_address_row_has_a_copy_icon_that_copies_the_full_address() {
    use slint::Model;
    let (app, _vm) = app_on_foreign_inputs();
    let g = tx_detail(&app);

    // The rows as the VM formatted them: the P2PKH input shows its address
    // without an amount; only the address-less input reads "Unknown script".
    let inputs = g.get_inputs();
    let first = inputs.row_data(0).expect("input 0");
    assert_eq!(first.address.as_str(), addr(0).display(&Params::MAINNET));
    assert_eq!(first.value.as_str(), "", "no amount: no previous output");
    let second = inputs.row_data(1).expect("input 1");
    assert_eq!(second.address.as_str(), "Unknown script");
    assert_eq!(second.copy_address.as_str(), "", "nothing to copy");
    // P6-V13 (finding 018, reverses M12's "Paid by the sender"): an
    // incoming payment's fee is unknown — no fee card.
    assert_eq!(g.get_miner_fee().as_str(), "");
    assert!(!g.get_has_fee());

    // One copy icon per row WITH an address: 1 input (not the unknown
    // script), both outputs.
    let in_icons: Vec<_> =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Copy input address").collect();
    let out_icons: Vec<_> =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Copy output address").collect();
    assert_eq!(in_icons.len(), 1, "the address-less input has no icon");
    assert_eq!(out_icons.len(), 2, "every output address row has one");
    for icon in in_icons.iter().chain(&out_icons) {
        assert_eq!(icon.accessible_role(), Some(AccessibleRole::Button));
    }

    // The FakeClipboard seam (pattern 25): the screen's callback goes to a
    // fake instead of the command thread's arboard; each click hands over
    // the row's FULL address (the row text elides, the copy never does).
    let fake = Rc::new(std::cell::RefCell::new(FakeClipboard::default()));
    let sink = fake.clone();
    g.on_copy_address_requested(move |a| {
        use rl_gui::clipboard::Clipboard;
        sink.borrow_mut().copy_text(&a).expect("the fake copies");
    });
    for icon in in_icons.iter().chain(&out_icons) {
        icon.mock_single_click(PointerEventButton::Left);
    }
    assert_eq!(
        fake.borrow().copied,
        vec![
            addr(0).display(&Params::MAINNET),
            addr(1).display(&Params::MAINNET),
            addr(2).display(&Params::MAINNET),
        ],
        "each click copied its row's full address, in row order"
    );
}

/// The production wiring's failure path (node-less: no `Core` handle, so
/// AppVm::copy_tx_address cannot reach a clipboard): the click toasts the
/// typed error — never a panic.
#[test]
fn an_address_copy_that_fails_toasts_copy_failed() {
    let (app, vm) = app_on_foreign_inputs();
    let icon = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy output address")
        .next()
        .expect("an output copy icon");
    icon.mock_single_click(PointerEventButton::Left);
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the copy result is pending"
    );
    assert!(
        app.get_toast_visible(),
        "a toast appears for the failed copy"
    );
    assert_eq!(app.get_toast_message().as_str(), "Copy failed");
}

/// At the minimum width the copy icon fits every row: inside the row (the
/// 32 px icon in the 48 px row), left of the value, and the value inside
/// the row's right edge — with the "Yours" chip and an eight-decimal amount
/// (the widest row: the owner's receive had such values).
#[test]
fn the_copy_icon_fits_each_row_at_minimum_width() {
    let (app, vm) = app_on_tx_detail();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 1400.0,
        }));
    let mut d = sent_detail();
    d.inputs[0].value_sats = Some(274_997_288);
    d.outputs[1].value_sats = Some(274_997_288);
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(txid(3).to_display_hex());
    vm.lock().expect("vm lock").apply_tx_detail(Some(d));

    let ids = |id: &str| -> Vec<ElementHandle> {
        ElementHandle::find_by_element_id(app.as_ref(), &format!("TxDetailScreen::{id}")).collect()
    };
    for (row_id, icon_id, value_id, n) in [
        ("input-row", "copy-in-b", "val-t", 1),
        ("output-row", "copy-out-b", "out-val-t", 2),
    ] {
        let (rows, icons, values) = (ids(row_id), ids(icon_id), ids(value_id));
        assert_eq!(rows.len(), n, "{row_id} count");
        assert_eq!(icons.len(), n, "one {icon_id} per row");
        assert_eq!(values.len(), n, "one {value_id} per row");
        for ((row, icon), value) in rows.iter().zip(&icons).zip(&values) {
            let (rp, rs) = (row.absolute_position(), row.size());
            let (ip, is) = (icon.absolute_position(), icon.size());
            let (vp, vs) = (value.absolute_position(), value.size());
            assert!(
                ip.x >= rp.x && ip.y >= rp.y - 0.5 && ip.y + is.height <= rp.y + rs.height + 0.5,
                "{icon_id} at ({:.1},{:.1}) {:.1}x{:.1} sits inside its row ({:.1},{:.1}) {:.1}x{:.1}",
                ip.x,
                ip.y,
                is.width,
                is.height,
                rp.x,
                rp.y,
                rs.width,
                rs.height
            );
            assert!(
                ip.x + is.width <= vp.x,
                "{icon_id} (right {:.1}) stays left of the value (left {:.1})",
                ip.x + is.width,
                vp.x
            );
            assert!(
                vp.x + vs.width <= rp.x + rs.width,
                "{value_id} (right {:.1}) stays inside the row (right {:.1})",
                vp.x + vs.width,
                rp.x + rs.width
            );
        }
    }
}

// ── P6-X76b: the detail's future badge + confirmation lines ────────────────

/// The shown tx's future lock (txid 1 — the fixture's tx): confirmed at
/// height 100 with a 10-block maturity — locked at tip 102 (seven blocks
/// left — the spend lands in the next block, review C3 — the SAME count the
/// Futures page's countdown shows), mature at 110.
fn future_lock_for_shown_tx(spendable: bool) -> FutureLock {
    FutureLock {
        txid: txid(1),
        amount_sats: 50_000_000,
        maturity: Some(10),
        lock_time: None,
        confirmed_height: Some(100),
        confirmed_time: Some(1_700_000_000),
        spendable,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

#[test]
fn detail_shows_the_futures_badge_and_confirmation_lines() {
    let (app, vm) = app_on_tx_detail();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));

    // No future lock yet: the badge line hides; the confirmation line shows
    // (height 100 at tip 102 → three confirmations; one line, joined by the
    // VM — review C2).
    let g = tx_detail(&app);
    assert_eq!(
        g.get_block_info().as_str(),
        "Confirmations: 3 · Block height: 100"
    );
    assert_eq!(g.get_future_label().as_str(), "");
    assert!(!g.get_future_locked());

    // The lock lands through the badge read (the Futures page's read):
    // closed padlock, the time left, the short form.
    vm.lock()
        .expect("vm lock")
        .apply_future_badges(vec![future_lock_for_shown_tx(false)]);
    let g = tx_detail(&app);
    assert_eq!(g.get_future_label().as_str(), "Future locked");
    assert!(g.get_future_locked(), "the closed padlock");
    assert_eq!(
        g.get_future_text().as_str(),
        "unlocks in ~7 blocks (~14 min)"
    );
    // P6-X111: the padlock stands before its words, not on top of them.
    let part = |id: &str| {
        let e = ElementHandle::find_by_element_id(app.as_ref(), id)
            .next()
            .unwrap_or_else(|| panic!("{id} renders"));
        (e.absolute_position(), e.size())
    };
    let (bp, _) = part("TxDetailScreen::future-badge");
    let (ip, is) = part("FutureBadge::lock");
    let (wp, ws) = part("FutureBadge::shortText");
    assert!(ip.x >= bp.x && ws.width > 0.0);
    assert!(
        ip.x + is.width + 5.5 <= wp.x,
        "the icon ({ip:?} {is:?}) ends 6 px before the words ({wp:?})"
    );

    // Core's flag flips: the padlock opens, and a mature INCOMING coin
    // reads "Spendable" (the rows' established word).
    vm.lock()
        .expect("vm lock")
        .apply_future_badges(vec![future_lock_for_shown_tx(true)]);
    let g = tx_detail(&app);
    assert_eq!(g.get_future_label().as_str(), "Future unlocked");
    assert!(!g.get_future_locked());
    assert_eq!(g.get_future_text().as_str(), "Spendable");

    // A tx that is no future shows no badge at all.
    vm.lock().expect("vm lock").apply_future_badges(Vec::new());
    let g = tx_detail(&app);
    assert_eq!(g.get_future_label().as_str(), "");
    assert!(!g.get_future_locked());
    assert_eq!(g.get_future_text().as_str(), "");

    // An unmined tx: no confirmation count, no height (the line hides).
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Unconfirmed, None)));
    let g = tx_detail(&app);
    assert_eq!(g.get_block_info().as_str(), "");
}

/// Review P6-X76b r1 (C2): the info lines at 480x360 with a tip set — a
/// year-old tx (262,800 confirmations) and the LONGEST time string (a
/// fixed-offset zone reads "UTC+5:30" instead of a three-letter name). The
/// time is on its own line and the confirmations/height line under it; both
/// texts stay inside the column (the review measured the old one-line
/// version at 452.8–471.8 px against the 448 px column — the height cut off
/// for ordinary transactions). 1024x700 holds too.
#[test]
fn the_detail_info_lines_fit_the_column_at_480_and_1024() {
    let (app, vm) = app_on_tx_detail();

    // The longest time string: 12-hour + a fixed-offset zone whose label is
    // "UTC+5:30" (longer than any tzdb abbreviation at this offset).
    rl_gui::vm::format::set_time_settings(
        false,
        Some(rl_gui::vm::format::TimeZone::fixed(
            jiff::tz::Offset::from_seconds(19_800).expect("in range"),
        )),
    );

    // A year-old tx: confirmed at height 100, the tip 262,899 →
    // 262,800 confirmations (tip − height + 1).
    vm.lock()
        .expect("vm lock")
        .handle_flush(&tip_flush(262_899));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Confirmed, Some(100))));
    let g = tx_detail(&app);
    assert_eq!(
        g.get_block_info().as_str(),
        "Confirmations: 262,800 · Block height: 100"
    );
    let time_text = g.get_time();
    assert!(
        time_text.contains("UTC+5:30"),
        "the time string carries the zone label ({time_text})"
    );

    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
    for (w, h) in [(1024.0_f32, 700.0), (480.0_f32, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for _ in 0..8 {
            slint::platform::update_timers_and_animations();
        }
        let at = format!("Detail at {w}x{h}");
        let col = ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::page-col")
            .next()
            .unwrap_or_else(|| panic!("{at}: the content column renders"));
        let (cx, _cy, cw, _ch) = rect(&col);
        for id in ["TxDetailScreen::time-t", "TxDetailScreen::block-info-t"] {
            let el = ElementHandle::find_by_element_id(app.as_ref(), id)
                .next()
                .unwrap_or_else(|| panic!("{at}: {id} renders"));
            let (x, _y, ew, _eh) = rect(&el);
            assert!(
                x >= cx - 0.5 && x + ew <= cx + cw + 0.5,
                "{at}: {id} spans {x:.1}..{:.1}, past the column ({:.1}..{:.1})",
                x + ew,
                cx,
                cx + cw
            );
        }
    }

    // Back to the detected zone (the binary runs serially, but other tests
    // start from the reset the VM's start makes).
    rl_gui::vm::format::reset_time_settings();
}
