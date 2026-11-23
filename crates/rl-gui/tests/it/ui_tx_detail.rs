//! Tx detail screen UI test (P5-B1-3, PLAN §7.2): the confirmed / instant /
//! final examples render their badge; a tx at height 100 under tip 102 shows
//! "3 of 6" toward Final; an unknown txid shows "not found"; the explorer
//! link is hidden while gui.toml `explorer_links` is off and appears when on
//! (mainnet); tapping an activity row opens the detail (the route flips to
//! `Screen::TxDetail`).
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
use rl_core::api::{ScriptView, TxDetail, TxStatus, TxSummary};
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

/// A detail whose summary carries `status` at `height` (tip-102 test rows).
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
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: Some(100_000_000),
            is_ours: true,
            asset: None,
        }],
        outputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: Some(50_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: Some(10_000),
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
    assert!(
        !g.get_miner_fee().as_str().is_empty(),
        "the fee line renders"
    );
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

// ── 4. the explorer link follows gui.toml `explorer_links` ─────────────────

#[test]
fn explorer_link_follows_the_setting() {
    let (app, vm) = app_on_tx_detail();
    let vm = vm.clone();

    // The setting defaults off: the link stays hidden.
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(TxStatus::Final, Some(100))));
    assert!(
        tx_detail(&app).get_explorer_url().as_str().is_empty(),
        "the link is hidden while the setting is off"
    );

    // On, mainnet: the link appears (the public mainnet explorer).
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(Chain::Mainnet, true);
    let url = tx_detail(&app).get_explorer_url();
    assert!(
        url.as_str()
            .starts_with("https://explorer.raptoreum.com/tx/"),
        "the mainnet explorer link, got: {}",
        url.as_str()
    );

    // On, but regtest has no public explorer: the link stays hidden.
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(Chain::Regtest, true);
    assert!(
        tx_detail(&app).get_explorer_url().as_str().is_empty(),
        "regtest has no public explorer"
    );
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

// ── P5-FX-018: the label lands on the right address (Michael's D6) ─────────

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
    let label = ElementHandle::find_by_accessible_label(app.as_ref(), "Transaction label")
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
    scroll_detail_to(&app, "Transaction label", 360.0);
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
    let row = ElementHandle::find_by_accessible_label(app.as_ref(), "Transaction id")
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

/// Michael's receive shape (FINDINGS M9/M12): a foreign P2PKH input (rl-core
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
    // An incoming payment's fee was the sender's (FINDINGS M12).
    assert_eq!(g.get_miner_fee().as_str(), "Paid by the sender");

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
/// (the widest row: Michael's receive had such values).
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
