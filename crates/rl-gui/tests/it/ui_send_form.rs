//! Send form UI tests (P5-A3-1, PLAN §7): headless, driven through the real
//! app window (`rl_gui::App`) with the router at route 9 — the send screen —
//! and the real view model (`SendVm`) wired onto the `SendForm` global by
//! the same `wire` production uses (src/vm/send.rs). The VM owns
//! validation (address parsing per network, RTM/fiat rules, Max, fee
//! presets, the Next gate); the screen renders what the VM pushes and
//! reports raw text back through the global's callbacks.
//!
//! Input is headless but real (P6-V02, Fable 010): typing goes through key
//! events into the focused box (`support::input::type_into`), a URI
//! arrives by Ctrl+V (`paste_into`), and clicks go through
//! `support::input::click`, which fails on a hidden or disabled control
//! (`click_disabled` is the user's click on a control that must be off);
//! presentation is asserted through
//! `accessible_enabled`/`accessible_checked`, element presence (the custom
//! fee field exists only while custom is selected) and the Text mirrors'
//! accessible labels (rate line, fiat result, balance line).
//!
//! One `init_no_event_loop()` per test (the platform is thread-local, so
//! the suite is parallel-safe). The window is given room for the whole
//! form — the testing backend reports below-the-fold elements as clipped
//! (P5-A2-3) — mirroring the onboarding UI tests' 1024x900 + flush loop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::support::input::{click, click_disabled, paste_into, type_into};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetSendRequest, CoreError, Draft, DraftId, FiatPrice, ScriptView, SecretString, SendAmount,
    SendRequest,
};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::vm::{
    self,
    send::{self, FeePreset, ReviewDoor, ReviewVm, SendVm},
};
use rl_gui::{App, SendForm};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A valid regtest address (key hash 0x09×20, prefix 140 — verified by
/// `Address::parse` in vm/send.rs's unit tests).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
/// A valid mainnet address (key hash 0x07×20, prefix 60) — the wrong
/// network for a regtest wallet.
const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";
/// A second valid regtest address (key hash 0x07×20, prefix 140 — the
/// other regtest fixture of vm/send.rs's unit tests).
const OTHER_ADDR: &str = "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns";

/// One layout pass (the onboarding UI tests' flush).
fn flush() {
    slint::platform::update_timers_and_animations();
}

/// The app on the send screen (route 9), wired to a fresh VM on `chain`.
fn setup(chain: Chain) -> (Rc<App>, Arc<Mutex<SendVm>>) {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    // The form is ~650 logical px tall — give the window room so every
    // element stays above the fold (default test window: 480x693).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let vm = Arc::new(Mutex::new(SendVm::new(chain)));
    send::wire(&app, &vm);
    (app, vm)
}

/// `sync` against the app (the deref the concrete `&App` parameter needs).
fn push(app: &Rc<App>, vm: &Arc<Mutex<SendVm>>) {
    let mut guard = vm.lock().unwrap();
    send::sync(app, &mut guard);
}

fn find(app: &App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

/// P6-V10: at the minimum window (480x360) the permanent top strip (finding
/// 016) leaves the form taller than its viewport, so a lower control sits
/// below the fold. The page SCROLLS there — nothing is hidden or clipped:
/// the kit bar shows, and a pointer scroll on the form's Flickable (small
/// steps; a negative delta scrolls down in 1.18) brings `label` fully inside
/// the viewport and the window. Returns the element, in view.
fn scroll_form_to(app: &App, label: &str, window_h: f32) -> ElementHandle {
    let flick = ElementHandle::find_by_element_id(app, "SendScreen::flick")
        .next()
        .expect("the send form's Flickable");
    assert!(
        ElementHandle::find_by_element_id(app, "SendScreen::scroll-bar")
            .next()
            .is_some(),
        "the bar shows (the form scrolls at this size)"
    );
    let (fp, fs) = (flick.absolute_position(), flick.size());
    for _ in 0..80 {
        if let Some(e) = ElementHandle::find_by_accessible_label(app, label).next() {
            let (p, s) = (e.absolute_position(), e.size());
            if s.height > 0.0
                && p.y >= fp.y - 0.5
                && p.y + s.height <= fp.y + fs.height + 0.5
                && p.y + s.height <= window_h + 0.5
            {
                return e;
            }
        }
        flick.scroll(0.0, -24.0);
        flush();
    }
    panic!("{label:?} never scrolled fully into the form's viewport");
}

/// Absent: an element no longer findable (the testing backend only yields
/// visible elements — the custom fee field's `visible` binding).
fn absent(app: &App, label: &str) {
    assert!(
        ElementHandle::find_by_accessible_label(app, label)
            .next()
            .is_none(),
        "element with accessible label {label:?} should not be reachable"
    );
}

/// The VM's spendable balance arrives out of band (P5-A3-2 wires the
/// `Core` call); push it through the same `sync` the production path uses.
fn set_spendable(app: &Rc<App>, vm: &Arc<Mutex<SendVm>>, sats: u64) {
    vm.lock().unwrap().set_spendable(sats);
    push(app, vm);
}

/// Fill the form the VM accepts: a valid address + a 1 RTM amount (the VM
/// is reached through the wired callbacks).
fn fill_valid(app: &App) {
    type_into(app, &find(app, "Address"), REGTEST_ADDR);
    type_into(app, &find(app, "Amount (RTM)"), "1");
}

/// A bad address: the error line shows and Next blocks; the
/// right-network address clears it again and the typed text survives.
#[test]
fn bad_address_shows_the_error_and_blocks_next() {
    let (app, vm) = setup(Chain::Regtest);

    let addr = find(&app, "Address");
    type_into(app.as_ref(), &addr, "not-an-address");
    assert!(!app.global::<SendForm>().get_address_error().is_empty());
    assert!(!find(&app, "Next").accessible_enabled().unwrap_or(false));
    assert!(!vm.lock().unwrap().can_next());

    // The right-network address clears it again — the error line does the
    // talking, the field keeps what the user typed.
    type_into(app.as_ref(), &addr, REGTEST_ADDR);
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_error().as_str(), "");
    assert_eq!(g.get_address_value().as_str(), REGTEST_ADDR);
}

/// Mainnet address on a regtest wallet: the parser rejects the prefix
/// (decision 1 — validity comes from the same parser rl-cli uses).
#[test]
fn wrong_network_address_is_invalid() {
    let (app, vm) = setup(Chain::Regtest);

    let addr = find(&app, "Address");
    type_into(app.as_ref(), &addr, MAINNET_ADDR);
    assert!(!app.global::<SendForm>().get_address_error().is_empty());
    assert!(!find(&app, "Next").accessible_enabled().unwrap_or(false));

    type_into(app.as_ref(), &addr, REGTEST_ADDR);
    assert_eq!(app.global::<SendForm>().get_address_error().as_str(), "");
    assert!(
        !vm.lock().unwrap().can_next(),
        "a valid address alone is not a complete form"
    );
}

/// Too much: the amount exceeds the spendable balance → error + Next off;
/// back inside the balance → valid again.
#[test]
fn too_much_amount_shows_the_error_and_blocks_next() {
    let (app, vm) = setup(Chain::Regtest);

    // No balance yet: the line says so.
    assert!(find(&app, "no balance yet").is_valid());
    set_spendable(&app, &vm, 100_000_000); // 1 RTM
    assert_eq!(app.global::<SendForm>().get_spendable_text().as_str(), "1");
    assert!(find(&app, "available 1 RTM").is_valid(), "the balance line");

    fill_valid(&app);
    assert!(
        find(&app, "Next").accessible_enabled().unwrap_or(false),
        "1 RTM ≤ 1 RTM balance → Next on"
    );

    let amt = find(&app, "Amount (RTM)");
    type_into(app.as_ref(), &amt, "2");
    let g = app.global::<SendForm>();
    // P6-M4a (FINDINGS M4): the full sentence — it wraps under the box in
    // the window instead of clipping at the edge.
    assert_eq!(
        g.get_amount_error().as_str(),
        "Not enough funds: the send needs 2 RTM but only 1 RTM is spendable"
    );
    assert!(!find(&app, "Next").accessible_enabled().unwrap_or(false));

    // Back inside the balance: valid again.
    type_into(app.as_ref(), &amt, "1");
    assert_eq!(app.global::<SendForm>().get_amount_error().as_str(), "");
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
}

/// Max: the amount field goes idle, the over-balance error clears, and the
/// request is `SendAmount::Max` (Core sizes it — the GUI does no coin math,
/// decision 2).
#[test]
fn max_disables_the_field_and_sends_sendamount_max() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 100_000_000);

    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "2"); // over the balance
    assert!(!find(&app, "Next").accessible_enabled().unwrap_or(false));

    // P6-M4a (FINDINGS M4): a real kit switch ("Send all"), not grey text.
    click(app.as_ref(), &find(&app, "Send all"));
    let g = app.global::<SendForm>();
    assert!(g.get_max());
    assert!(
        !find(&app, "Amount (RTM)")
            .accessible_enabled()
            .unwrap_or(false),
        "the field goes idle"
    );
    assert_eq!(g.get_amount_error().as_str(), "", "the error clears");
    assert!(
        find(&app, "Next").accessible_enabled().unwrap_or(false),
        "Max counts as a valid amount"
    );
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Max
    );
}

/// Send all (FINDINGS M11): while on, the read-only box shows what the
/// recipient gets AFTER the fee (from a preview draft — nothing is
/// broadcast), and the fee + total line sits under the box (the total
/// IS the spendable balance). Headless: the preview lands through the
/// VM (production fires it through the door on each relevant edit).
#[test]
fn send_all_shows_the_after_fee_amount_and_lines() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);

    click(app.as_ref(), &find(&app, "Send all"));
    let g = app.global::<SendForm>();
    assert!(g.get_max());
    assert!(
        !find(&app, "Amount (RTM)")
            .accessible_enabled()
            .unwrap_or(false),
        "the box is read-only while Send all is on"
    );
    // Pending: the preview hasn't landed — the box is idle ("…" placeholder).
    assert_eq!(g.get_amount_value().as_str(), "");

    // The preview draft lands (a draft — nothing is broadcast).
    vm.lock().unwrap().begin_sweep_preview();
    vm.lock().unwrap().apply_sweep_preview(3_840, 499_996_160);
    push(&app, &vm);
    assert_eq!(
        app.global::<SendForm>().get_amount_value().as_str(),
        "4.9999616",
        "the after-fee amount shows in the read-only box"
    );
    // P6-V05 (Fable 002): the Fee and Total rows under the box (total =
    // the spendable balance).
    assert!(find(&app, "Fee 0.0000384 RTM").is_valid(), "the Fee row");
    assert!(find(&app, "Total 5 RTM").is_valid(), "the Total row");
    // The request still sweeps — Core sizes it.
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Max
    );
}

/// The funds error (FINDINGS M4): at the minimum window the message WRAPS
/// inside the window (window width − 2 * s4), and when a sweep would still
/// pay above dust it offers "Send all instead" — a click turns Send all
/// on (the error clears, the box takes the after-fee amount).
#[test]
fn funds_error_wraps_in_the_window_and_offers_send_all() {
    let (app, vm) = setup(Chain::Regtest);
    // The minimum window (Theme.min-width/-height — a supported size).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    for _ in 0..10 {
        flush();
    }
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    // 5.00000384 RTM > the 5 RTM balance (the FINDINGS M4 repro shape).
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "5.00000384");

    // The full message renders — wrapped, inside the window.
    let err = find(
        &app,
        "Not enough funds: the send needs 5.00000384 RTM but only 5 RTM is spendable",
    );
    let p = err.absolute_position();
    let s = err.size();
    assert!(p.x >= 16.0, "left margin (2*s4 cap) — was {p:?}");
    assert!(
        p.x + s.width <= 480.0 - 16.0,
        "right edge inside the window — was {p:?} {s:?}"
    );
    assert!(s.width <= 448.0, "at most the window width minus 2*s4");
    // 85 characters at t-caption is far longer than one 448 px line:
    // it wrapped (multi-line height, not a single clipped line).
    assert!(
        s.height >= 26.0,
        "wrapped to more than one line — was {s:?}"
    );
    assert!(
        p.y >= 0.0 && p.y + s.height <= 360.0,
        "the error sits inside the window — was {p:?} {s:?}"
    );

    // The preview lands (production fires the draft on the edit): the
    // over-balance error now offers Send all (the sweep pays above dust).
    vm.lock().unwrap().begin_sweep_preview();
    vm.lock().unwrap().apply_sweep_preview(3_840, 499_996_160);
    push(&app, &vm);
    assert!(
        app.global::<SendForm>().get_offer_send_all(),
        "the offer is on"
    );
    // P6-V10: under the permanent top strip the offer sits below the fold
    // at 480x360 — the form scrolls to it (asserted), then the click lands
    // on the control in view.
    let offer = scroll_form_to(&app, "Send all instead", 360.0);
    assert!(offer.is_valid());

    // A click on the offer turns Send all on: the error clears, the box
    // goes read-only with the after-fee amount, and the offer is gone.
    click(app.as_ref(), &offer);
    let g = app.global::<SendForm>();
    assert!(g.get_max(), "Send all is on");
    assert_eq!(g.get_amount_error().as_str(), "", "the error clears");
    assert!(!g.get_offer_send_all(), "the offer is moot");
    assert_eq!(
        g.get_amount_value().as_str(),
        "4.9999616",
        "the after-fee amount"
    );
    absent(&app, "Send all instead");
}

/// An amount within the balance shows no error and no offer (the
/// "Send all instead" line is specific to the funds error).
#[test]
fn amount_within_balance_shows_no_error_or_offer() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    fill_valid(&app); // 1 RTM ≤ balance

    let g = app.global::<SendForm>();
    assert_eq!(g.get_amount_error().as_str(), "");
    assert!(!g.get_offer_send_all());
    absent(&app, "Send all instead");
}

/// Each preset's exact rate lands in the request (decision 3; P6-V06,
/// finding 004): Minimum `None` (the wallet default, 1 sat/vB), Priority 2;
/// custom is Core's 1..=1000.
#[test]
fn each_preset_carries_its_exact_rate() {
    let (app, vm) = setup(Chain::Regtest);
    fill_valid(&app);

    let cases: [(&str, FeePreset, Option<u32>, &str, i32); 2] = [
        (
            "Priority",
            FeePreset::Priority,
            Some(2),
            "Priority · 2 sat/vB",
            1,
        ),
        // P6-UI2a: the caption names the rate; Minimum tags the wallet
        // default (P6-V06).
        (
            "Minimum",
            FeePreset::Minimum,
            None,
            "Minimum · 1 sat/vB (wallet default)",
            0,
        ),
    ];
    for (label, preset, rate, text, index) in cases {
        // Click the chip (P5-FX-029): selected is a look, never disabled, so
        // every chip is enabled and the test backend delivers the click —
        // the old rows disabled the unselected chips and a disabled button
        // takes no click, which is why these tests used to call
        // invoke_preset_changed directly. The chip's `clicked` reaches the
        // VM through SendForm.preset-changed(index).
        click(app.as_ref(), &find(&app, label));
        assert!(
            find(&app, label).accessible_checked().unwrap_or(false),
            "selected chip {label} is checked (the accent look)"
        );
        let g = app.global::<SendForm>();
        assert_eq!(g.get_preset_index(), index);
        // The rate line is the Text's accessible label.
        assert!(find(&app, text).is_valid(), "rate line {text:?}");
        let v = vm.lock().unwrap();
        assert_eq!(v.preset(), preset);
        assert_eq!(v.request_fee_rate(), rate);
    }
    // The flip (Claude-approved): an UNSELECTED chip is accessible_enabled
    // and stays pressable — selection is a look, never disabled. Before
    // P5-FX-029 this asserted the opposite and pinned the bug.
    assert!(
        find(&app, "Priority").accessible_enabled().unwrap_or(false),
        "unselected Priority stays pressable (selection is a look)"
    );
    assert!(
        !find(&app, "Priority").accessible_checked().unwrap_or(true),
        "unselected Priority is not the checked chip"
    );

    // Custom: clicking the chip makes the field appear; a valid rate goes
    // into the request, an out-of-range one does not. P5-FX-009: KitField
    // reports EVERY edit, so the headless set-value (the typing stand-in)
    // reaches the VM on its own — no manual callback fire.
    absent(&app, "Custom fee (sat/vB)");
    click(app.as_ref(), &find(&app, "Custom"));
    assert_eq!(app.global::<SendForm>().get_preset_index(), 2);
    let custom = find(&app, "Custom fee (sat/vB)");
    type_into(app.as_ref(), &custom, "7");
    // Scoped guards: the `type_into` below fires the wired
    // callbacks on this thread, which lock the VM (non-reentrant).
    {
        let v = vm.lock().unwrap();
        assert_eq!(v.custom_error(), "");
        assert_eq!(v.request_fee_rate(), Some(7));
    }
    assert!(
        find(&app, "Custom · 7 sat/vB").is_valid(),
        "the custom rate line names its rate (P6-UI2a)"
    );

    type_into(app.as_ref(), &custom, "1001");
    {
        let v = vm.lock().unwrap();
        assert_eq!(v.custom_error(), "Fee must be 1–1000 sat/vB");
        assert_eq!(v.request_fee_rate(), None, "invalid custom = no custom fee");
    }
}

/// P6-V06 (finding 004, the owner, 11-22): the chip row is exactly Minimum
/// (the default), Priority and Custom — Economy and Normal are gone.
/// Minimum is selected on a fresh form and sends `None` (the wallet
/// default, 1 sat/vB); Priority sends exactly 2 sat/vB; Custom is index 2.
/// Driven through the real chips.
#[test]
fn the_fee_chips_are_minimum_priority_custom() {
    let (app, vm) = setup(Chain::Regtest);
    fill_valid(&app);
    push(&app, &vm);

    absent(&app, "Economy");
    absent(&app, "Normal");
    // The fresh form: Minimum is the checked chip, its line names 1 sat/vB.
    assert!(find(&app, "Minimum").accessible_checked().unwrap_or(false));
    assert!(!find(&app, "Priority").accessible_checked().unwrap_or(true));
    assert!(!find(&app, "Custom").accessible_checked().unwrap_or(true));
    assert_eq!(app.global::<SendForm>().get_preset_index(), 0);
    assert!(find(&app, "Minimum · 1 sat/vB (wallet default)").is_valid());
    assert_eq!(vm.lock().unwrap().request_fee_rate(), None);

    let cases: [(&str, Option<u32>, &str, i32); 2] = [
        ("Priority", Some(2), "Priority · 2 sat/vB", 1),
        ("Minimum", None, "Minimum · 1 sat/vB (wallet default)", 0),
    ];
    for (label, rate, text, index) in cases {
        click(app.as_ref(), &find(&app, label));
        assert!(find(&app, label).accessible_checked().unwrap_or(false));
        assert_eq!(app.global::<SendForm>().get_preset_index(), index);
        assert!(find(&app, text).is_valid(), "rate line {text:?}");
        assert_eq!(vm.lock().unwrap().request_fee_rate(), rate, "{label}");
    }

    // Custom is the third chip (index 2); its field appears.
    absent(&app, "Custom fee (sat/vB)");
    click(app.as_ref(), &find(&app, "Custom"));
    assert_eq!(app.global::<SendForm>().get_preset_index(), 2);
    type_into(app.as_ref(), &find(&app, "Custom fee (sat/vB)"), "7");
    assert_eq!(vm.lock().unwrap().request_fee_rate(), Some(7));
}

/// Fiat: the toggle is disabled without a price (and a refused toggle
/// snaps back); with one, the RTM result shows under the field and the
/// request carries the half-up sats (decision 2) — including at a price
/// with many decimals.
#[test]
fn fiat_needs_a_price_and_shows_the_rtm_result() {
    let (app, vm) = setup(Chain::Regtest);
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);

    assert!(
        !find(&app, "Fiat").accessible_enabled().unwrap_or(false),
        "no price yet"
    );
    click_disabled(app.as_ref(), &find(&app, "Fiat"));
    // A disabled toggle ignores the click — and even if it did fire, the
    // VM refuses without a price and the sync snaps the toggle back.
    assert!(!app.global::<SendForm>().get_fiat_mode());
    assert!(!find(&app, "Fiat").accessible_checked().unwrap_or(false));

    vm.lock().unwrap().apply_price(Some(FiatPrice {
        price: 0.25,
        currency: "usd".into(),
    }));
    push(&app, &vm);
    assert!(find(&app, "Fiat").accessible_enabled().unwrap_or(false));

    click(app.as_ref(), &find(&app, "Fiat"));
    assert!(app.global::<SendForm>().get_fiat_mode());
    // The field relabels to fiat; the RTM result shows under it.
    let amt = find(&app, "Amount (fiat)");
    type_into(app.as_ref(), &amt, "1");
    let g = app.global::<SendForm>();
    assert_eq!(g.get_amount_error().as_str(), "");
    assert!(
        find(&app, "400,000,000 sats · 4 RTM").is_valid(),
        "fiat result line"
    );
    let req = vm.lock().unwrap().build_request().expect("request");
    assert_eq!(req.amount, SendAmount::Sats(400_000_000));

    // A price with many decimals: sats = round_half_up(1.0 / 0.12345678 ×
    // 10^8) = 810_000_066 (f64 division — the float step is one division).
    vm.lock().unwrap().apply_price(Some(FiatPrice {
        price: 0.12345678,
        currency: "usd".into(),
    }));
    push(&app, &vm);
    type_into(app.as_ref(), &amt, "1");
    assert!(
        find(&app, "810,000,066 sats · 8.10000066 RTM").is_valid(),
        "fiat result line at the many-decimal price"
    );
    let req = vm.lock().unwrap().build_request().expect("request");
    assert_eq!(req.amount, SendAmount::Sats(810_000_066));
}

/// A pasted `raptoreum:` URI fills address, amount and label (decision 1)
/// and the form becomes complete (Next on).
#[test]
fn uri_paste_fills_address_amount_and_label() {
    let (app, vm) = setup(Chain::Regtest);

    let uri = format!("raptoreum:{REGTEST_ADDR}?amount=1.5&label=rent&message=ignored");
    paste_into(
        app.as_ref(),
        &find(&app, "Label"),
        &find(&app, "Address"),
        &uri,
    );

    // The sync pushed the PARSED values into the fields (the field held
    // the pasted URI); the unknown `message` param is ignored.
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), REGTEST_ADDR);
    assert_eq!(g.get_amount_value().as_str(), "1.5");
    assert_eq!(g.get_label_value().as_str(), "rent");
    assert_eq!(g.get_address_error().as_str(), "");
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
    let v = vm.lock().unwrap();
    assert_eq!(v.address(), REGTEST_ADDR);
    assert_eq!(v.amount(), "1.5");
    assert_eq!(v.label(), "rent");
}

/// Happy path: a blocked Next ignores the click (the double-send guard);
/// a complete form's Next builds the request and starts a draft (Next
/// stays disabled while in flight).
#[test]
fn next_fires_only_when_enabled() {
    let (app, vm) = setup(Chain::Regtest);

    click_disabled(app.as_ref(), &find(&app, "Next"));
    assert!(
        !vm.lock().unwrap().draft_in_flight(),
        "a disabled Next ignores the click"
    );

    fill_valid(&app);
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
    // The request P5-A3-2's sheet will confirm.
    let req = vm.lock().unwrap().build_request().expect("request");
    assert_eq!(
        req.to,
        Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr")
    );
    assert_eq!(req.amount, SendAmount::Sats(100_000_000));
    assert_eq!(
        req.fee_rate_sats_per_vb, None,
        "Minimum preset → wallet default"
    );

    click(app.as_ref(), &find(&app, "Next"));
    // Each `vm.lock()` guard is scoped to its own statement: a later click
    // fires the wired callback on THIS thread, which locks the VM (non-
    // reentrant) — a still-live guard would deadlock the test on itself.
    assert!(vm.lock().unwrap().draft_in_flight(), "the draft started");
    assert!(
        !find(&app, "Next").accessible_enabled().unwrap_or(false),
        "in flight → Next off (double-send guard)"
    );
    click_disabled(app.as_ref(), &find(&app, "Next"));
    assert!(
        vm.lock().unwrap().draft_in_flight(),
        "the second click adds no second draft"
    );
}

/// P6-X153 (the owner, 12-01: "so they don't get confused"): while the
/// wallet's first scan runs Next is greyed and its hover says why, at the
/// minimum window too; a click or Return drafts nothing. With the scan
/// through, the same form sends.
#[test]
fn next_says_why_it_is_off_while_the_first_scan_runs() {
    let say = "The wallet is still syncing. You can send once it is synced.";
    let (app, vm) = setup(Chain::Regtest);
    let with_role = |role: AccessibleRole| {
        ElementHandle::find_by_accessible_label(app.as_ref(), say)
            .find(|e| e.accessible_role() == Some(role))
    };
    let point = |x: f32, y: f32| {
        let position = slint::LogicalPosition::new(x, y);
        app.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        for _ in 0..4 {
            mock_elapsed_time(Duration::from_millis(200));
        }
    };
    fill_valid(&app);
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
    assert!(with_role(AccessibleRole::ContentInfo).is_none());

    vm.lock().unwrap().set_first_scan(true);
    push(&app, &vm);
    flush();
    assert!(!find(&app, "Next").accessible_enabled().unwrap_or(true));
    assert!(
        with_role(AccessibleRole::ContentInfo).is_some(),
        "the Tab stop carries the sentence"
    );
    for (w, h) in [(1024.0f32, 900.0f32), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for _ in 0..10 {
            flush();
        }
        let next = if h < 400.0 {
            scroll_form_to(&app, "Next", h)
        } else {
            find(&app, "Next")
        };
        point(2.0, 2.0);
        assert!(
            with_role(AccessibleRole::Text).is_none(),
            "no hover: no box"
        );
        let (at, size) = (next.absolute_position(), next.size());
        point(at.x + size.width / 2.0, at.y + size.height / 2.0);
        let tip = with_role(AccessibleRole::Text).expect("the hover says why");
        let (tp, ts) = (tip.absolute_position(), tip.size());
        assert!(
            tp.x >= 0.0 && tp.x + ts.width <= w + 0.5 && tp.y >= 0.0 && tp.y + ts.height <= h + 0.5,
            "{w}x{h}: the box stays in the window: {tp:?} {ts:?}"
        );
        click_disabled(app.as_ref(), &next);
        assert!(!vm.lock().unwrap().draft_in_flight(), "no draft");
    }
    assert!(
        vm.lock().unwrap().build_request().is_none(),
        "nor by Return"
    );

    vm.lock().unwrap().set_first_scan(false);
    push(&app, &vm);
    flush();
    assert!(with_role(AccessibleRole::ContentInfo).is_none());
    assert!(with_role(AccessibleRole::Text).is_none(), "the box is gone");
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
    assert!(vm.lock().unwrap().build_request().is_some());
}

/// Fake `Core` door for the production-wiring test: records the draft
/// requests and the payee labels (P5-FX-009). `on_done` is never run
/// headless (the result is applied through the same public
/// `apply_plain_draft` the UI thread runs); the confirm path is covered by
/// tests/ui_send_review.rs (closed lane: no password state in this file).
#[derive(Default)]
struct FakeDoor {
    draft_reqs: Mutex<Vec<SendRequest>>,
    asset_reqs: Mutex<Vec<AssetSendRequest>>,
    labels: Mutex<Vec<(Address, String)>>,
    // P6-M10: the address-book loads the Send screen asked for.
    book_loads: Mutex<usize>,
}

impl FakeDoor {
    fn requests(&self) -> Vec<SendRequest> {
        self.draft_reqs.lock().unwrap().clone()
    }

    fn labels(&self) -> Vec<(Address, String)> {
        self.labels.lock().unwrap().clone()
    }
}

impl ReviewDoor for FakeDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.draft_reqs.lock().unwrap().push(req);
    }

    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.asset_reqs.lock().unwrap().push(_req);
    }

    fn confirm(
        &self,
        _id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
    }

    fn set_label(&self, address: Address, label: String) {
        self.labels.lock().unwrap().push((address, label));
    }

    // P6-M10: counted; `on_done` is never run headless — the test applies
    // the rows through the same public `apply_book_result` the event-loop
    // closure runs.
    fn address_book(&self, _on_done: send::BookDone) {
        *self.book_loads.lock().unwrap() += 1;
    }
}

/// A draft the fake Core hands back: one output to the form's address,
/// fee deducted (the same shape ui_send_review.rs feeds its sheet).
fn fake_plain_draft() -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
            address: Some(address),
            value_sats: Some(100_000_000 - 20_000), // the fee goes to the miner
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        // P5-FX-008: the single payment output is not change.
        change_index: None,
        asset_change_index: None,
    }
}

/// The minimum window (480x360 — Theme.min, a SUPPORTED size): the form
/// overflows, so the screen scrolls (P5-A3-R F1 — before the Flickable,
/// "Next" at y 588-620 was out of reach and the send flow dead-ended).
/// Scroll the Flickable and "Next" ends up inside the window, found by
/// its label.
#[test]
fn form_scrolls_at_the_minimum_window() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }

    // Below the fold before scrolling: the testing backend reports
    // clipped elements as absent (P5-A2-3).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Next")
            .next()
            .is_none(),
        "Next sits below the fold before scrolling"
    );

    // Scroll down through the Flickable until Next is inside the window.
    // Slint's wheel convention: a NEGATIVE delta_y scrolls toward the end
    // of the content (positive scrolls up — the no-op direction from the
    // top). Each wheel event drives a WHEEL_SCROLL_DURATION (180 ms)
    // physics animation on the wall clock (the test backend's clock is
    // real time), so each round gives it room to run before checking.
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "SendScreen::flick")
        .next()
        .unwrap_or_else(|| panic!("the send screen's Flickable"));
    for round in 0..20 {
        flick.scroll(0.0, -400.0);
        std::thread::sleep(std::time::Duration::from_millis(250));
        for _ in 0..10 {
            flush();
        }
        if let Some(next) = ElementHandle::find_by_accessible_label(app.as_ref(), "Next").next() {
            let p = next.absolute_position();
            let s = next.size();
            assert!(
                p.y >= 0.0 && p.y + s.height <= 360.0,
                "Next at y={:.0}-{:.0} is inside the 360px window (round {round})",
                p.y,
                p.y + s.height
            );
            return;
        }
    }
    panic!("Next never scrolled into view at 480x360");
}

/// An app built through the production wiring (P5-A3-F2 — P5-A3-R N1):
/// `vm::wire_send` with a fake Core door is the only send-flow wiring
/// `main.rs` makes. Field edits reach the VM through the wired callbacks
/// (not direct VM calls), a valid form enables Next, a Next press fires
/// the door with the form's request, and the draft opens the review sheet
/// on route 10.
#[test]
fn production_wiring_reaches_the_review_sheet() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }

    // The production bootstrap (src/main.rs): the real door stand-in and
    // one wire_send call — the same calls the running app makes.
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door, None);

    // The spendable balance arrives out of band (the Core snapshot):
    // pushed through the same `sync` the UI thread runs.
    {
        let mut g = send_vm.lock().unwrap();
        g.set_spendable(100_000_000);
        send::sync(&app, &mut g);
    }

    // The form is filled through the UI — the field edits reach the VM
    // through wire_send's field callbacks (the production path).
    fill_valid(&app);
    assert!(
        find(&app, "Next").accessible_enabled().unwrap_or(false),
        "a valid form enables Next through the wiring"
    );

    // The Next press: the real handler (wire_next_review) fires the door
    // with the form's request — the placeholder handler would only build
    // it locally.
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].to,
        Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr")
    );
    assert_eq!(reqs[0].amount, SendAmount::Sats(100_000_000));

    // The sheet's base request is recorded when the draft fires (the
    // future rebuild's base — start_review's synchronous set_request).
    {
        let g = review.lock().unwrap();
        assert_eq!(
            g.request().map(|r| r.amount),
            Some(SendAmount::Sats(100_000_000))
        );
    }

    // The draft lands: the headless equivalent of the event-loop closure
    // main.rs installs — the same public `apply_plain_draft`.
    {
        let mut sg = send_vm.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(fake_plain_draft()), false);
    }
    for _ in 0..3 {
        flush();
    }
    assert_eq!(
        app.global::<rl_gui::Router>().get_route(),
        10,
        "the draft opened the review sheet"
    );
    assert!(find(&app, "Review send").is_valid(), "the sheet title");
}

/// P6-M4a-F1 (P6-M4a-R finding 1): through the PRODUCTION wiring
/// (`vm::wire_send`), typing an amount over the balance fires the Send-all
/// preview draft at once — the "Send all instead" offer needs the sweep's
/// fee, and before the fix only another change (Send all, preset, address,
/// balance) ever fired it, so the offer stayed hidden in the running app.
/// The fake door never answers headless: the preview lands through the
/// same public VM calls the event-loop closure makes.
#[test]
fn production_wiring_over_balance_edit_fires_the_send_all_preview() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);

    set_spendable(&app, &send_vm, 500_000_000); // 5 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    for _ in 0..5 {
        flush();
    }
    assert!(fake.requests().is_empty(), "nothing fires before the error");

    // 5.00000384 RTM > the 5 RTM balance: the over-balance error.
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "5.00000384");
    for _ in 0..5 {
        flush();
    }
    let g = app.global::<SendForm>();
    assert!(!g.get_amount_error().is_empty(), "the funds error shows");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the amount edit fired the sweep preview");
    assert_eq!(reqs[0].amount, SendAmount::Max, "the preview is a sweep");

    // The preview lands (the event-loop closure's calls): the offer shows.
    {
        let mut s = send_vm.lock().unwrap();
        s.apply_sweep_preview(3_840, 500_000_000 - 3_840);
        send::sync(&app, &mut s);
    }
    for _ in 0..3 {
        flush();
    }
    assert!(g.get_offer_send_all(), "\"Send all instead\" is offered");
    assert!(find(&app, "Send all instead").is_valid());
}

/// The custom fee reaches the request through the production wiring
/// (P5-FX-009): the field reports every edit to the VM, and the Next
/// request carries exactly that rate (before: a typed custom fee was
/// ignored — Next always drafted at 1 sat/vB).
#[test]
fn custom_fee_reaches_the_request() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }

    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);

    // Filled through the UI: the per-edit reports reach the VM.
    fill_valid(&app);
    click(app.as_ref(), &find(&app, "Custom"));
    type_into(app.as_ref(), &find(&app, "Custom fee (sat/vB)"), "50");
    {
        let v = send_vm.lock().unwrap();
        assert_eq!(v.request_fee_rate(), Some(50), "the edit reached the VM");
        assert!(v.can_next());
    }

    // The Next press: the request carries the typed rate, not the 1
    // sat/vB it used to.
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].fee_rate_sats_per_vb,
        Some(50),
        "the custom fee reached the request"
    );
}

/// Custom 0 blocks Next with the error line (P5-FX-009): an invalid
/// rate — 0, not a number, over the wallet's maximum — stops the draft;
/// fixing the text lifts the block (the error line clears).
#[test]
fn custom_fee_zero_blocks_next() {
    let (app, vm) = setup(Chain::Regtest);
    fill_valid(&app);
    click(app.as_ref(), &find(&app, "Custom"));
    let custom = find(&app, "Custom fee (sat/vB)");

    type_into(app.as_ref(), &custom, "0");
    assert_eq!(
        app.global::<SendForm>().get_custom_error().as_str(),
        "Fee must be 1–1000 sat/vB"
    );
    assert!(
        !find(&app, "Next").accessible_enabled().unwrap_or(false),
        "invalid custom rate → Next off"
    );
    {
        let v = vm.lock().unwrap();
        assert!(!v.can_next());
        assert!(v.build_request().is_none());
    }

    // A non-number blocks too…
    type_into(app.as_ref(), &custom, "abc");
    assert_eq!(
        app.global::<SendForm>().get_custom_error().as_str(),
        "Fee must be 1–1000 sat/vB"
    );
    // …and fixing the text lifts the block.
    type_into(app.as_ref(), &custom, "50");
    assert_eq!(app.global::<SendForm>().get_custom_error().as_str(), "");
    assert!(find(&app, "Next").accessible_enabled().unwrap_or(false));
}

/// The label reaches the request, and after a CONFIRMED send the GUI
/// saves it for the payee with `Core::set_label` (P5-FX-009, the owner's
/// D6) — non-empty labels only.
#[test]
fn label_reaches_the_request_and_is_saved_on_confirm() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }

    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door.clone(), None);

    // The per-edit report: the typed label reaches the VM (and the
    // request) the moment it is typed.
    fill_valid(&app);
    type_into(app.as_ref(), &find(&app, "Label"), "rent");
    assert_eq!(send_vm.lock().unwrap().label(), "rent");

    // The Next press: the request carries the label.
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].label.as_deref(),
        Some("rent"),
        "the label reached the request"
    );

    // The draft lands (the headless equivalent of the event-loop closure)
    // and the CONFIRM result closure saves the payee's label through the
    // door (fire-and-forget) — called here the same way it runs on the UI
    // thread.
    {
        let mut sg = send_vm.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(fake_plain_draft()), false);
    }
    send::save_payee_label(&review.lock().unwrap(), &door);
    assert_eq!(
        fake.labels(),
        vec![(
            Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr"),
            "rent".to_string()
        )],
        "set_label(payee, label) was called for the confirmed send"
    );

    // Non-empty only: a request without a label saves nothing (an empty
    // label must not wipe an existing book entry).
    let plain = ReviewVm::new(
        SendRequest {
            to: Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr"),
            amount: SendAmount::Sats(100_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        },
        Chain::Regtest,
    );
    send::save_payee_label(&plain, &door);
    assert_eq!(fake.labels().len(), 1, "non-empty only — nothing saved");
}

/// With Send all on, a pasted URI that carries an amount turns it OFF
/// (P5-FX-009): the payer asked for a specific amount — the request must
/// send it, not sweep the balance.
#[test]
fn uri_amount_turns_max_off() {
    let (app, vm) = setup(Chain::Regtest);

    // Send all on: the amount field goes idle and the request sweeps.
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    click(app.as_ref(), &find(&app, "Send all"));
    assert!(app.global::<SendForm>().get_max());
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Max
    );

    // Paste a URI carrying an amount: Max goes OFF and the amount field
    // takes the payer's exact amount.
    let uri = format!("raptoreum:{REGTEST_ADDR}?amount=1.5");
    paste_into(
        app.as_ref(),
        &find(&app, "Label"),
        &find(&app, "Address"),
        &uri,
    );
    let g = app.global::<SendForm>();
    assert!(!g.get_max(), "Max turned off");
    assert_eq!(g.get_amount_value().as_str(), "1.5");
    assert!(
        find(&app, "Next").accessible_enabled().unwrap_or(false),
        "the form is complete with the URI's amount"
    );
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Sats(150_000_000),
        "sends the URI's amount, not Max"
    );
}

/// A contact picked from the address book pre-fills the send form's
/// address (P5-B2-F2/F3, PLAN §7.2): through the production wiring
/// (`vm::wire` + `vm::wire_send` with a fake Core door and the app VM
/// bound), a row's pick records the recipient and entering Send pre-fills
/// the address field through the same validation as typing it — replacing
/// only the address (the rest of the draft stays). The pick is used once,
/// and without a pick the draft survives a round trip (no
/// reset-on-entry).
#[test]
fn picked_contact_prefills_the_send_form() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }

    // The app VM without a Core (node-less: the book is seeded through
    // `apply_address_book` — exactly what the command thread delivers),
    // with the gui.toml settings `main` sets them (regtest display
    // params — the book rows use the same display form the form
    // validates against).
    let app_vm = Rc::new(Mutex::new(vm::AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        vm::router::Screen::Home,
    )));
    {
        let mut v = app_vm.lock().unwrap();
        v.start();
        v.set_gui_settings(Chain::Regtest, false);
    }
    vm::wire(&app, &app_vm);

    // The production bootstrap (src/main.rs): one wire_send call with the
    // fake door stand-in and the app VM bound (it also binds the form VM
    // onto the app VM — the prefill's hand-off).
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, Some(&app_vm));

    // The user opens the address book…
    app_vm
        .lock()
        .unwrap()
        .navigate(vm::router::Screen::AddressBook);
    // …and the `Core::address_book` result lands: two contacts at
    // regtest addresses.
    let addr = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    let other = Address::parse(OTHER_ADDR, &Params::REGTEST).expect("address");
    app_vm.lock().unwrap().apply_address_book(Ok(vec![
        (addr, "Alice".to_string()),
        (other, "Bob".to_string()),
    ]));

    // A row's Send — pick-for-Send (through the wired callback): it
    // records the recipient and enters the send screen.
    app.global::<rl_gui::AddressBook>().invoke_use_clicked(0);
    assert_eq!(
        app.get_route_mirror(),
        vm::router::Screen::Send.discriminant(),
        "the route is the send screen"
    );

    // Entering Send pre-filled the address field — validated (no error
    // line, the VM keeps the address) — and the pick was used once.
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), REGTEST_ADDR);
    assert_eq!(g.get_address_error().as_str(), "");
    {
        let v = send_vm.lock().unwrap();
        assert_eq!(v.address(), REGTEST_ADDR);
        assert_eq!(v.address_error(), "");
    }
    assert!(
        app_vm.lock().unwrap().send_recipient().is_none(),
        "the pick is used once"
    );

    // The user adds an amount: a half-filled draft.
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "2");
    for _ in 0..3 {
        flush();
    }
    assert_eq!(send_vm.lock().unwrap().amount(), "2");

    // …leaves for Home and returns without a pick (P5-B2-F3): the draft
    // survives — in the fields and in the VM.
    app_vm.lock().unwrap().navigate(vm::router::Screen::Home);
    app_vm.lock().unwrap().navigate(vm::router::Screen::Send);
    for _ in 0..3 {
        flush();
    }
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), REGTEST_ADDR);
    assert_eq!(g.get_amount_value().as_str(), "2");
    {
        let v = send_vm.lock().unwrap();
        assert_eq!(v.address(), REGTEST_ADDR);
        assert_eq!(v.amount(), "2");
    }

    // A pick over the existing draft replaces only the address
    // (P5-B2-F3): the book row's Send records Bob and enters Send.
    app_vm
        .lock()
        .unwrap()
        .navigate(vm::router::Screen::AddressBook);
    app.global::<rl_gui::AddressBook>().invoke_use_clicked(1);
    for _ in 0..3 {
        flush();
    }
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), OTHER_ADDR);
    assert_eq!(g.get_address_error().as_str(), "");
    assert_eq!(g.get_amount_value().as_str(), "2");
    {
        let v = send_vm.lock().unwrap();
        assert_eq!(v.address(), OTHER_ADDR);
        assert_eq!(v.amount(), "2");
    }
    assert!(
        app_vm.lock().unwrap().send_recipient().is_none(),
        "the second pick is used once"
    );
}

// ── P6-M4c (FINDINGS M4, the owner, 11-21): Fee included ──

/// The "Fee included" switch sits just under the amount box, beside "Send
/// all", and starts off; a click turns it on, the hint line shows and the
/// request carries `SendAmount::FeeIncluded` with the typed total.
#[test]
fn fee_included_switch_sits_under_the_amount_and_starts_off() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    fill_valid(&app);
    let fi = find(&app, "Fee included");
    assert_eq!(fi.accessible_checked(), Some(false), "off for a new send");
    let amount = find(&app, "Amount (RTM)");
    let (ap, asz) = (amount.absolute_position(), amount.size());
    let fp = fi.absolute_position();
    assert!(
        fp.y >= ap.y + asz.height,
        "under the amount box: switch y {} vs box bottom {}",
        fp.y,
        ap.y + asz.height
    );
    let sa = find(&app, "Send all");
    assert!(
        (sa.absolute_position().y - fp.y).abs() < 1.0,
        "on the Send all row"
    );

    click(app.as_ref(), &fi);
    assert_eq!(fi.accessible_checked(), Some(true));
    assert!(vm.lock().unwrap().is_fee_included());
    assert!(
        find(
            &app,
            "The fee comes out of this amount: it is the total that leaves your wallet"
        )
        .is_valid(),
        "the hint line shows while it is on"
    );
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::FeeIncluded(100_000_000)
    );
}

/// P6-V05 (Fable 003, reverses P6-M4c's exclusion), through the pointer:
/// Send all on ⇒ the Fee included switch shows on and is locked (a click
/// changes nothing and Send all stays on); Send all off ⇒ the switch shows
/// the user's own choice again. The request is `Max` while Send all is on.
#[test]
fn fee_included_is_locked_on_while_send_all_is_on() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    fill_valid(&app);
    let g = app.global::<SendForm>();
    let hint = "The fee comes out of this amount: it is the total that leaves your wallet";

    // The user's own choice: off.
    click(app.as_ref(), &find(&app, "Send all"));
    assert!(g.get_max());
    let fi = find(&app, "Fee included");
    assert_eq!(
        fi.accessible_checked(),
        Some(true),
        "shows on with Send all"
    );
    assert_eq!(fi.accessible_enabled(), Some(false), "and is locked");
    assert!(
        find(&app, hint).is_valid(),
        "the hint shows for Send all too"
    );
    click_disabled(app.as_ref(), &fi);
    flush();
    assert!(
        g.get_max(),
        "a click on the locked switch never turns Send all off"
    );
    assert_eq!(find(&app, "Fee included").accessible_checked(), Some(true));
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Max
    );

    click(app.as_ref(), &find(&app, "Send all"));
    let fi = find(&app, "Fee included");
    assert_eq!(
        fi.accessible_checked(),
        Some(false),
        "back to the user's own"
    );
    assert_eq!(fi.accessible_enabled(), Some(true));
    absent(&app, hint);
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Sats(100_000_000)
    );

    // The user's own choice: on — kept across Send all on and off.
    click(app.as_ref(), &find(&app, "Fee included"));
    click(app.as_ref(), &find(&app, "Send all"));
    assert_eq!(find(&app, "Fee included").accessible_checked(), Some(true));
    click(app.as_ref(), &find(&app, "Send all"));
    assert_eq!(find(&app, "Fee included").accessible_checked(), Some(true));
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::FeeIncluded(100_000_000)
    );
}

/// P6-V05 (Fable 002): with Send all on and a landed preview, the Fee and
/// Total rows sit directly under the amount box and above the switches —
/// at 1024x700 and at the minimum window (480x360). The window size is the
/// real one: the form scrolls, nothing is resized to fit.
#[test]
fn fee_and_total_rows_sit_between_the_box_and_the_switches() {
    // One platform per test thread: one app, measured at both real sizes.
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 100_000_000_000); // 1,000 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    click(app.as_ref(), &find(&app, "Send all"));
    vm.lock().unwrap().begin_sweep_preview();
    vm.lock().unwrap().apply_sweep_preview(192, 99_999_999_808);
    push(&app, &vm);
    for (w, h) in [(1024.0, 700.0), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for _ in 0..5 {
            flush();
        }
        // The box (grouping-free: it is an input) and Available (grouped).
        assert_eq!(shown(&app, "Amount (RTM)"), "999.99999808");
        assert!(find(&app, "available 1,000 RTM").is_valid());
        // P6-W17: under the permanent top strip (P6-V10, finding 016) the
        // switches sit below the fold at 480x360 and the testing backend
        // yields no element outside the form's viewport. The form scrolls
        // (nothing is resized), so the order is checked pair by pair while it
        // scrolls in small steps: box bottom <= Fee < Total, Total's bottom
        // <= the switch, each asserted whenever both are in view at once.
        let labels = [
            "Amount (RTM)",
            "Fee 0.00000192 RTM",
            "Total 1,000 RTM",
            "Send all",
        ];
        let flick = ElementHandle::find_by_element_id(app.as_ref(), "SendScreen::flick")
            .next()
            .expect("the send form's Flickable");
        let mut seen = [false; 3];
        for _ in 0..80 {
            let at: Vec<Option<ElementHandle>> = labels
                .iter()
                .map(|l| ElementHandle::find_by_accessible_label(app.as_ref(), l).next())
                .collect();
            for i in 0..3 {
                if let (Some(a), Some(b)) = (&at[i], &at[i + 1]) {
                    let (ay, ah) = (a.absolute_position().y, a.size().height);
                    let by = b.absolute_position().y;
                    let ok = match i {
                        0 => by >= ay + ah,
                        1 => by > ay,
                        _ => ay + ah <= by,
                    };
                    assert!(
                        ok,
                        "{w}x{h}: {:?} (y {ay}, h {ah}) then {:?} (y {by})",
                        labels[i],
                        labels[i + 1]
                    );
                    seen[i] = true;
                }
            }
            for row in at[1..3].iter().flatten() {
                let (p, s) = (row.absolute_position(), row.size());
                assert!(
                    p.x >= 0.0 && p.x + s.width <= w - 16.0,
                    "{w}x{h}: the row fits the width — {p:?} {s:?}"
                );
            }
            if seen.iter().all(|s| *s) {
                break;
            }
            flick.scroll(0.0, -24.0);
            flush();
        }
        assert!(
            seen.iter().all(|s| *s),
            "{w}x{h}: each adjacent pair was in view together: {seen:?}"
        );
    }
}

/// P6-V05 (Fable 005): the box is the single source for a typed amount.
/// Over random toggle/edit sequences through the real controls: whenever
/// Next is enabled and Send all is off, the request amount equals the
/// parsed visible text of the box.
#[test]
fn request_amount_always_matches_the_box() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    let amounts = ["1", "2.5", "0.3", "", "4.99", "7"];
    let mut seed: u64 = 0x5eed_0005;
    for step in 0..120 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let pick = (seed >> 33) as usize;
        let max_on = app.global::<SendForm>().get_max();
        match pick % 5 {
            0 | 1 if !max_on => {
                let t = amounts[(pick / 5) % amounts.len()];
                type_into(app.as_ref(), &find(&app, "Amount (RTM)"), t);
            }
            2 => click(app.as_ref(), &find(&app, "Send all")),
            3 if !max_on => click(app.as_ref(), &find(&app, "Fee included")),
            4 if max_on => {
                vm.lock().unwrap().begin_sweep_preview();
                vm.lock().unwrap().apply_sweep_preview(3_840, 499_996_160);
                push(&app, &vm);
            }
            _ => {}
        }
        flush();
        let g = app.global::<SendForm>();
        if g.get_max() || !find(&app, "Next").accessible_enabled().unwrap_or(false) {
            continue;
        }
        let in_box = shown(&app, "Amount (RTM)");
        let sats = send::parse_rtm_to_sats(&in_box).expect("Next enabled: the box parses");
        let req = vm.lock().unwrap().build_request().expect("request");
        let sent = match req.amount {
            SendAmount::Sats(s) | SendAmount::FeeIncluded(s) => s,
            SendAmount::Max => panic!("step {step}: Max with Send all off"),
        };
        assert_eq!(
            sent, sats,
            "step {step}: the request sends the box's {in_box}"
        );
    }
}

/// P6-V05 (Fable 005's guard): Next reads the box back before it builds
/// the request. The disagreement cannot be made through the controls (the
/// point of the guard), so this test writes the box's value property
/// without the edit callback — standing in for a missed edit — and then
/// presses the real Next: the draft request carries the box's amount.
#[test]
fn next_reads_the_amount_back_from_the_box() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);
    set_spendable(&app, &send_vm, 500_000_000);
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    app.global::<SendForm>().set_amount_value("2".into());
    flush();
    assert_eq!(shown(&app, "Amount (RTM)"), "2");
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(reqs[0].amount, SendAmount::Sats(200_000_000));
}

/// P6-V05 (Fable 005, the owner's live repro) through the PRODUCTION wiring:
/// type `1`, Send all on (the preview fires and lands), Send all off, Next —
/// the box shows `1` and the drafted request sends 1 RTM, not the sweep.
#[test]
fn production_wiring_send_all_off_drafts_the_typed_amount() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);
    set_spendable(&app, &send_vm, 100_000_000_000); // 1,000 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    click(app.as_ref(), &find(&app, "Send all"));
    let fired = fake.requests();
    assert_eq!(
        fired.last().map(|r| r.amount),
        Some(SendAmount::Max),
        "the preview fired"
    );
    {
        let mut s = send_vm.lock().unwrap();
        s.apply_sweep_preview(192, 100_000_000_000 - 192);
        send::sync(&app, &mut s);
    }
    flush();
    assert_eq!(shown(&app, "Amount (RTM)"), "999.99999808");
    assert!(find(&app, "Fee 0.00000192 RTM").is_valid());
    assert!(find(&app, "Total 1,000 RTM").is_valid());

    click(app.as_ref(), &find(&app, "Send all"));
    flush();
    assert_eq!(shown(&app, "Amount (RTM)"), "1");
    assert_eq!(app.global::<SendForm>().get_amount_value().as_str(), "1");
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), fired.len() + 1, "Next drafted once");
    assert_eq!(
        reqs.last().map(|r| r.amount),
        Some(SendAmount::Sats(100_000_000)),
        "the draft sends the typed 1 RTM"
    );
}

/// Through the PRODUCTION wiring (`vm::wire_send`): with Fee included on, the
/// Next press drafts `SendAmount::FeeIncluded` with the typed amount.
#[test]
fn production_wiring_fee_included_reaches_the_draft_request() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);
    set_spendable(&app, &send_vm, 500_000_000);
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "2");
    click(app.as_ref(), &find(&app, "Fee included"));
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(reqs[0].amount, SendAmount::FeeIncluded(200_000_000));
}

/// P6-X07 (finding 106): a payment link that carries an amount turns Fee
/// included OFF — the link names what the payee gets, so an "on" left from
/// the form must not take the fee out of it. A link without an amount
/// leaves the switch alone. Main kept the switch on and Next drafted
/// `FeeIncluded(150_000_000)`: the payee got 1.5 RTM minus the fee.
#[test]
fn a_payment_link_with_an_amount_turns_fee_included_off() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);
    set_spendable(&app, &send_vm, 500_000_000);
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "2");
    click(app.as_ref(), &find(&app, "Fee included"));
    assert_eq!(find(&app, "Fee included").accessible_checked(), Some(true));

    // A link without an amount: the user's switch stays as it was.
    paste_into(
        app.as_ref(),
        &find(&app, "Label"),
        &find(&app, "Address"),
        &format!("raptoreum:{REGTEST_ADDR}"),
    );
    assert_eq!(
        find(&app, "Fee included").accessible_checked(),
        Some(true),
        "no amount in the link: the switch is untouched"
    );

    // A link with an amount: the switch goes off, and Next drafts the
    // link's exact amount.
    paste_into(
        app.as_ref(),
        &find(&app, "Label"),
        &find(&app, "Address"),
        &format!("raptoreum:{REGTEST_ADDR}?amount=1.5"),
    );
    assert_eq!(shown(&app, "Amount (RTM)"), "1.5", "the link's amount");
    assert_eq!(
        find(&app, "Fee included").accessible_checked(),
        Some(false),
        "the link's amount is what the payee gets"
    );
    click(app.as_ref(), &find(&app, "Next"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].amount,
        SendAmount::Sats(150_000_000),
        "not FeeIncluded"
    );
}

/// At the minimum window (480x360) the switch row and the hint line stay
/// inside the window (window width − 2 * s4).
#[test]
fn fee_included_row_fits_the_minimum_window() {
    let (app, vm) = setup(Chain::Regtest);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    for _ in 0..5 {
        flush();
    }
    set_spendable(&app, &vm, 500_000_000);
    fill_valid(&app);
    click(app.as_ref(), &find(&app, "Fee included"));
    for _ in 0..3 {
        flush();
    }
    // P6-V10: under the permanent top strip the hint line sits below the
    // fold at 480x360 — the form scrolls to each row (asserted: in the
    // viewport and the window), then its width is checked.
    for label in [
        "Send all",
        "Fee included",
        "The fee comes out of this amount: it is the total that leaves your wallet",
    ] {
        let e = scroll_form_to(&app, label, 360.0);
        let (p, sz) = (e.absolute_position(), e.size());
        assert!(
            p.x >= 0.0 && p.x + sz.width <= 480.0 - 16.0,
            "{label:?} fits: x {} width {}",
            p.x,
            sz.width
        );
    }
}

// ── P6-M10 (FINDINGS M10): pick a saved address, recognise a known one ──

/// One whole-key press in the window (cookbook pattern 15).
fn press(app: &App, key: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    for _ in 0..2 {
        flush();
    }
}

/// The Send form's "Address book" button (role button — the nav rail's
/// "Address book" destination is a list item).
fn book_button(app: &App) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, "Address book")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("the Send form's Address book button")
}

/// The book the Send screen's load returns: Alice at `REGTEST_ADDR`, Bob
/// at `OTHER_ADDR` (book order).
fn book_rows() -> Vec<(Address, String)> {
    vec![
        (
            Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address"),
            "Alice".to_string(),
        ),
        (
            Address::parse(OTHER_ADDR, &Params::REGTEST).expect("address"),
            "Bob".to_string(),
        ),
    ]
}

/// The book load lands: the `invoke_from_event_loop` body the headless
/// backend never runs — the same public `apply_book_result`.
fn land_book(app: &Rc<App>, vm: &Arc<Mutex<SendVm>>, rows: Vec<(Address, String)>) {
    send::apply_book_result(app, vm, Ok(rows));
    for _ in 0..3 {
        flush();
    }
}

/// The picker (FINDINGS M10), through the production wiring
/// (`vm::wire_send`): showing the Send screen loads the book through the
/// door; the "Address book" button (pointer) opens the picker with every
/// contact, name and address; a row click fills the address AND the label
/// and closes it. By keyboard: Return on the button opens it again, the
/// arrows move the highlight and Enter picks the highlighted contact.
#[test]
fn book_picker_lists_the_entries_and_fills_both_boxes() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    let fake = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, None);

    // Showing the Send screen asks the door for the book, once.
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    assert_eq!(
        *fake.book_loads.lock().unwrap(),
        1,
        "the Send screen loads the book when shown"
    );
    land_book(&app, &send_vm, book_rows());

    // Closed until the button is pressed; the pointer opens it.
    assert!(!app.global::<SendForm>().get_book_open());
    absent(&app, "Alice");
    click(app.as_ref(), &book_button(&app));
    for _ in 0..3 {
        flush();
    }
    let g = app.global::<SendForm>();
    assert!(g.get_book_open(), "the button opens the picker");
    // Every contact, name over address (book order).
    let names: Vec<String> = g.get_book_labels().iter().map(|s| s.to_string()).collect();
    let addrs: Vec<String> = g
        .get_book_addresses()
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(names, ["Alice", "Bob"]);
    assert_eq!(addrs, [REGTEST_ADDR, OTHER_ADDR]);
    assert!(find(&app, "Alice").is_valid(), "Alice's row renders");
    assert!(find(&app, "Bob").is_valid(), "Bob's row renders");
    // A short book has no search box.
    absent(&app, "Search");

    // A row click fills the address and the label, and closes the picker.
    click(app.as_ref(), &find(&app, "Bob"));
    for _ in 0..3 {
        flush();
    }
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), OTHER_ADDR);
    assert_eq!(g.get_address_error().as_str(), "");
    assert_eq!(g.get_label_value().as_str(), "Bob");
    assert!(!g.get_book_open(), "a pick closes the picker");
    absent(&app, "Bob");
    {
        let v = send_vm.lock().unwrap();
        assert_eq!(v.address(), OTHER_ADDR);
        assert_eq!(v.label(), "Bob");
    }

    // By keyboard: the pick handed the focus back to the button — Return
    // opens it, Down/Up move the highlight, Enter picks it.
    press(&app, Key::Return);
    assert!(
        app.global::<SendForm>().get_book_open(),
        "Return on the button opens the picker"
    );
    assert_eq!(app.global::<SendForm>().get_book_sel(), 0);
    press(&app, Key::DownArrow);
    assert_eq!(app.global::<SendForm>().get_book_sel(), 1, "Down");
    press(&app, Key::UpArrow);
    assert_eq!(app.global::<SendForm>().get_book_sel(), 0, "Up");
    press(&app, Key::Return);
    let g = app.global::<SendForm>();
    assert_eq!(g.get_address_value().as_str(), REGTEST_ADDR);
    assert_eq!(g.get_label_value().as_str(), "Alice");
    assert!(!g.get_book_open(), "Enter picks and closes");
}

/// A pasted address that is in the book fills the EMPTY Label box with
/// its name (FINDINGS M10: the "Stacy #1" address pasted again showed
/// nothing) — also when the paste beats the book's load.
#[test]
fn pasted_known_address_fills_an_empty_label() {
    let (app, vm) = setup(Chain::Regtest);
    land_book(&app, &vm, book_rows());

    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "");
    type_into(app.as_ref(), &find(&app, "Address"), OTHER_ADDR);
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "Bob");
    assert_eq!(vm.lock().unwrap().label(), "Bob");

    // A paste before the book landed: the landing fills the label (a
    // fresh form VM wired onto the same window, its book not loaded yet).
    let vm = Arc::new(Mutex::new(SendVm::new(Chain::Regtest)));
    send::wire(&app, &vm);
    type_into(app.as_ref(), &find(&app, "Label"), "");
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "");
    land_book(&app, &vm, book_rows());
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "Alice");
    assert_eq!(vm.lock().unwrap().label(), "Alice");
}

/// A label the user typed is kept: a known address (pasted, or the book
/// landing late) never overwrites it.
#[test]
fn typed_label_is_kept_for_a_known_address() {
    let (app, vm) = setup(Chain::Regtest);
    land_book(&app, &vm, book_rows());

    type_into(app.as_ref(), &find(&app, "Label"), "rent");
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "rent");
    land_book(&app, &vm, book_rows());
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "rent");
    assert_eq!(vm.lock().unwrap().label(), "rent");
}

/// An address the book doesn't know leaves the label alone: an empty box
/// stays empty, a typed label stays.
#[test]
fn unknown_address_leaves_the_label_alone() {
    let (app, vm) = setup(Chain::Regtest);
    // A book with Alice only: `OTHER_ADDR` is unknown.
    land_book(&app, &vm, book_rows()[..1].to_vec());

    type_into(app.as_ref(), &find(&app, "Address"), OTHER_ADDR);
    assert_eq!(app.global::<SendForm>().get_address_error().as_str(), "");
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "");
    assert_eq!(vm.lock().unwrap().label(), "");

    type_into(app.as_ref(), &find(&app, "Label"), "rent");
    type_into(app.as_ref(), &find(&app, "Address"), "");
    type_into(app.as_ref(), &find(&app, "Address"), OTHER_ADDR);
    assert_eq!(app.global::<SendForm>().get_label_value().as_str(), "rent");
    assert_eq!(vm.lock().unwrap().label(), "rent");
}

/// Escape closes the picker: nothing is picked, and the window's
/// Escape-goes-back binding does not fire (the picker takes the key on
/// its way down); with the picker closed, Escape goes back as before.
#[test]
fn escape_closes_the_book_picker() {
    let (app, vm) = setup(Chain::Regtest);
    let backs = Rc::new(std::cell::Cell::new(0));
    {
        let b = backs.clone();
        app.global::<rl_gui::Router>()
            .on_escape(move || b.set(b.get() + 1));
    }
    land_book(&app, &vm, book_rows());

    click(app.as_ref(), &book_button(&app));
    for _ in 0..3 {
        flush();
    }
    assert!(app.global::<SendForm>().get_book_open());
    press(&app, Key::DownArrow);
    assert_eq!(app.global::<SendForm>().get_book_sel(), 1);

    press(&app, Key::Escape);
    let g = app.global::<SendForm>();
    assert!(!g.get_book_open(), "Escape closes the picker");
    absent(&app, "Alice");
    assert_eq!(g.get_address_value().as_str(), "", "nothing was picked");
    assert_eq!(g.get_label_value().as_str(), "");
    assert_eq!(
        backs.get(),
        0,
        "Escape closed the picker, it did not go back"
    );

    press(&app, Key::Escape);
    assert_eq!(backs.get(), 1, "closed, Escape goes back again");
}

// ── P6-V01 (Fable 001 / 002 / 005): the boxes show what the VM writes, after a REAL edit ──
//
// Typed through the window (`support::type_into` — key events into the
// focused box), clicked through `support::click` (visible + enabled first).
// Before P6-V01 the first keystroke removed the kit boxes' one-way
// `text: root.value` binding: every later VM write (the after-fee amount, a
// picked contact, a pasted URI's fields) changed the global but not the box.

/// The box's visible text (the TextInput's accessible value IS its text for
/// a non-password box).
fn shown(app: &App, label: &str) -> String {
    find(app, label)
        .accessible_value()
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// MF-3 (Fable 002 item 1): type an amount, turn Send all on, land the
/// preview — the read-only box shows the after-fee amount, not the typed `1`.
/// MF-6 (Fable 005, P6-V05 — the owner's rule): Send all off again — the box
/// returns to the typed `1`, and the box, `SendForm.amount-value` and the
/// drafted request all say 1 RTM.
#[test]
fn send_all_after_a_typed_amount_shows_the_after_fee_amount() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000); // 5 RTM
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    assert_eq!(
        vm.lock().unwrap().amount(),
        "1",
        "the keystrokes reached the VM"
    );
    assert_eq!(shown(&app, "Amount (RTM)"), "1");

    click(app.as_ref(), &find(&app, "Send all"));
    vm.lock().unwrap().begin_sweep_preview();
    vm.lock().unwrap().apply_sweep_preview(3_840, 499_996_160);
    push(&app, &vm);
    flush();
    assert_eq!(
        shown(&app, "Amount (RTM)"),
        "4.9999616",
        "MF-3: the box shows the after-fee amount, not the typed 1"
    );

    // MF-6: off again — the box returns to the typed amount, and the box
    // and the request agree.
    click(app.as_ref(), &find(&app, "Send all"));
    flush();
    let in_box = shown(&app, "Amount (RTM)");
    assert_eq!(in_box, "1", "the typed amount is back in the box");
    assert_eq!(vm.lock().unwrap().amount(), "1", "box == the VM's amount");
    assert_eq!(app.global::<SendForm>().get_amount_value().as_str(), "1");
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Sats(100_000_000),
        "the request sends what the box shows ({in_box})"
    );
}

/// Send all on, then off BEFORE the preview landed: the box goes back to
/// the typed amount (the VM's), not the empty "…" it showed while pending.
#[test]
fn send_all_off_before_the_preview_shows_the_typed_amount() {
    let (app, vm) = setup(Chain::Regtest);
    set_spendable(&app, &vm, 500_000_000);
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    click(app.as_ref(), &find(&app, "Send all"));
    flush();
    assert_eq!(shown(&app, "Amount (RTM)"), "", "pending: the box is idle");
    click(app.as_ref(), &find(&app, "Send all"));
    flush();
    assert_eq!(shown(&app, "Amount (RTM)"), "1");
    assert_eq!(
        vm.lock().unwrap().build_request().expect("request").amount,
        SendAmount::Sats(100_000_000)
    );
}

/// Fable 001's funds-safety case: a typed address, then a contact picked
/// from the book — the box shows the PICKED address (the one the request
/// pays), and the Label box shows the contact's name after the user had
/// typed (and cleared) a label once.
#[test]
fn picked_contact_replaces_a_typed_address_in_the_box() {
    let (app, vm) = setup(Chain::Regtest);
    land_book(&app, &vm, book_rows());
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR); // Alice, typed
    type_into(app.as_ref(), &find(&app, "Label"), "tmp");
    type_into(app.as_ref(), &find(&app, "Label"), ""); // cleared again: the rule may fill it
    flush();

    click(app.as_ref(), &book_button(&app));
    for _ in 0..3 {
        flush();
    }
    click(app.as_ref(), &find(&app, "Bob"));
    for _ in 0..3 {
        flush();
    }
    assert_eq!(
        vm.lock().unwrap().address(),
        OTHER_ADDR,
        "the request pays Bob"
    );
    assert_eq!(
        shown(&app, "Address"),
        OTHER_ADDR,
        "the box shows the address the request pays, not the typed one"
    );
    assert_eq!(
        shown(&app, "Label"),
        "Bob",
        "the Label box shows the contact"
    );

    // An invalid typed address, then a pick: the same.
    type_into(app.as_ref(), &find(&app, "Address"), "x");
    assert!(!app.global::<SendForm>().get_address_error().is_empty());
    click(app.as_ref(), &book_button(&app));
    for _ in 0..3 {
        flush();
    }
    click(app.as_ref(), &find(&app, "Alice"));
    for _ in 0..3 {
        flush();
    }
    assert_eq!(shown(&app, "Address"), REGTEST_ADDR);
    assert_eq!(app.global::<SendForm>().get_address_error().as_str(), "");
}

/// A pasted `raptoreum:` URI (Ctrl+V into the address box, after the user
/// had typed there): the address box shows the URI's address — not the URI
/// — and the amount and label boxes show its fields.
#[test]
fn pasted_uri_replaces_the_typed_boxes() {
    let (app, vm) = setup(Chain::Regtest);
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "5");
    type_into(app.as_ref(), &find(&app, "Address"), "y");
    let uri = format!("raptoreum:{OTHER_ADDR}?amount=2&label=Shop");
    // Copy the URI through a real box (the Label box: type, select all,
    // Ctrl+C, clear it again), then paste it into the address box.
    let label = find(&app, "Label");
    type_into(app.as_ref(), &label, &uri);
    copy_selection(&app);
    type_into(app.as_ref(), &label, "");
    let addr = find(&app, "Address");
    click(app.as_ref(), &addr);
    select_all_keys(&app);
    crate::support::input::ctrl(app.as_ref(), "v");
    for _ in 0..3 {
        flush();
    }
    assert_eq!(vm.lock().unwrap().address(), OTHER_ADDR);
    assert_eq!(
        shown(&app, "Address"),
        OTHER_ADDR,
        "the URI's address, not the URI"
    );
    assert_eq!(
        shown(&app, "Amount (RTM)"),
        "2",
        "the URI's amount, not the typed 5"
    );
    assert_eq!(shown(&app, "Label"), "Shop");
}

/// Select all in the focus item (Ctrl+A).
fn select_all_keys(app: &App) {
    crate::support::input::ctrl(app, "a");
}

/// Copy the focus item's whole text (Ctrl+A, Ctrl+C).
fn copy_selection(app: &App) {
    select_all_keys(app);
    crate::support::input::ctrl(app, "c");
}
