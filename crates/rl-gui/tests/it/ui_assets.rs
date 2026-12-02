//! Assets screen UI tests (P5-A4-1, PLAN §7.2/§6.8): a fungible and a unique
//! asset render (the card's UI spec); the unverified state shows the short id,
//! raw base units and the badge AND disables the Send button (PLAN §6.8,
//! Fable 041); `[0, 100, 150, 151]` shows "#0–#99, #150"; a row tap opens the
//! asset detail; and a failed fetch lands one toast (the error path).
//!
//! P5-A4-1b: the asset send goes through the SAME review sheet + confirm path
//! as the send flow — an app built through the production wiring (the same
//! calls `main` makes) reaches the sheet for a fungible AND a unique send
//! with the right `AssetSendRequest`, and an unverified asset can't start one.
//!
//! P5-A4-2: the IPFS preview (Fable 042) — a row open shows loading, then the
//! five states render in the detail screen: the consent sheet (the default
//! `ask` mode, with the gateway), the decoded image (GIF = first frame),
//! "previews are off" + the settings link, "no preview" (not a CID) and the
//! failed text. "Allow previews" persists `ipfs_previews = on` through the
//! door and re-fetches; "Not now" keeps the sheet down for the session; a
//! stale result for another asset is dropped.
//!
//! P5-A4-F2: an UNVERIFIED or missing-metadata row (a freshly received
//! asset) settles on the SAME calm "no preview" state — Core yields the
//! empty reference hash for both (`NotACid`) — never the "Preview failed."
//! warning card.
//!
//! Node-less: the screen never talks to a `Core` itself — the fetch arrives
//! through the pump's `VmResult`s, so the tests feed it straight into the
//! app VM via [`AppVm::apply_assets`] (exactly what the command thread
//! delivers). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use crate::support::input::{click, press_key, type_into};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop};
use rl_core::api::{
    AssetBalance, AssetSendRequest, CoreError, Draft, DraftId, ScriptView, SecretString,
    SendRequest, TxDetail, TxStatus, TxSummary,
};
use rl_core::{Address, AssetMeta, AssetTransfer, Chain, MetaSource, Params, Txid};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;
use slint::SharedString;
use slint::platform::{Key, PointerEventButton};
use std::sync::Arc;

// ── fixtures ────────────────────────────────────────────────────────────────

/// A display-hex asset id (the creating NewAsset txid) with a distinct
/// 8-char head, padded to 64 chars.
fn aid(prefix: &str) -> String {
    format!("{prefix:0<64}")
}

fn meta(name: &str, decimals: u8, unique: bool) -> AssetMeta {
    AssetMeta {
        name: name.to_owned(),
        decimals,
        unique,
    }
}

fn bal(id: &str, meta: Option<AssetMeta>, balance: i64, unique_ids: Vec<u64>) -> AssetBalance {
    AssetBalance {
        asset_id: id.to_owned(),
        meta,
        balance,
        unique_ids,
    }
}

/// The app on Assets with the VM wired (node-less: no `Core`).
fn app_on_assets() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // P5-FX-002a: the in-flow nav rail (>=720 px) narrows the detail
    // column, so the send form (address + amount + unique section) runs
    // past the 768 px default viewport — the testing backend only yields
    // visible elements. An explicit 1024x900 keeps the whole form in the
    // initial fold (same width as the slint default window); the
    // minimum-window test below sets 480x360 itself.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Assets,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "the route mirror shows Assets"
    );
    (app, vm)
}

/// The rows as displayed: `(name, amount, caption, status, unverified)`.
fn rows(app: &rl_gui::App) -> Vec<(String, String, String, String, bool)> {
    let g = app.global::<rl_gui::Assets>();
    let model = g.get_rows();
    let mut out = Vec::new();
    for i in 0..model.row_count() {
        let r = model.row_data(i).expect("the row exists");
        out.push((
            r.name.as_str().to_owned(),
            r.amount.as_str().to_owned(),
            r.caption.as_str().to_owned(),
            r.status.as_str().to_owned(),
            r.unverified,
        ));
    }
    out
}

/// The first-sight note ("" = not showing).
fn note(app: &rl_gui::App) -> String {
    app.global::<rl_gui::Assets>()
        .get_note()
        .as_str()
        .to_owned()
}

/// The detail screen's global as displayed:
/// `(has_asset, name, status, send_enabled, amount, unit, decimals, ranges)`.
fn detail(app: &rl_gui::App) -> (bool, String, String, bool, String, String, String, String) {
    let g = app.global::<rl_gui::AssetDetail>();
    (
        g.get_has_asset(),
        g.get_name().as_str().to_owned(),
        g.get_status().as_str().to_owned(),
        g.get_send_enabled(),
        g.get_amount().as_str().to_owned(),
        g.get_unit().as_str().to_owned(),
        g.get_decimals().as_str().to_owned(),
        g.get_ranges().as_str().to_owned(),
    )
}

// ── 1. a fungible and a unique asset render (the card's UI spec) ───────────

#[test]
fn fungible_and_unique_assets_render() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets(
        vec![
            bal(
                &aid("gam"),
                Some(meta("GAMMA", 2, false)),
                1_250_000_000,
                Vec::new(),
            ),
            bal(
                &aid("pfp"),
                Some(meta("PFP", 0, true)),
                10_100_000_000,
                vec![0, 100, 150, 151],
            ),
        ],
        HashMap::from([
            (aid("gam"), MetaSource::Verified),
            (aid("pfp"), MetaSource::Verified),
        ]),
    );

    let r = rows(&app);
    assert_eq!(r.len(), 2, "one row per held asset");
    // The fungible: the metadata name + the amount with the ticker
    // (ui-design-pass part 2: amounts carry the ticker or "units").
    assert_eq!(r[0].0, "GAMMA");
    assert_eq!(
        r[0].1, "12.5 GAMMA",
        "the amount in the asset's decimals, suffixed with the ticker"
    );
    assert_eq!(r[0].2, "", "no caption for a fungible");
    assert_eq!(r[0].3, "Verified", "the badge says the status word only");
    assert!(!r[0].4);
    // The unique: the count (its "amount", ticker-suffixed) + the ID ranges
    // as the caption.
    assert_eq!(r[1].0, "PFP");
    assert_eq!(r[1].1, "101 PFP", "the unique count, ticker-suffixed");
    assert!(!r[1].4);
    assert_eq!(
        r[1].2, "#0–#99, #150",
        "[0, 100, 150, 151] shows \"#0–#99, #150\""
    );
}

// ── 2. the first-sight note (PLAN §7.1) ────────────────────────────────────

#[test]
fn first_visit_note_explains_and_is_sticky() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &aid("gam"),
            Some(meta("GAMMA", 2, false)),
            1_000_000,
            Vec::new(),
        )],
        HashMap::from([(aid("gam"), MetaSource::Verified)]),
    );
    let n = note(&app);
    assert!(
        n.contains("token on Raptoreum"),
        "the note explains assets: {n}"
    );

    // A data refresh does not flash the note away (sticky until the user
    // acts).
    vm.lock().expect("vm lock").apply_assets(
        vec![
            bal(
                &aid("gam"),
                Some(meta("GAMMA", 2, false)),
                1_000_000,
                Vec::new(),
            ),
            bal(
                &aid("bet"),
                Some(meta("BETA", 0, false)),
                1_000_000_000,
                Vec::new(),
            ),
        ],
        HashMap::from([
            (aid("gam"), MetaSource::Verified),
            (aid("bet"), MetaSource::Verified),
        ]),
    );
    assert!(
        note(&app).contains("token on Raptoreum"),
        "sticky across a data refresh"
    );

    // Once the user acts (a row tap) and returns to the list, it is gone.
    vm.lock().expect("vm lock").open_asset_detail(aid("gam"));
    vm.lock().expect("vm lock").navigate(Screen::Assets);
    assert_eq!(note(&app), "", "retired after the tap");
}

// ── 3. the unverified state: short id, raw units, badge, Send disabled ─────

#[test]
fn unverified_asset_disables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("a1b2");
    vm.lock()
        .expect("vm lock")
        .apply_assets(vec![bal(&id, None, 12_000_000, Vec::new())], HashMap::new());

    let r = rows(&app);
    assert_eq!(r.len(), 1);
    // ui-design-pass part 2: an unverified asset's row title is "Unverified
    // asset", its caption the short id + the (disabled) sentence, its badge
    // the status word, and its amount unit-suffixed ("units" — no ticker).
    assert_eq!(
        r[0].0, "Unverified asset",
        "the fixed title, not the short id"
    );
    assert_eq!(
        r[0].1, "12,000,000 units",
        "raw base units, suffixed with \"units\" (no ticker)"
    );
    assert_eq!(
        r[0].2, "a1b20000… · metadata unverified — sending disabled",
        "the short id as the caption, then the disabled sentence"
    );
    assert_eq!(r[0].3, "Unverified", "the badge says the status word only");
    assert!(r[0].4, "the row is flagged unverified");

    // The detail: the Send button is disabled (PLAN §6.8, Fable 041).
    vm.lock().expect("vm lock").open_asset_detail(id);
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the row tap opened the detail screen"
    );
    let d = detail(&app);
    assert!(d.0, "the asset is selected");
    // P6-X68: the heading is the list's fixed title (the id stays in the
    // sub-line), and the status word matches the badge.
    assert_eq!(d.1, "Unverified asset");
    assert_eq!(d.2, "Unverified");
    assert!(!d.3, "PLAN §6.8: sending stays disabled until verified");
    assert_eq!(d.4, "12,000,000", "raw base units on the detail");
}

/// Metadata from an UNVERIFIED source is equally unusable (PLAN §6.8).
#[test]
fn unverified_source_also_disables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("unv");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &id,
            Some(meta("EXPLORER-NOT-PROVEN", 4, false)),
            12_000_000,
            Vec::new(),
        )],
        HashMap::from([(id.clone(), MetaSource::Unverified)]),
    );

    let r = rows(&app);
    assert!(r[0].4, "an unverified source still badges the row");
    assert_eq!(
        r[0].0, "Unverified asset",
        "the title is the fixed word — the source name is not shown"
    );
    assert_eq!(
        r[0].2, "unv00000… · metadata unverified — sending disabled",
        "the short id carries the caption"
    );
    assert_eq!(r[0].3, "Unverified");

    vm.lock().expect("vm lock").open_asset_detail(id);
    let d = detail(&app);
    assert!(!d.3, "sending stays disabled for an unverified source");
    assert_eq!(d.2, "Unverified");
}

// ── 4. a verified asset enables the Send button ────────────────────────────

#[test]
fn verified_asset_enables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("pfp");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &id,
            Some(meta("PFP", 0, true)),
            10_100_000_000,
            vec![0, 100, 150, 151],
        )],
        HashMap::from([(id.clone(), MetaSource::Verified)]),
    );

    vm.lock().expect("vm lock").open_asset_detail(id);
    let d = detail(&app);
    assert!(d.0);
    assert_eq!(d.1, "PFP");
    assert_eq!(d.2, "Verified");
    assert!(d.3, "a verified source enables the Send button");
    assert_eq!(d.4, "101", "the count as the amount");
    assert_eq!(
        d.5, "PFP · 101 NFTs",
        "the unit line names the NFT count (N4 plural)"
    );
    assert_eq!(d.6, "0");
    assert_eq!(d.7, "#0–#99, #150");
}

// ── 4b. the 64-char id wraps at the minimum window (the shot caught a clip) ──

/// The minimum window (480x360 — Theme.min, a SUPPORTED size): the asset id
/// is one unbreakable 64-char word, so `char-wrap` must wrap it to a second
/// line (`word-wrap` clips mid-glyph — the 480x360 shot showed it).
#[test]
fn id_line_wraps_at_the_minimum_window() {
    let (app, vm) = app_on_assets();
    let id = aid("pfp");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &id,
            Some(meta("PFP", 0, true)),
            10_100_000_000,
            vec![0, 100, 150, 151],
        )],
        HashMap::from([(id.clone(), MetaSource::Verified)]),
    );
    vm.lock().expect("vm lock").open_asset_detail(id);

    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    for _ in 0..3 {
        flush();
    }

    // Baseline: one caption-size line (the decimals row).
    let one_line = find(&app, "Asset decimals").size().height;
    assert!(one_line > 0.0, "baseline line height measured");
    // The id wrapped to a second line: all 64 chars stay readable.
    let id_h = find(&app, "Asset ID").size().height;
    assert!(
        id_h >= one_line * 1.9,
        "the id wraps at 480x360: {:.1}px vs one line {:.1}px",
        id_h,
        one_line
    );
}

// ── 5. the detail empty state (no selection / unknown id) ──────────────────

#[test]
fn detail_without_selection_shows_empty_state() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").navigate(Screen::AssetDetail);
    let d = detail(&app);
    assert!(!d.0, "nothing selected → the empty state");

    vm.lock().expect("vm lock").open_asset_detail(aid("ghost"));
    let d = detail(&app);
    assert!(!d.0, "an id the held list does not know → the empty state");
}

// ── 6. the error path: a failed fetch lands one toast ──────────────────────

#[test]
fn assets_error_lands_a_toast() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets_error();
    assert!(app.get_toast_visible(), "the error toast is on screen");
    assert_eq!(app.get_toast_message().as_str(), "Failed to load assets");
}

// ── 7. P5-A4-1b: the asset send goes through the shared review sheet ───────
//
// Claude 11-11 (card comment): wire asset send through the SAME place the
// send flow is wired (main's production bootstrap) and check that an app
// built through the production wiring reaches the review sheet for an asset
// send. The fake door captures `on_done`; the tests invoke it (as the
// command thread does in production — the callback posts
// `VmResult::AssetDraft` on the result channel) and then `pump_results()`,
// so the FULL production result path (channel → pump → sheet) runs headless.

/// A valid regtest destination (the send form tests' address).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

/// One layout pass (the send-form UI tests' flush).
fn flush() {
    slint::platform::update_timers_and_animations();
}

fn find(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

/// An element no longer findable (the testing backend only yields visible
/// elements — the hidden future expander's toggle).
fn absent(app: &rl_gui::App, label: &str) {
    assert!(
        ElementHandle::find_by_accessible_label(app, label)
            .next()
            .is_none(),
        "{label:?} should not be findable"
    );
}

/// The door's `draft_asset_send` completion closure (the VM result channel
/// is posted from inside it — see `wire_asset_send`).
type DraftDone = Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>;

/// Fake `Core` door for the asset flow: records the `AssetSendRequest` and
/// captures `on_done`; the tests invoke it with the draft (as the command
/// thread does in production — the closure posts `VmResult::AssetDraft` on
/// the VM's result channel) and then `pump_results()`.
#[derive(Default)]
struct AssetFakeDoor {
    reqs: Mutex<Vec<AssetSendRequest>>,
    done: Mutex<Option<DraftDone>>,
    /// P6-X07: the drafts the sheet's Confirm click sent (the password is
    /// never kept).
    confirm_ids: Mutex<Vec<DraftId>>,
}

impl rl_gui::vm::send::ReviewDoor for AssetFakeDoor {
    fn draft_send(
        &self,
        _req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }

    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.reqs.lock().unwrap().push(req);
        *self.done.lock().unwrap() = Some(on_done);
    }

    fn confirm(
        &self,
        id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.confirm_ids.lock().unwrap().push(id);
    }
}

/// A draft `Core::draft_asset_send` would hand back: one output to the
/// destination carrying the asset transfer (the asset output pays 0 RTM;
/// the miner fee is on the draft).
fn asset_draft(asset_id: &str, is_unique: bool, unique_id: Option<u64>, amount: i64) -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
            address: Some(address),
            value_sats: Some(0),
            is_ours: false,
            asset: Some(AssetTransfer {
                asset_id: asset_id.to_owned(),
                is_unique,
                unique_id,
                amount,
            }),
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: Some(30_000),
        size_bytes: 150,
        warnings: Vec::new(),
        // P5-FX-008: the single payment output is not change.
        change_index: None,
        asset_change_index: None,
    }
}

/// The CORE shape of a unique-asset draft (`crates/rl-core/src/send.rs`:
/// one output per contiguous RUN of the sent ids — `unique_id` is the
/// run's start, `amount` is the run length × `ASSET_UNIT`; a non-contiguous
/// selection like `0-1, 150` is two runs).
fn asset_draft_runs(asset_id: &str, runs: &[(u64, u64)]) -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: runs
            .iter()
            .map(|(start, len)| ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(address.clone()),
                value_sats: Some(0),
                is_ours: false,
                asset: Some(AssetTransfer {
                    asset_id: asset_id.to_owned(),
                    is_unique: true,
                    unique_id: Some(*start),
                    amount: *len as i64 * rl_gui::vm::assets::ASSET_UNIT,
                }),
            })
            .collect(),
        miner_fee_sats: 20_000,
        special_fee_sats: Some(30_000),
        size_bytes: 150,
        warnings: Vec::new(),
        // P5-FX-008: every run is a payment output — none is change.
        change_index: None,
        asset_change_index: None,
    }
}

/// The `setup_asset_send` parts (app, VM, the fake door, the shared review
/// VM — the `Setup` pattern of the send-form/review tests).
type AssetSendSetup = (
    Rc<rl_gui::App>,
    Rc<Mutex<AppVm>>,
    Arc<AssetFakeDoor>,
    Arc<Mutex<rl_gui::vm::send::ReviewVm>>,
);

/// Seed the app with both card assets (a fungible + a unique) and open the
/// detail of `id`, through the production wiring (the same two calls
/// `main` makes beside the row tap).
fn setup_asset_send(id: &str) -> AssetSendSetup {
    setup_asset_send_with_form(id).0
}

/// [`setup_asset_send`] plus the plain send VM the wiring made (P6-X07:
/// `land_confirm` takes it).
fn setup_asset_send_with_form(id: &str) -> (AssetSendSetup, Arc<Mutex<rl_gui::vm::send::SendVm>>) {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    let pfp = aid("pfp");
    let mut v = vm.lock().expect("vm lock");
    // gui.toml's chain lands the same way in the app (address validation).
    v.set_gui_settings(Chain::Regtest, false);
    v.apply_assets(
        vec![
            bal(
                &gam,
                Some(meta("GAMMA", 2, false)),
                1_250_000_000,
                Vec::new(),
            ),
            bal(
                &pfp,
                Some(meta("PFP", 0, true)),
                10_100_000_000,
                vec![0, 100, 150, 151],
            ),
        ],
        HashMap::from([
            (gam.clone(), MetaSource::Verified),
            (pfp.clone(), MetaSource::Verified),
        ]),
    );
    drop(v);

    // The production bootstrap (src/main.rs): the real door stand-in and
    // the same wiring calls the running app makes, in main's order.
    let fake = Arc::new(AssetFakeDoor::default());
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door.clone(), Some(&vm));
    vm.lock().expect("vm lock").set_asset_review(review.clone());
    vm::assets::wire_asset_send(&app, &vm, &review, &door);

    vm.lock().expect("vm lock").open_asset_detail(id.to_owned());
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the row tap opened the detail screen"
    );
    flush();
    ((app, vm, fake, review), send_vm)
}

/// P6-X153: while the wallet's first scan runs the asset page's Send is
/// greyed too and says why; nothing is drafted.
#[test]
fn asset_send_says_why_it_is_off_while_the_first_scan_runs() {
    let say = "The wallet is still syncing. You can send once it is synced.";
    let gam = aid("gam");
    let (app, vm, fake, _review) = setup_asset_send(&gam);
    find(&app, "Address").set_accessible_value(REGTEST_ADDR);
    find(&app, "Amount (GAMMA)").set_accessible_value("2");
    flush();
    let on = || find(&app, "Send").accessible_enabled().unwrap_or(false);
    let box_shown = || {
        ElementHandle::find_by_accessible_label(app.as_ref(), say)
            .any(|e| e.accessible_role() == Some(AccessibleRole::Text))
    };
    let scan = |first: bool| {
        let mut v = vm.lock().expect("vm lock");
        v.set_first_scan_seam(Some(first));
        v.on_auto_lock_tick();
        drop(v);
        flush();
    };
    assert!(on());

    scan(true);
    assert!(!on(), "greyed");
    let send = find(&app, "Send");
    let (at, size) = (send.absolute_position(), send.size());
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(
                at.x + size.width / 2.0,
                at.y + size.height / 2.0,
            ),
        });
    for _ in 0..4 {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(200));
    }
    assert!(box_shown(), "the hover says why");
    crate::support::input::click_disabled(app.as_ref(), &find(&app, "Send"));
    flush();
    assert!(fake.reqs.lock().unwrap().is_empty(), "no draft");

    scan(false);
    assert!(on(), "on again");
    assert!(!box_shown());
}

/// An app built through the PRODUCTION wiring reaches the review sheet for
/// a fungible asset send (decision 2): address + amount in the asset's
/// decimals → the door fires with the right `AssetSendRequest` → the SAME
/// review sheet (route 10) with the asset output + the hidden future
/// expander (an asset spend can't be a future).
#[test]
fn production_wiring_reaches_the_review_sheet_for_an_asset_send() {
    let gam = aid("gam");
    let (app, vm, fake, review) = setup_asset_send(&gam);

    // The form is filled through the UI — the field edits reach the VM
    // through wire_asset_send's callbacks (the production path).
    find(&app, "Address").set_accessible_value(REGTEST_ADDR);
    find(&app, "Amount (GAMMA)").set_accessible_value("2");
    flush();
    assert!(
        find(&app, "Send").accessible_enabled().unwrap_or(false),
        "a complete valid form enables Send (verified asset)"
    );

    // The Send press: the real handler fires the door with the form's
    // request (2 GAMMA = 2 × 10^8 base units on Core's COIN grid; no
    // unique ids).
    find(&app, "Send").mock_single_click(PointerEventButton::Left);
    flush();
    let reqs = fake.reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].to,
        Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr")
    );
    assert_eq!(reqs[0].asset_id, gam, "the selected asset's id");
    assert_eq!(reqs[0].amount, 200_000_000, "2 GAMMA = 2 × 10^8 base units");
    assert!(reqs[0].unique_ids.is_empty(), "fungible: no unique ids");

    // The review VM holds the asset request (the plain-flow mutual
    // exclusivity: `set_asset_request` clears a plain request).
    {
        let r = review.lock().unwrap();
        assert!(r.is_asset(), "the sheet context is an asset draft");
        assert_eq!(r.asset_request().map(|q| q.amount), Some(200_000_000));
        assert!(r.request().is_none());
    }

    // The command-thread result lands on the result channel (the closure
    // the door captured), and the UI thread's pump opens the sheet — the
    // FULL production path: route 10, the SAME sheet + confirm path as the
    // send flow.
    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the draft result was applied"
    );
    flush();
    assert_eq!(
        app.get_route_mirror(),
        10,
        "the shared review sheet is open (route 10)"
    );
    let g = app.global::<rl_gui::SendReview>();
    assert!(g.get_sheet_open(), "the sheet is open");
    assert!(g.get_is_asset(), "the sheet knows it is an asset draft");
    assert!(!g.get_has_future(), "an asset draft is not a future");
    // The output: the address + the amount in the asset's decimals, the
    // asset NAME as unit (not "RTM").
    let model = g.get_output_rows();
    assert_eq!(model.row_count(), 1);
    let row = model.row_data(0).expect("the output row");
    assert_eq!(row.address.as_str(), REGTEST_ADDR);
    assert_eq!(
        row.amount.as_str(),
        "2",
        "the amount in the asset's decimals"
    );
    assert_eq!(row.unit.as_str(), "GAMMA", "the asset name as unit");
    // The "Make this a Future" expander hides (the rebuild path is
    // RTM-only).
    absent(&app, "Make this a Future");
}

// ── P6-X07 (findings 102 / 302): a refusal the sheet keeps stays on it ──────

/// Type a password on the open sheet and click "Confirm and send" (the fake
/// door records the draft the click sent).
fn confirm_asset_by_hand(app: &rl_gui::App, fake: &AssetFakeDoor) {
    let before = fake.confirm_ids.lock().unwrap().len();
    type_into(app, &find(app, "Password"), "s3cret-test-only");
    flush();
    click(app, &find(app, "Confirm and send"));
    flush();
    let ids = fake.confirm_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), before + 1, "the click confirmed");
    assert_eq!(ids.last(), Some(&DraftId(7)), "the sheet's draft");
}

/// An asset send's review sheet keeps a refusal the user answers on the
/// sheet (`send::keeps_sheet_open`: a wrong password, a wrong code, the
/// sending window closed): the route stays on the sheet with the error line,
/// the draft is the same one and Confirm works again. A success still lands
/// on Home. Main posted `ReviewSheetClosed` for every result, so the pump
/// moved a mistyped password to Home and the user had to start over.
#[test]
fn a_refusal_the_sheet_keeps_leaves_the_asset_sheet_open() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();

    // The sheet opens by hand: the detail's form typed, Send clicked, the
    // door's draft delivered through the pump.
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (GAMMA)"), "2");
    flush();
    click(app.as_ref(), &find(&app, "Send"));
    flush();
    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    let sheet = Screen::SendReview.discriminant();
    assert_eq!(app.get_route_mirror(), sheet, "the asset sheet is open");
    let depth = vm.lock().expect("vm lock").route_depth();
    let tx = vm.lock().expect("vm lock").results_sender();

    for refusal in [
        CoreError::WrongPassword,
        CoreError::SecondFactorWrong,
        CoreError::SpendingWindowClosed,
    ] {
        confirm_asset_by_hand(app.as_ref(), &fake);
        // The confirm's result lands the way the event loop delivers it
        // (`land_confirm` is the confirm closure's body), then the pump.
        rl_gui::vm::send::land_confirm(
            &app,
            &review,
            &send_vm,
            &door,
            Some(&tx),
            DraftId(7),
            Err(refusal.clone()),
        );
        // Only SpendingWindowClosed posts anything (`SpendWindowShut`).
        let _ = vm.lock().expect("vm lock").pump_results();
        flush();
        assert_eq!(
            app.get_route_mirror(),
            sheet,
            "{refusal:?}: the sheet stays (not Home)"
        );
        assert_eq!(
            vm.lock().expect("vm lock").route_depth(),
            depth,
            "{refusal:?}: the stack is unchanged"
        );
        {
            let r = review.lock().unwrap();
            assert_eq!(r.draft_id(), Some(DraftId(7)), "{refusal:?}: same draft");
            assert!(r.is_asset(), "{refusal:?}: still the asset sheet");
            assert!(r.can_confirm(), "{refusal:?}: Confirm works again");
        }
        let g = app.global::<rl_gui::SendReview>();
        assert!(g.get_sheet_open(), "{refusal:?}: the sheet is open");
        assert_eq!(
            g.get_confirm_error().as_str(),
            rl_gui::vm::send::confirm_error_message(&refusal),
            "{refusal:?}: the error line shows"
        );
    }

    // A success still ends on Home.
    confirm_asset_by_hand(app.as_ref(), &fake);
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Ok(Txid::of(&[7])),
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "a sent asset lands on Home"
    );
}

// ── P6-X21 (delta review a2 F1, a5 F3, a2 GPT F2): asset sends and the lock ──

/// Fill the detail's form (2 GAMMA) and click Send: the draft is in flight
/// (the form frozen), its result not delivered yet.
fn asset_send_pressed(app: &rl_gui::App, fake: &AssetFakeDoor) {
    type_into(app, &find(app, "Address"), REGTEST_ADDR);
    type_into(app, &find(app, "Amount (GAMMA)"), "2");
    flush();
    click(app, &find(app, "Send"));
    flush();
    assert_eq!(fake.reqs.lock().unwrap().len(), 1, "the draft went out");
}

/// Deliver the door's captured draft result the way the command thread
/// does (the closure posts `VmResult::AssetDraft`), then pump.
fn deliver_asset_draft(vm: &Rc<Mutex<AppVm>>, fake: &AssetFakeDoor, res: Result<Draft, CoreError>) {
    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(res);
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
}

fn asset_lock_screen(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, why: &str) {
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Lock, "{why}");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "{why} (the shown route)"
    );
}

/// P6-X54 (a5 Fable F2, T6b): an asset draft that lands after the user left
/// the asset detail (Escape: back on the Assets list) opens no review sheet
/// over the list (router AND shown route stay Assets); the draft is dropped
/// and the asset form unfreezes. Red before: SendReview over the list.
#[test]
fn an_asset_draft_that_lands_after_the_detail_is_left_opens_nothing() {
    let gam = aid("gam");
    let (app, vm, fake, review) = setup_asset_send(&gam);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::AssetDetail);
    asset_send_pressed(app.as_ref(), &fake);
    assert!(
        vm.lock().expect("vm lock").asset_send_in_flight(),
        "the asset draft is out"
    );
    vm.lock().expect("vm lock").escape();
    flush();
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::Assets,
        "Escape: back on the Assets list"
    );
    let depth = vm.lock().expect("vm lock").route_depth();

    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::Assets,
        "the late asset draft opens no sheet"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "the late asset draft opens no sheet (the shown route)"
    );
    assert_eq!(vm.lock().expect("vm lock").route_depth(), depth);
    assert_eq!(
        review.lock().unwrap().draft_id(),
        None,
        "the late draft is dropped"
    );
    assert!(
        !vm.lock().expect("vm lock").asset_send_in_flight(),
        "the asset form unfroze"
    );
}

/// a5 F3 + a2 GPT F2: an asset draft that lands after a lock opens no review
/// sheet over the lock screen (router AND shown route stay Lock); the draft
/// is dropped and the form unfreezes, so Send works after the unlock. A
/// failed draft goes its old way (no route, the form unfreezes). Red before
/// P6-X21: the `AssetDraft` arm pushed SendReview over the lock screen.
#[test]
fn an_asset_draft_that_lands_after_a_lock_keeps_the_lock_screen() {
    let gam = aid("gam");
    let (app, vm, fake, review) = setup_asset_send(&gam);
    asset_send_pressed(app.as_ref(), &fake);
    vm.lock().expect("vm lock").lock_pressed();
    asset_lock_screen(app.as_ref(), &vm, "the lock screen");
    let depth = vm.lock().expect("vm lock").route_depth();

    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    asset_lock_screen(
        app.as_ref(),
        &vm,
        "a late asset draft keeps the lock screen",
    );
    assert_eq!(
        vm.lock().expect("vm lock").route_depth(),
        depth,
        "nothing pushed on the lock screen"
    );
    {
        let r = review.lock().unwrap();
        assert_eq!(r.draft_id(), None, "the late draft is dropped");
        assert!(!r.is_asset(), "no asset sheet waits behind the lock");
    }
    // Any later pump keeps the lock screen.
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(vm::VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply::off(),
    })
    .expect("queues");
    assert!(vm.lock().expect("vm lock").pump_results());
    asset_lock_screen(app.as_ref(), &vm, "a later pump keeps the lock screen");

    tx.send(vm::VmResult::Unlock(Ok(()))).expect("queues");
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the unlock returns to the asset detail"
    );
    assert!(
        find(&app, "Send").accessible_enabled().unwrap_or(false),
        "the form unfroze: Send works again"
    );

    // A failed draft after a lock still toasts and unfreezes (no route).
    asset_send_pressed_again(app.as_ref(), &fake);
    // Unlocked now: the lock button asks the (node-less) Core to lock,
    // which answers `VmResult::Lock`.
    vm.lock().expect("vm lock").lock_pressed();
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    asset_lock_screen(app.as_ref(), &vm, "locked again");
    deliver_asset_draft(&vm, &fake, Err(CoreError::WalletLocked));
    asset_lock_screen(
        app.as_ref(),
        &vm,
        "a failed late draft keeps the lock screen",
    );
    assert!(
        !app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "a failed draft unfreezes the form as before"
    );
}

/// The second Send press of a test (the form is still filled).
fn asset_send_pressed_again(app: &rl_gui::App, fake: &AssetFakeDoor) {
    let before = fake.reqs.lock().unwrap().len();
    click(app, &find(app, "Send"));
    flush();
    assert_eq!(
        fake.reqs.lock().unwrap().len(),
        before + 1,
        "the draft went out"
    );
}

/// a2 F1 on the asset path: Confirm, lock, unlock before the broadcast
/// answers. The asset sheet is gone, so its busy Confirm no longer guards
/// the send: the detail's Send must stay off until the result lands (Core
/// holds the first send's inputs; a second Send would pay again). Red
/// before P6-X21: the form had unfrozen when the sheet opened, so Send was
/// back on the filled form after the unlock.
#[test]
fn a_lock_while_an_asset_send_broadcasts_keeps_send_off_until_it_lands() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    asset_send_pressed(app.as_ref(), &fake);
    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the asset sheet is open"
    );
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert!(review.lock().unwrap().confirming(), "the broadcast runs");

    vm.lock().expect("vm lock").lock_pressed();
    asset_lock_screen(app.as_ref(), &vm, "the lock screen");
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(vm::VmResult::Unlock(Ok(()))).expect("queues");
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "back on the asset detail"
    );
    assert!(
        !find(&app, "Send").accessible_enabled().unwrap_or(false),
        "Send stays off while the asset send is still being sent"
    );
    assert_eq!(fake.confirm_ids.lock().unwrap().len(), 1, "one confirm");

    // The broadcast answers: Home, and the form unfreezes.
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Ok(Txid::of(&[8])),
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the sent asset lands on Home"
    );
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    assert!(
        !app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "the form is free again"
    );
}

/// A plain draft `Core::draft_send` would hand back (one 2 RTM output).
fn plain_draft(id: u64) -> Draft {
    let to = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(id),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00],
            address: Some(to),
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
    }
}

/// Leave for the plain Send form (the top strip's Home, then Home's Send
/// button), fill it and click Next: the plain draft is out. The fake door
/// keeps no callback for it; a test lands it with [`land_plain`] and the
/// send count this returns (what the Next closure keeps for its hop).
fn plain_next_pressed(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    send_vm: &Arc<Mutex<rl_gui::vm::send::SendVm>>,
) -> u64 {
    plain_next_pressed_for(app, vm, send_vm, "1")
}

/// [`plain_next_pressed`] for `amount` RTM.
fn plain_next_pressed_for(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    send_vm: &Arc<Mutex<rl_gui::vm::send::SendVm>>,
    amount: &str,
) -> u64 {
    vm.lock().expect("vm lock").home_pressed();
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant(), "Home");
    let button = ElementHandle::find_by_accessible_label(app.as_ref(), "Send")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("Home's Send button");
    click(app.as_ref(), &button);
    flush();
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(vm::VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply::off(),
    })
    .expect("queues");
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "the Send form"
    );
    {
        let mut sg = send_vm.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        rl_gui::vm::send::sync(app, &mut sg);
    }
    type_into(app.as_ref(), &find(app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(app, "Amount (RTM)"), amount);
    flush();
    click(app.as_ref(), &find(app, "Next"));
    flush();
    let sg = send_vm.lock().unwrap();
    assert!(sg.draft_in_flight(), "the plain draft is out");
    sg.send_epoch()
}

/// Deliver a plain draft's result the way the event loop would (the body of
/// the Next closure's hop, with the send count `asked` its Next read), then
/// pump. Returns whether the sheet took it.
fn land_plain(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    send_vm: &Arc<Mutex<rl_gui::vm::send::SendVm>>,
    review: &Arc<Mutex<rl_gui::vm::send::ReviewVm>>,
    asked: u64,
    res: Result<Draft, CoreError>,
) -> bool {
    let tx = vm.lock().expect("vm lock").results_sender();
    let applied = rl_gui::vm::send::land_plain_draft(app, send_vm, review, Some(&tx), asked, res);
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    applied
}

/// P6-X31 (fix-check a2 GPT F2) + P6-X31-R (C2): an asset draft still out
/// when a lock leaves a PLAIN send's sheet mid-broadcast. It lands behind
/// the lock screen (`late`: a draft, which is dropped, or the usual
/// `WalletLocked` failure), and the asset form stays frozen with the plain
/// form until that send's result lands (Core holds its inputs).
fn late_asset_draft_while_a_plain_send_is_out(late: fn(&str) -> Result<Draft, CoreError>) {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    // 1. The detail's Send: the asset draft goes out and stays out.
    asset_send_pressed(app.as_ref(), &fake);
    let asset_done = fake.done.lock().unwrap().take().expect("captured");

    // 2. A plain send: the form's Next, its draft lands, the sheet opens,
    //    and its Confirm goes out.
    let asked = plain_next_pressed(&app, &vm, &send_vm);
    assert!(
        land_plain(&app, &vm, &send_vm, &review, asked, Ok(plain_draft(7))),
        "the plain sheet takes its draft"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the plain sheet is open"
    );
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert!(review.lock().unwrap().confirming(), "the broadcast runs");

    // 3. The lock, then the asset draft's result lands behind it.
    vm.lock().expect("vm lock").lock_pressed();
    asset_lock_screen(app.as_ref(), &vm, "the lock screen");
    asset_done(late(&gam));
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    asset_lock_screen(app.as_ref(), &vm, "the late asset result opens nothing");

    // 4. The unlock: both forms stay frozen while the plain send is out.
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(vm::VmResult::Unlock(Ok(()))).expect("queues");
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "back on the Send form"
    );
    assert!(
        send_vm.lock().unwrap().draft_in_flight(),
        "the plain form stays frozen"
    );
    assert!(
        !find(&app, "Next").accessible_enabled().unwrap_or(false),
        "Next stays off while the plain send is out"
    );
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    assert!(
        !find(&app, "Send").accessible_enabled().unwrap_or(false),
        "the asset form's Send stays off while the plain send is out"
    );
    assert!(
        app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "the asset form stays frozen"
    );

    // 5. The plain send lands: both forms are free.
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Ok(Txid::of(&[3])),
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the send lands on Home"
    );
    assert!(
        !send_vm.lock().unwrap().draft_in_flight(),
        "the plain form is free"
    );
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    assert!(
        !app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "the asset form is free"
    );
}

/// The late result is a draft. Red before P6-X31: the dropped draft unfroze
/// the asset form, so Send was on after the unlock while the first payment
/// was still being sent.
#[test]
fn a_late_asset_draft_keeps_the_forms_frozen_while_a_plain_send_is_out() {
    late_asset_draft_while_a_plain_send_is_out(|gam| {
        Ok(asset_draft(gam, false, None, 200_000_000))
    });
}

/// P6-X31-R (C2): the late result is a failure (a draft that runs after
/// `Core::lock` answers `WalletLocked`, so this is the usual one). Red
/// without the fix: the failure path unfroze the asset form.
#[test]
fn a_failed_late_asset_draft_keeps_the_forms_frozen_while_a_plain_send_is_out() {
    late_asset_draft_while_a_plain_send_is_out(|_| Err(CoreError::WalletLocked));
}

// ── P6-X31-R (C1): a late draft never lands on a sheet that did not ask ─────

/// An asset Send whose draft stays out, then a plain Next whose draft lands
/// and whose Confirm goes out (draft 7), then the asset draft (8) lands.
/// Returns the setup and the stack depth before the late draft.
#[allow(clippy::type_complexity)]
fn late_asset_draft_during_a_plain_confirm()
-> (AssetSendSetup, Arc<Mutex<rl_gui::vm::send::SendVm>>, usize) {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    asset_send_pressed(app.as_ref(), &fake);
    let asset_done = fake.done.lock().unwrap().take().expect("captured");

    let asked = plain_next_pressed(&app, &vm, &send_vm);
    assert!(
        !review.lock().unwrap().is_asset(),
        "Next took the sheet for the plain send"
    );
    assert!(land_plain(
        &app,
        &vm,
        &send_vm,
        &review,
        asked,
        Ok(plain_draft(7))
    ));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the plain sheet is open"
    );
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert!(review.lock().unwrap().confirming(), "the broadcast runs");
    let depth = vm.lock().expect("vm lock").route_depth();

    let late = Draft {
        id: DraftId(8),
        ..asset_draft(&gam, false, None, 200_000_000)
    };
    asset_done(Ok(late));
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    ((app, vm, fake, review), send_vm, depth)
}

/// C1 (X31-N1): an asset draft that lands while a PLAIN send's Confirm is
/// out is dropped. The sheet keeps the sending draft and stays busy, no
/// second sheet route is pushed, and only the asset form's own guard ends.
/// Red without the fix: route 10 was pushed again, the sheet held draft 8
/// (raw base units under "Review send") and Confirm was back on.
#[test]
fn a_late_asset_draft_during_a_plain_confirm_is_dropped() {
    let ((app, vm, _fake, review), send_vm, depth) = late_asset_draft_during_a_plain_confirm();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sending sheet stays"
    );
    assert_eq!(
        vm.lock().expect("vm lock").route_depth(),
        depth,
        "no second sheet route"
    );
    {
        let r = review.lock().unwrap();
        assert_eq!(r.draft_id(), Some(DraftId(7)), "the sheet keeps its draft");
        assert!(r.confirming(), "the send is still busy");
        assert!(!r.is_asset(), "still the plain sheet");
    }
    assert!(
        app.global::<rl_gui::SendReview>().get_confirming(),
        "Confirm still shows Sending…"
    );
    assert!(
        send_vm.lock().unwrap().draft_in_flight(),
        "the plain form stays busy behind its sheet"
    );
    // P6-X31-d1 (C3): the guard itself. The detail's `send-busy` is
    // written only while the detail is shown, and the sheet is on top here.
    assert!(
        !vm.lock().expect("vm lock").asset_send_in_flight(),
        "the dropped draft ends the asset form's own guard"
    );
}

/// P6-X31-d1 (C1): two Next drafts from one form. Next A (1 RTM) stays out;
/// an asset Send's sheet is opened and cancelled, and that cleanup frees
/// the plain form; the user changes the amount and presses Next again (B,
/// 3 RTM). A lands first. It is not the draft the user asked for last: no
/// sheet opens, nothing is put on the sheet, and the form stays busy for
/// B. Then B lands and the sheet shows B. Red without the send-count check
/// in `land_plain_draft`: A (draft 7, the old amount and recipient) opened
/// the sheet with Confirm on, while the form showed 3 RTM.
#[test]
fn an_older_plain_draft_never_lands_after_a_second_next() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    // Next A: its draft stays out.
    let asked_a = plain_next_pressed(&app, &vm, &send_vm);

    // An asset Send, its sheet, Cancel.
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    asset_send_pressed(app.as_ref(), &fake);
    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the asset sheet is open"
    );
    click(app.as_ref(), &find(&app, "Cancel"));
    flush();
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "back on the asset detail"
    );
    assert!(
        !send_vm.lock().unwrap().draft_in_flight(),
        "the sheet's cleanup freed the plain form with draft A still out"
    );

    // The edit and Next B.
    let asked_b = plain_next_pressed_for(&app, &vm, &send_vm, "3");
    assert_eq!(send_vm.lock().unwrap().amount(), "3", "the form asks for 3");
    assert_ne!(asked_a, asked_b, "a later send");

    // A lands: dropped.
    assert!(
        !land_plain(&app, &vm, &send_vm, &review, asked_a, Ok(plain_draft(7))),
        "the older draft opens no sheet"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "still the Send form"
    );
    assert!(
        !review.lock().unwrap().has_draft(),
        "nothing is on the sheet"
    );
    {
        // The Next press writes nothing to the form; the next sync does.
        let mut sg = send_vm.lock().unwrap();
        assert!(sg.draft_in_flight(), "the form stays busy: draft B is out");
        rl_gui::vm::send::sync(&app, &mut sg);
    }
    flush();
    assert!(
        !find(&app, "Next").accessible_enabled().unwrap_or(false),
        "Next stays off"
    );

    // B lands: the sheet shows B.
    assert!(
        land_plain(&app, &vm, &send_vm, &review, asked_b, Ok(plain_draft(8))),
        "the draft asked for last lands"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet is open"
    );
    assert_eq!(
        review.lock().unwrap().draft_id(),
        Some(DraftId(8)),
        "on draft B"
    );
}

/// P6-X47 (P6-X31-d2 C1, left-open a): Next A (1 RTM) stays out; an asset
/// Send's sheet is opened and cancelled, and the user presses no second
/// Next. A lands: it is older than the asset send (the asset Send press
/// moved the plain form's send count on), so it is dropped — no sheet opens
/// over the asset detail and nothing is put on the sheet. The press also
/// ended the plain form's draft guard. Red without the press's count move:
/// A still matched its count, the Cancel had cleared the sheet's asset
/// context, so `apply_plain_draft` took A and the plain sheet opened
/// unasked (old amount, no request behind it).
#[test]
fn a_plain_draft_out_before_an_asset_send_never_opens_the_sheet() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    // Next A: its draft stays out.
    let asked_a = plain_next_pressed(&app, &vm, &send_vm);

    // An asset Send: a later send than A.
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    asset_send_pressed(app.as_ref(), &fake);
    // Its sheet, Cancel.
    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the asset sheet is open"
    );
    click(app.as_ref(), &find(&app, "Cancel"));
    flush();
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "back on the asset detail"
    );

    // A lands: dropped.
    assert!(
        !land_plain(&app, &vm, &send_vm, &review, asked_a, Ok(plain_draft(7))),
        "the older draft opens no sheet"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "still the asset detail"
    );
    assert!(
        !review.lock().unwrap().has_draft(),
        "nothing is on the sheet"
    );
    let sg = send_vm.lock().unwrap();
    assert_ne!(
        sg.send_epoch(),
        asked_a,
        "the asset Send moved the count on"
    );
    assert!(!sg.draft_in_flight(), "the plain form is free");
}

/// P6-X31-d1 (C2), the asset twin: an asset Send whose draft X stays out; a
/// plain send is confirmed and its sheet left by Home; the plain send
/// lands. The asset form stays frozen, because X is still out: freed here,
/// a second asset Send (another asset) would record its context and X
/// would land on that sheet under the wrong name and decimals. Then X
/// lands: it is dropped (no sheet asked for it any more) and the form is
/// free. Red without `asset_draft_out` in `confirm_landed`: Send was back
/// on as soon as the plain send landed.
#[test]
fn a_left_plain_send_never_frees_an_asset_form_whose_draft_is_out() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    // The asset Send: draft X goes out and stays out.
    asset_send_pressed(app.as_ref(), &fake);
    let asset_done = fake.done.lock().unwrap().take().expect("captured");

    // A plain send: Next, the sheet, Confirm, then Home while it sends.
    let asked = plain_next_pressed(&app, &vm, &send_vm);
    assert!(
        land_plain(&app, &vm, &send_vm, &review, asked, Ok(plain_draft(7))),
        "the plain sheet takes its draft"
    );
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert!(review.lock().unwrap().confirming(), "the broadcast runs");
    vm.lock().expect("vm lock").home_pressed();
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant(), "Home");

    // The plain send lands.
    let tx = vm.lock().expect("vm lock").results_sender();
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Ok(Txid::of(&[4])),
    );
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert!(
        !send_vm.lock().unwrap().draft_in_flight(),
        "the plain form is free"
    );
    assert!(
        vm.lock().expect("vm lock").asset_send_in_flight(),
        "the asset form stays frozen: its own draft is still out"
    );
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    assert!(
        !find(&app, "Send").accessible_enabled().unwrap_or(false),
        "the asset form's Send stays off"
    );
    assert!(
        app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "the asset form shows busy"
    );

    // X lands: dropped, and the form is free.
    asset_done(Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the late draft opens no sheet"
    );
    assert!(
        !review.lock().unwrap().has_draft(),
        "nothing is on the sheet"
    );
    assert!(
        !vm.lock().expect("vm lock").asset_send_in_flight(),
        "its own result frees the asset form"
    );
    assert!(
        !app.global::<rl_gui::AssetDetail>().get_send_busy(),
        "Send is no longer busy"
    );
}

/// C1, the signing case: the first send answers "Wrong password" after the
/// late asset draft. The retyped password signs the draft the user
/// reviewed (7), never the late one (8). Red without the fix: the sheet
/// held draft 8 by then, so the second Confirm sent 8.
#[test]
fn a_wrong_password_retype_after_a_late_draft_never_signs_the_late_draft() {
    let ((app, vm, fake, review), send_vm, _depth) = late_asset_draft_during_a_plain_confirm();
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    let tx = vm.lock().expect("vm lock").results_sender();
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Err(CoreError::WrongPassword),
    );
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet stays for the retype"
    );
    assert_eq!(
        app.global::<rl_gui::SendReview>()
            .get_confirm_error()
            .as_str(),
        rl_gui::vm::send::confirm_error_message(&CoreError::WrongPassword),
    );
    // The retype (the helper asserts the click sent draft 7).
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert_eq!(
        fake.confirm_ids.lock().unwrap().as_slice(),
        [DraftId(7), DraftId(7)],
        "both confirms signed the reviewed draft"
    );
}

/// C1, the other way round: a plain Next whose draft stays out, then an
/// asset send whose Confirm goes out, then the plain draft (9) lands. It is
/// dropped: no `SendSheetOpen`, the asset sheet keeps its draft and stays
/// busy, and the plain form's own guard ends. A "Wrong password" for the
/// asset send then has the retype sign the asset draft. Red without the
/// fix: the sheet held draft 9 with Confirm on, and the retype sent 9.
#[test]
fn a_late_plain_draft_during_an_asset_confirm_is_dropped() {
    let gam = aid("gam");
    let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
    let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
    let asked = plain_next_pressed(&app, &vm, &send_vm);

    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    asset_send_pressed(app.as_ref(), &fake);
    deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the asset sheet is open"
    );
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert!(review.lock().unwrap().confirming(), "the broadcast runs");
    let depth = vm.lock().expect("vm lock").route_depth();

    assert!(
        !land_plain(&app, &vm, &send_vm, &review, asked, Ok(plain_draft(9))),
        "the late plain draft is dropped"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sending sheet stays"
    );
    assert_eq!(
        vm.lock().expect("vm lock").route_depth(),
        depth,
        "no second sheet route"
    );
    {
        let r = review.lock().unwrap();
        assert_eq!(r.draft_id(), Some(DraftId(7)), "the sheet keeps its draft");
        assert!(r.confirming(), "the send is still busy");
        assert!(r.is_asset(), "still the asset sheet");
    }
    assert!(
        !send_vm.lock().unwrap().draft_in_flight(),
        "the dropped draft ends the plain form's own guard"
    );

    let tx = vm.lock().expect("vm lock").results_sender();
    rl_gui::vm::send::land_confirm(
        &app,
        &review,
        &send_vm,
        &door,
        Some(&tx),
        DraftId(7),
        Err(CoreError::WrongPassword),
    );
    let _ = vm.lock().expect("vm lock").pump_results();
    flush();
    confirm_asset_by_hand(app.as_ref(), &fake);
    assert_eq!(
        fake.confirm_ids.lock().unwrap().as_slice(),
        [DraftId(7), DraftId(7)],
        "the retype signed the asset draft the user reviewed"
    );
}

/// C2, the plain form: a plain draft still out when an asset send's sheet
/// is left mid-broadcast (the top strip's Home). Its late result, a failure
/// or a draft, opens nothing and leaves the plain form frozen until the
/// asset send lands. Red without the fix: the failure ended the plain
/// form's guard (Next was back on beside the send Core still held), and
/// the draft opened a sheet with Confirm on.
fn late_plain_draft_while_an_asset_send_is_out(late_ok: bool) {
    {
        let gam = aid("gam");
        let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
        let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
        let asked = plain_next_pressed(&app, &vm, &send_vm);
        vm.lock().expect("vm lock").open_asset_detail(gam.clone());
        flush();
        asset_send_pressed(app.as_ref(), &fake);
        deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
        confirm_asset_by_hand(app.as_ref(), &fake);

        // The sheet is left while the asset send broadcasts.
        vm.lock().expect("vm lock").home_pressed();
        let _ = vm.lock().expect("vm lock").pump_results();
        flush();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Home.discriminant(),
            "{late_ok}: Home"
        );
        assert!(
            send_vm.lock().unwrap().draft_in_flight(),
            "{late_ok}: frozen while the asset send is out"
        );

        let late = if late_ok {
            Ok(plain_draft(9))
        } else {
            Err(CoreError::WalletLocked)
        };
        assert!(
            !land_plain(&app, &vm, &send_vm, &review, asked, late),
            "{late_ok}: the late plain result opens no sheet"
        );
        assert_eq!(
            app.get_route_mirror(),
            Screen::Home.discriminant(),
            "{late_ok}: still Home"
        );
        assert!(
            !review.lock().unwrap().has_draft(),
            "{late_ok}: no draft waits on the sheet"
        );
        assert!(
            send_vm.lock().unwrap().draft_in_flight(),
            "{late_ok}: the plain form stays frozen"
        );

        let tx = vm.lock().expect("vm lock").results_sender();
        rl_gui::vm::send::land_confirm(
            &app,
            &review,
            &send_vm,
            &door,
            Some(&tx),
            DraftId(7),
            Ok(Txid::of(&[2])),
        );
        let _ = vm.lock().expect("vm lock").pump_results();
        flush();
        assert!(
            !send_vm.lock().unwrap().draft_in_flight(),
            "{late_ok}: the landed send frees the plain form"
        );
    }
}

/// The late plain result is a failure (the usual one after a lock).
#[test]
fn a_failed_late_plain_draft_keeps_the_forms_frozen_while_an_asset_send_is_out() {
    late_plain_draft_while_an_asset_send_is_out(false);
}

/// The late plain result is a draft: no sheet opens over it.
#[test]
fn a_late_plain_draft_keeps_the_forms_frozen_while_an_asset_send_is_out() {
    late_plain_draft_while_an_asset_send_is_out(true);
}

/// a2 GPT F2 (judged: rejected): an asset confirm that lands while the lock
/// screen is up goes through the production closure (`land_confirm` with
/// the results channel). The closure writes no route, so the shown screen
/// stays Lock before the pump and after it, for a success and for a refusal
/// that closes the sheet. The success's Home + "Sent" toast wait for the
/// unlock (P6-X04's `sent_while_locked`).
#[test]
fn an_asset_send_that_lands_while_locked_keeps_the_lock_screen() {
    asset_confirm_lands_while_locked(Ok(Txid::of(&[6])));
}

/// a2 GPT F2, the refusal half: a broadcast refusal that closes the sheet.
#[test]
fn an_asset_refusal_that_lands_while_locked_keeps_the_lock_screen() {
    asset_confirm_lands_while_locked(Err(CoreError::BroadcastRejected {
        reason: "bad-txns-inputs-missingorspent".into(),
        fee: false,
    }));
}

/// One Slint platform per test thread, so one setup per test.
fn asset_confirm_lands_while_locked(res: Result<Txid, CoreError>) {
    let gam = aid("gam");
    {
        let ((app, vm, fake, review), send_vm) = setup_asset_send_with_form(&gam);
        let door: Arc<dyn rl_gui::vm::send::ReviewDoor> = fake.clone();
        asset_send_pressed(app.as_ref(), &fake);
        deliver_asset_draft(&vm, &fake, Ok(asset_draft(&gam, false, None, 200_000_000)));
        confirm_asset_by_hand(app.as_ref(), &fake);
        vm.lock().expect("vm lock").lock_pressed();
        asset_lock_screen(app.as_ref(), &vm, "the lock screen");
        let ok = res.is_ok();

        let tx = vm.lock().expect("vm lock").results_sender();
        rl_gui::vm::send::land_confirm(&app, &review, &send_vm, &door, Some(&tx), DraftId(7), res);
        flush();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Lock.discriminant(),
            "ok={ok}: the closure writes no route"
        );
        assert!(vm.lock().expect("vm lock").pump_results());
        flush();
        asset_lock_screen(
            app.as_ref(),
            &vm,
            &format!("ok={ok}: the pump keeps the lock screen"),
        );

        tx.send(vm::VmResult::Unlock(Ok(()))).expect("queues");
        assert!(vm.lock().expect("vm lock").pump_results());
        flush();
        let after = if ok {
            Screen::Home
        } else {
            Screen::AssetDetail
        };
        assert_eq!(
            app.get_route_mirror(),
            after.discriminant(),
            "ok={ok}: the unlock lands where the send left off"
        );
        vm.lock().expect("vm lock").open_asset_detail(gam.clone());
        flush();
        assert!(
            !app.global::<rl_gui::AssetDetail>().get_send_busy(),
            "ok={ok}: the landed send freed the form"
        );
    }
}

/// A UNIQUE asset send (decision 2): the chosen ids are expanded from the
/// held `[start, end)` ranges into `AssetSendRequest.unique_ids` (each held
/// exactly once), `amount` = N × ASSET_UNIT; the sheet shows the run
/// (`#0–#1`) with unit "NFT".
#[test]
fn unique_asset_expands_the_chosen_ids_for_the_request() {
    let pfp = aid("pfp");
    let (app, vm, fake, _review) = setup_asset_send(&pfp);

    // Held: [0, 100, 150, 151] → the ranges #0–#99, #150. "0-1, 150" picks
    // #0, #1 and #150.
    find(&app, "Address").set_accessible_value(REGTEST_ADDR);
    find(&app, "Unique IDs").set_accessible_value("0-1, 150");
    flush();
    assert!(
        find(&app, "Send").accessible_enabled().unwrap_or(false),
        "a complete valid form enables Send (verified unique asset)"
    );

    find(&app, "Send").mock_single_click(PointerEventButton::Left);
    flush();
    let reqs = fake.reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(reqs[0].asset_id, pfp);
    assert_eq!(
        reqs[0].unique_ids,
        vec![0, 1, 150],
        "the selection expands to the held ids (sorted, each once)"
    );
    assert_eq!(
        reqs[0].amount,
        3 * rl_gui::vm::assets::ASSET_UNIT,
        "3 ids × ASSET_UNIT"
    );

    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(Ok(asset_draft_runs(&pfp, &[(0, 2), (150, 1)])));
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the draft result was applied"
    );
    flush();
    assert_eq!(
        app.get_route_mirror(),
        10,
        "the shared review sheet is open"
    );
    let g = app.global::<rl_gui::SendReview>();
    assert!(g.get_is_asset());
    let model = g.get_output_rows();
    assert_eq!(
        model.row_count(),
        2,
        "one row per contiguous run (Core's shape)"
    );
    let row = model.row_data(0).expect("the first run");
    // P5-FX-008 (031 item 1): the row NAMES the asset — "PFP #0–#1
    // (2 NFTs)" (the unit is empty; the name rides in the amount).
    assert_eq!(
        row.amount.as_str(),
        "PFP #0–#1 (2 NFTs)",
        "the run named after its asset"
    );
    assert_eq!(row.unit.as_str(), "");
    let row = model.row_data(1).expect("the second run");
    assert_eq!(
        row.amount.as_str(),
        "PFP #150",
        "a lone id named after its asset"
    );
    assert_eq!(row.unit.as_str(), "");
    absent(&app, "Make this a Future");
}

/// An id NOT held (or listed twice) is a form error: Send stays disabled,
/// the error line does the talking (the error path of the send form).
#[test]
fn unique_selection_that_is_not_held_blocks_send() {
    let pfp = aid("pfp");
    let (app, _vm, fake, _review) = setup_asset_send(&pfp);

    find(&app, "Address").set_accessible_value(REGTEST_ADDR);
    find(&app, "Unique IDs").set_accessible_value("999");
    flush();
    let g = app.global::<rl_gui::AssetDetail>();
    assert_eq!(
        g.get_unique_error().as_str(),
        "#999 is not held",
        "the held-range check errors"
    );
    assert!(
        !find(&app, "Send").accessible_enabled().unwrap_or(true),
        "Send stays disabled on a form error"
    );
    assert!(
        fake.reqs.lock().unwrap().is_empty(),
        "no draft request leaves the app on a form error"
    );
}

/// PLAN §6.8 (Fable 041): an UNVERIFIED asset can't start an asset send —
/// the form does not render at all and the Send button stays disabled
/// (the P5-A4-1 badge state, carried into the send flow).
#[test]
fn unverified_asset_cannot_start_an_asset_send() {
    let (app, vm) = app_on_assets();
    let id = aid("a1b2");
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
        v.apply_assets(vec![bal(&id, None, 12_000_000, Vec::new())], HashMap::new());
        v.open_asset_detail(id.clone());
    }
    flush();
    assert_eq!(app.get_route_mirror(), Screen::AssetDetail.discriminant());
    let d = detail(&app);
    assert!(d.0, "the asset is selected");
    assert!(!d.3, "sending stays disabled until verified (PLAN §6.8)");
    // No form, no Send press: the door never sees a request.
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Address")
            .next()
            .is_none(),
        "no address field for an unverified asset"
    );
    assert!(
        !find(&app, "Send").accessible_enabled().unwrap_or(true),
        "the Send button is disabled"
    );
}

// ── the IPFS preview (P5-A4-2, Fable 042) ─────────────────────────────────

/// The detail screen's preview state word as displayed.
fn pstate(app: &rl_gui::App) -> String {
    app.global::<rl_gui::AssetDetail>()
        .get_preview_state()
        .as_str()
        .to_owned()
}

/// The fake `Core` preview door (the card's "fake Core" pattern): records
/// each `asset_preview` fetch and captures its `on_done` (the test invokes
/// it with a chosen [`rl_gui::vm::assets::PreviewOutcome`], exactly what the
/// command thread does in production) and the consent `enable_previews` call.
type PreviewDone =
    Mutex<Option<Box<dyn FnOnce(rl_gui::vm::assets::PreviewOutcome) + Send + 'static>>>;
type EnableDone = Mutex<Option<Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>>>;
type ResolveDone =
    Mutex<Option<Box<dyn FnOnce(rl_gui::vm::assets::ResolveOutcome) + Send + 'static>>>;

#[derive(Default)]
struct PreviewFakeDoor {
    /// Each `asset_preview` fetch's asset id, in order.
    ids: Mutex<Vec<String>>,
    /// Whether the consent "Allow previews" persisted `ipfs_previews = on`.
    enabled: std::sync::atomic::AtomicBool,
    /// The captured `asset_preview` completion (one in flight at a time).
    preview_done: PreviewDone,
    /// The captured `enable_previews` completion.
    enable_done: EnableDone,
    /// Each user-requested resolve's asset id, in order (P5-FX-024b) —
    /// a Cancel path must never push one.
    resolve_ids: Mutex<Vec<String>>,
    /// The captured `resolve_asset` completion (one in flight at a time).
    resolve_done: ResolveDone,
}

impl rl_gui::vm::assets::PreviewDoor for PreviewFakeDoor {
    fn enable_previews(&self, on_done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>) {
        self.enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.enable_done.lock().unwrap() = Some(on_done);
    }

    fn asset_preview(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(rl_gui::vm::assets::PreviewOutcome) + Send + 'static>,
    ) {
        self.ids.lock().unwrap().push(asset_id);
        *self.preview_done.lock().unwrap() = Some(on_done);
    }

    fn resolve_asset(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(rl_gui::vm::assets::ResolveOutcome) + Send + 'static>,
    ) {
        self.resolve_ids.lock().unwrap().push(asset_id);
        *self.resolve_done.lock().unwrap() = Some(on_done);
    }
}

/// A solid `w`×`h` RGBA8 buffer (all pixels `px`) — a preview image the VM
/// would hand back decoded.
fn rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        out.extend_from_slice(&px);
    }
    out
}

/// The app on an asset's detail with the PRODUCTION preview wiring: the fake
/// door is bound and `wire_asset_preview` runs (the same two calls `main`
/// makes), and the row tap opens the detail (which fires the first fetch).
type PreviewSetup = (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Arc<PreviewFakeDoor>);

fn setup_preview(id: &str) -> PreviewSetup {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
        v.apply_assets(
            vec![bal(
                &gam,
                Some(meta("GAMMA", 2, false)),
                1_250_000_000,
                Vec::new(),
            )],
            HashMap::from([(gam.clone(), MetaSource::Verified)]),
        );
    }
    let fake = Arc::new(PreviewFakeDoor::default());
    let door: Arc<dyn rl_gui::vm::assets::PreviewDoor> = fake.clone();
    vm.lock().expect("vm lock").set_preview_door(door.clone());
    vm::assets::wire_asset_preview(&app, &vm, &door);
    vm.lock().expect("vm lock").open_asset_detail(id.to_owned());
    flush();
    (app, vm, fake)
}

/// Drive the in-flight fetch to the consent sheet (`ask`, the default).
fn to_consent(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, fake: &Arc<PreviewFakeDoor>) {
    fake.preview_done
        .lock()
        .unwrap()
        .take()
        .expect("the row tap fired the first fetch")(
        rl_gui::vm::assets::PreviewOutcome::NeedsConsent {
            gateway: "https://ipfs.io".into(),
        },
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(pstate(app), "consent", "the consent sheet is up");
}

/// The default (`ask`) mode: opening the detail loads, then shows the consent
/// sheet naming the gateway; "Not now" dismisses it and it does not re-pop.
#[test]
fn preview_ask_shows_the_consent_sheet_and_not_now_dismisses() {
    let gam = aid("gam");
    let (app, vm, fake) = setup_preview(&gam);
    assert_eq!(pstate(&app), "loading", "a fetch is in flight");
    find(&app, "Loading preview");
    to_consent(&app, &vm, &fake);
    assert_eq!(
        app.global::<rl_gui::AssetDetail>()
            .get_preview_gateway()
            .as_str(),
        "https://ipfs.io",
        "the consent names the configured gateway"
    );
    find(&app, "Load preview");
    find(&app, "Allow previews");
    find(&app, "Not now");

    find(&app, "Not now").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(pstate(&app), "", "Not now dismisses the sheet");
    absent(&app, "Load preview");
    // Re-tapping the row does NOT re-pop the first-open sheet this session.
    let before = fake.ids.lock().unwrap().len();
    vm.lock().expect("vm lock").open_asset_detail(gam.clone());
    flush();
    assert_eq!(
        fake.ids.lock().unwrap().len(),
        before,
        "no re-fetch after Not now"
    );
    assert_eq!(pstate(&app), "", "the sheet stays down");
}

/// "Allow previews" persists `ipfs_previews = on` (through the door) and
/// re-fetches; the decoded image (RGBA8, off-thread — pattern 18) renders.
#[test]
fn preview_allow_persists_on_and_shows_the_image() {
    let gam = aid("gam");
    let (app, vm, fake) = setup_preview(&gam);
    to_consent(&app, &vm, &fake);

    find(&app, "Allow previews").mock_single_click(PointerEventButton::Left);
    flush();
    assert!(
        fake.enabled.load(std::sync::atomic::Ordering::SeqCst),
        "the consent flipped ipfs_previews to on"
    );
    // The setting persisted; the fetch went out again.
    fake.enable_done
        .lock()
        .unwrap()
        .take()
        .expect("the allow fired enable_previews")(Ok(()));
    assert_eq!(fake.ids.lock().unwrap().len(), 2, "a re-fetch went out");
    assert_eq!(pstate(&app), "loading");

    // The decoded preview lands (4×2 solid red).
    fake.preview_done
        .lock()
        .unwrap()
        .take()
        .expect("the re-fetch captured on_done")(rl_gui::vm::assets::PreviewOutcome::Image {
        width: 4,
        height: 2,
        bytes: rgba(4, 2, [255, 0, 0, 255]),
    });
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(pstate(&app), "image", "the decoded preview renders");
    find(&app, "Asset preview");
    assert_eq!(
        app.global::<rl_gui::AssetDetail>().get_preview_width(),
        4.0,
        "the preview width is the decoded width"
    );
}

/// Previews switched OFF: "Previews are off" + a settings link that
/// navigates to Settings (the recovery path).
#[test]
fn preview_off_shows_the_settings_link_that_navigates() {
    let gam = aid("gam");
    let (app, vm, fake) = setup_preview(&gam);
    fake.preview_done.lock().unwrap().take().expect("the fetch")(
        rl_gui::vm::assets::PreviewOutcome::Disabled,
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(pstate(&app), "off");
    find(&app, "Previews are off");
    let settings = find(&app, "Open settings");
    settings.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "the link navigates to Settings"
    );
}

/// The creating tx's `referenceHash` is not a CID: "No preview." (no
/// consent, no network).
#[test]
fn preview_not_a_cid_shows_no_preview() {
    let gam = aid("gam");
    let (app, vm, fake) = setup_preview(&gam);
    fake.preview_done.lock().unwrap().take().expect("the fetch")(
        rl_gui::vm::assets::PreviewOutcome::NotACid,
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(pstate(&app), "no-preview");
    find(&app, "No preview");
}

/// P5-A4-F2: an UNVERIFIED row and a MISSING-metadata row (a freshly
/// received asset) settle on the same calm "No preview." state — the Core
/// yields the empty reference hash for both (the door answers `NotACid`
/// exactly as production's `run_preview_pipeline` now maps it) — so the
/// detail never shows the "Preview failed." warning card.
#[test]
fn preview_unverified_or_missing_row_lands_on_no_preview() {
    let unv = aid("unv");
    let miss = aid("miss");
    let (app, vm) = app_on_assets();
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
        v.apply_assets(
            vec![
                bal(&unv, Some(meta("RECEIVED", 0, false)), 100, Vec::new()),
                bal(&miss, None, 100, Vec::new()),
            ],
            HashMap::from([(unv.clone(), MetaSource::Unverified)]),
        );
    }
    let fake = Arc::new(PreviewFakeDoor::default());
    let door: Arc<dyn rl_gui::vm::assets::PreviewDoor> = fake.clone();
    vm.lock().expect("vm lock").set_preview_door(door.clone());
    vm::assets::wire_asset_preview(&app, &vm, &door);

    // The unverified row: the tap fires the fetch; production's Core now
    // answers `NotACid("")` for it (the empty reference hash).
    vm.lock().expect("vm lock").open_asset_detail(unv.clone());
    flush();
    assert_eq!(
        pstate(&app),
        "loading",
        "the unverified row's fetch is in flight"
    );
    fake.preview_done
        .lock()
        .unwrap()
        .take()
        .expect("the row tap fired the first fetch")(
        rl_gui::vm::assets::PreviewOutcome::NotACid
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        pstate(&app),
        "no-preview",
        "the unverified row settles on No preview"
    );
    find(&app, "No preview");
    absent(&app, "Preview failed");

    // The missing row (no metadata at all): the same route.
    vm.lock().expect("vm lock").open_asset_detail(miss.clone());
    flush();
    assert_eq!(pstate(&app), "loading", "re-opening for the missing row");
    fake.preview_done
        .lock()
        .unwrap()
        .take()
        .expect("the second tap fired its fetch")(rl_gui::vm::assets::PreviewOutcome::NotACid);
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        pstate(&app),
        "no-preview",
        "the missing row settles on No preview"
    );
    find(&app, "No preview");
    absent(&app, "Preview failed");
}

/// A failed fetch/decode: the "Preview failed" card with the `Service` text.
#[test]
fn preview_failed_shows_the_service_text() {
    let gam = aid("gam");
    let (app, vm, fake) = setup_preview(&gam);
    fake.preview_done.lock().unwrap().take().expect("the fetch")(
        rl_gui::vm::assets::PreviewOutcome::Failed {
            message: "preview too large (3.2 MiB > 2 MiB)".into(),
        },
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(pstate(&app), "failed");
    find(&app, "Preview failed");
    assert_eq!(
        app.global::<rl_gui::AssetDetail>()
            .get_preview_error()
            .as_str(),
        "preview too large (3.2 MiB > 2 MiB)",
        "the failed card shows the Service text"
    );
}

// ── "Verify this asset" (P5-FX-024b, Fable 024 item 2) ──────────────────────

/// The verify sheet's state word as displayed ("", "open", "running",
/// "failed").
fn vstate(app: &rl_gui::App) -> String {
    app.global::<rl_gui::AssetDetail>()
        .get_verify_state()
        .as_str()
        .to_owned()
}

/// The app on an UNVERIFIED asset's detail with the production wiring
/// (the verify hooks ride in `wire_asset_preview` — the same two calls
/// `main` makes): the fake door is bound, and `servers` (empty = none
/// configured) is applied as the loaded `gui.toml` the sheet reads.
type VerifySetup = (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Arc<PreviewFakeDoor>);

fn setup_verify(id: &str, servers: &[&str]) -> VerifySetup {
    let (app, vm) = app_on_assets();
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
        if !servers.is_empty() {
            let mut cfg = rl_gui::config::GuiConfig::defaults(std::env::temp_dir());
            cfg.electrum_servers = servers.iter().map(|s| s.to_string()).collect();
            v.apply_gui_config(cfg);
        }
        v.apply_assets(vec![bal(id, None, 12_000_000, Vec::new())], HashMap::new());
    }
    let fake = Arc::new(PreviewFakeDoor::default());
    let door: Arc<dyn rl_gui::vm::assets::PreviewDoor> = fake.clone();
    vm.lock().expect("vm lock").set_preview_door(door.clone());
    vm::assets::wire_asset_preview(&app, &vm, &door);
    vm.lock().expect("vm lock").open_asset_detail(id.to_owned());
    // The first-open preview fetch settles on "no preview" (production's
    // Core answers NotACid for an unverified row) — the screen shows the
    // warning and the verify button alone.
    fake.preview_done
        .lock()
        .unwrap()
        .take()
        .expect("the row tap fired the first fetch")(
        rl_gui::vm::assets::PreviewOutcome::NotACid
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    (app, vm, fake)
}

/// The card's happy path: an unverified asset shows "Verify this asset";
/// the tap opens the sheet naming the server it will ask (and what the
/// server learns); "Verify" runs the ONE resolve the user asked for and a
/// Verified row closes the sheet and unblocks Send (PLAN §6.8).
#[test]
fn unverified_asset_shows_verify_and_a_verified_resolve_unblocks_send() {
    let id = aid("ver1");
    let (app, vm, fake) = setup_verify(&id, &["127.0.0.1:50001"]);

    // The unverified detail: Send disabled + the verify button.
    let d = detail(&app);
    assert!(!d.3, "send stays disabled for an unverified asset");
    assert_eq!(vstate(&app), "");
    let button = find(&app, "Verify this asset");
    assert!(button.accessible_enabled().unwrap_or(false));

    // The tap opens the sheet: it names the configured server and says
    // the server learns you are interested (the consent, PLAN §6.8).
    button.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "open", "the sheet is up");
    assert_eq!(
        app.global::<rl_gui::AssetDetail>()
            .get_verify_server()
            .as_str(),
        "127.0.0.1:50001",
        "the sheet names the server it will ask"
    );
    find(&app, "Verify sheet title");
    find(&app, "Verify consent");
    assert!(
        find(&app, "Verify").accessible_enabled().unwrap_or(false),
        "Verify is enabled with a server named"
    );

    // "Verify": exactly one resolve goes out (the user's explicit request).
    find(&app, "Verify").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "running", "the resolve is in flight");
    let ids = fake.resolve_ids.lock().unwrap().clone();
    assert_eq!(ids, vec![id.clone()], "one resolve, for the selected asset");

    // The Verified row lands: the sheet closes, the badge flips, the
    // resolved metadata renders, and Send enables.
    fake.resolve_done
        .lock()
        .unwrap()
        .take()
        .expect("Verify captured on_done")(rl_gui::vm::assets::ResolveOutcome::Resolved {
        source: MetaSource::Verified,
        meta: Some(meta("TESTCOIN", 8, false)),
    });
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(vstate(&app), "", "a Verified row closes the sheet");
    let d = detail(&app);
    assert_eq!(d.2, "Verified", "the badge flips");
    assert_eq!(d.1, "TESTCOIN", "the resolved metadata renders");
    assert!(d.3, "Send enables once the asset is Verified (PLAN §6.8)");
    assert!(!rows(&app)[0].4, "the row badge loses unverified");
    absent(&app, "Verify sheet title");
}

/// No server configured: the sheet says so and Verify stays disabled —
/// nothing is ever sent (there is nowhere to ask).
#[test]
fn verify_with_no_configured_server_says_so_and_stays_disabled() {
    let id = aid("ver2");
    let (app, _vm, fake) = setup_verify(&id, &[]);
    find(&app, "Verify this asset").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "open");
    assert_eq!(
        app.global::<rl_gui::AssetDetail>()
            .get_verify_server()
            .as_str(),
        "",
        "no server is named"
    );
    find(&app, "Verify consent"); // the "No Electrum server…" copy (VM-side)
    assert!(
        !find(&app, "Verify").accessible_enabled().unwrap_or(true),
        "Verify is disabled without a server"
    );
    // A click on the disabled button issues nothing.
    find(&app, "Verify").mock_single_click(PointerEventButton::Left);
    flush();
    assert!(
        fake.resolve_ids.lock().unwrap().is_empty(),
        "no resolve without a server"
    );
    assert_eq!(vstate(&app), "open", "the sheet stays up");
    assert!(!detail(&app).3, "send stays disabled");
}

/// Cancel closes the sheet and issues NO resolve (the card's "Cancel → no
/// call"); the button comes back and Send stays disabled.
#[test]
fn verify_cancel_closes_the_sheet_without_a_resolve() {
    let id = aid("ver3");
    let (app, _vm, fake) = setup_verify(&id, &["127.0.0.1:50001"]);
    find(&app, "Verify this asset").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "open");
    find(&app, "Cancel").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "", "Cancel closes the sheet");
    absent(&app, "Verify sheet title");
    assert!(
        fake.resolve_ids.lock().unwrap().is_empty(),
        "Cancel issues no resolve"
    );
    assert!(!detail(&app).3, "send stays disabled");
    find(&app, "Verify this asset"); // the button comes back
}

/// The error paths: a resolve that settles UNVERIFIED (metadata lands, no
/// proof) or FAILS (no row) keeps the sheet up in the failed state, and an
/// unverified metadata never enables Send (PLAN §6.8).
#[test]
fn verify_that_does_not_verify_keeps_send_disabled() {
    let id = aid("ver4");
    let (app, vm, fake) = setup_verify(&id, &["127.0.0.1:50001"]);
    find(&app, "Verify this asset").mock_single_click(PointerEventButton::Left);
    flush();
    find(&app, "Verify").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "running");
    // The ladder settles Unverified (no proof): the row's source and
    // metadata update, but the sheet reports it as a failure state.
    fake.resolve_done
        .lock()
        .unwrap()
        .take()
        .expect("Verify captured on_done")(rl_gui::vm::assets::ResolveOutcome::Resolved {
        source: MetaSource::Unverified,
        meta: Some(meta("TESTCOIN", 8, false)),
    });
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(
        vstate(&app),
        "failed",
        "an unverified row keeps the sheet up"
    );
    assert!(
        app.global::<rl_gui::AssetDetail>()
            .get_verify_error()
            .as_str()
            .contains("could not verify"),
        "the failed state names why send is still off"
    );
    assert!(!detail(&app).3, "unverified metadata never enables Send");
    // The user closes the sheet; the badge shows the new source.
    find(&app, "Cancel").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vstate(&app), "");
    let d = detail(&app);
    assert_eq!(d.2, "Unverified");
    assert!(!d.3);

    // A FAILED resolve (no row at all) shows the error text instead.
    find(&app, "Verify this asset").mock_single_click(PointerEventButton::Left);
    flush();
    find(&app, "Verify").mock_single_click(PointerEventButton::Left);
    flush();
    fake.resolve_done
        .lock()
        .unwrap()
        .take()
        .expect("the second Verify captured on_done")(
        rl_gui::vm::assets::ResolveOutcome::Failed {
            message: "no electrum servers are reachable".into(),
        },
    );
    assert!(vm.lock().expect("vm lock").pump_results());
    flush();
    assert_eq!(vstate(&app), "failed");
    assert_eq!(
        app.global::<rl_gui::AssetDetail>()
            .get_verify_error()
            .as_str(),
        "no electrum servers are reachable"
    );
    assert!(
        !detail(&app).3,
        "send stays disabled after a failed resolve"
    );
}

// ── P5-V-F3 F9: the consent + preview cards stay inside the column padding ─

/// The window's `(x, y, width, height)` of one preview card (by element id;
/// slint geometry is f32).
fn card_geometry(app: &rl_gui::App, id: &str) -> (f32, f32, f32, f32) {
    let el = ElementHandle::find_by_element_id(app, id)
        .next()
        .unwrap_or_else(|| panic!("element {id:?} not found (below the fold?)"));
    let p = el.absolute_position();
    let s = el.size();
    (p.x, p.y, s.width, s.height)
}

#[test]
fn consent_and_preview_cards_fit_the_column_padding() {
    // Presentation-only: the detail global is populated directly (no VM, no
    // form — `send-enabled` off keeps the card near the top, so it stays in
    // layout at BOTH window sizes).
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // Route 13 = AssetDetail (the screen renders only while visible — the
    // testing backend skips the hidden screens' whole element trees).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::AssetDetail.discriminant());
    let g = app.global::<rl_gui::AssetDetail>();
    g.set_has_asset(true);
    g.set_name(SharedString::from("PFP"));
    g.set_status(SharedString::from("Verified"));
    g.set_send_enabled(false);

    let cards = [
        ("consent", "AssetDetailScreen::preview-consent-card"),
        ("off", "AssetDetailScreen::preview-off-card"),
        ("failed", "AssetDetailScreen::preview-failed-card"),
    ];
    for (width, height) in [(1024.0, 700.0), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width,
                height,
            }));
        for _ in 0..3 {
            flush();
        }
        for (state, id) in cards {
            g.set_preview_state(SharedString::from(state));
            g.set_preview_error(SharedString::from("too large (3.2 MiB > 2 MiB)"));
            for _ in 0..3 {
                flush();
            }
            let (x, y, w, h) = card_geometry(&app, id);
            assert!(h > 0.0, "{state} card has height (y={y:.1})");
            // P5-V-F3 F9: the card spans the column's CONTENT width — the
            // s4 padding (16 px) shows on both sides, at every window size.
            assert!((x - 16.0).abs() < 1.0, "{state} card x={x:.1} @ {width}");
            assert!(
                (w - (width - 32.0)).abs() < 1.0,
                "{state} card w={w:.1} @ {width} (want {:.0})",
                width - 32.0
            );
        }
    }
}

// ── P6-FSHOTS-F1 item 3: the sheet's layout at 1024x700 ─────────────────────

/// P6-FSHOTS-F1 item 3 (the owner, 11-21 option B): the fungible sheet's LAYOUT
/// test. The sheet opens through the production wiring (setup_asset_send: the
/// detail's form filled through the UI, Send pressed, the real draft result
/// opening route 10) and — at the card's 1024x700 window — its output row,
/// the fee and total lines and the Confirm button all render inside the
/// window, stacked without overlapping.
#[test]
fn asset_sheet_layout_renders_inside_the_1024x700_window() {
    let gam = aid("gam");
    let (app, vm, fake, _review) = setup_asset_send(&gam);

    // The form is filled through the UI and the sheet opens exactly like the
    // send-flow test (route 10) — at app_on_assets' 1024x900 so the detail's
    // form fields stay above the fold; the SHEET's own layout is measured at
    // the card's size below.
    find(&app, "Address").set_accessible_value(REGTEST_ADDR);
    find(&app, "Amount (GAMMA)").set_accessible_value("2");
    flush();
    find(&app, "Send").mock_single_click(PointerEventButton::Left);
    flush();
    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(Ok(asset_draft(&gam, false, None, 200_000_000)));
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the draft result was applied"
    );
    flush();
    assert_eq!(
        app.get_route_mirror(),
        10,
        "the shared review sheet is open (route 10)"
    );

    // The card's window size: the panel caps at 85 % of the window (595 px)
    // pinned to the bottom; the body scrolls above the fixed footer.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    for _ in 0..3 {
        flush();
    }

    // The output row rendered with the amount in the asset's unit (not RTM).
    find(&app, &format!("{REGTEST_ADDR} 2 GAMMA"));

    // Window bounds (logical px) at the card's size.
    let win_w = 1024.0;
    let win_h = 700.0;
    // `(x, y, width, height)` of one element by id (route 10 renders ONLY the
    // sheet screen, so each id resolves uniquely).
    let root = app.as_ref();
    let geo = |id: &str| -> (f32, f32, f32, f32) {
        let el = ElementHandle::find_by_element_id(root, id)
            .next()
            .unwrap_or_else(|| panic!("element {id:?} not found (below the fold?)"));
        let p = el.absolute_position();
        let s = el.size();
        (p.x, p.y, s.width, s.height)
    };
    let inside = |what: &str, (x, y, w, h): (f32, f32, f32, f32)| {
        assert!(w > 0.0 && h > 0.0, "{what} rendered (w={w:.1} h={h:.1})");
        assert!(x >= -1.0, "{what} x={x:.1} is inside the window");
        let right = x + w;
        assert!(
            right <= win_w + 1.0,
            "{what} right edge {right:.1} is inside the window"
        );
        assert!(y >= -1.0, "{what} y={y:.1} is inside the window");
        let bottom = y + h;
        assert!(
            bottom <= win_h + 1.0,
            "{what} bottom edge {bottom:.1} is inside the window"
        );
    };

    // The output row (the recipient's address text — the row rectangle itself
    // carries no element id), then the fee breakdown, stacked top to bottom.
    let (ox, oy, ow, oh) = geo("SendReviewSheet::addr-t");
    inside("the output row", (ox, oy, ow, oh));
    let (fx, fy, fw, fh) = geo("SendReviewSheet::fee-miner");
    inside("the miner fee line", (fx, fy, fw, fh));
    assert!(
        fy >= oy + oh - 1.0,
        "the fee line sits below the output row (no overlap: fee y={fy:.1}, row bottom {:.1})",
        oy + oh
    );
    let (tx, ty, tw, th) = geo("SendReviewSheet::fee-total");
    inside("the total line", (tx, ty, tw, th));
    assert!(
        ty >= fy + fh - 1.0,
        "the total line sits below the fee line (no overlap: total y={ty:.1}, fee bottom {:.1})",
        fy + fh
    );

    // Every body line is ABOVE the flick's viewport bottom (visible, not
    // scrolled off the panel's scrolling body) and within its width.
    let (px, py, pw, ph) = geo("SendReviewSheet::flick");
    // P6-V07 (Fable 034): the total is a line of the FIXED footer (seen
    // whenever Confirm is), so it sits at or below the body's viewport.
    assert!(
        ty >= py + ph - 1.0,
        "the total line is in the footer, below the body (total y={ty:.1}, body bottom {:.1})",
        py + ph
    );
    for (what, (x, y, w, h)) in [
        ("the output row", (ox, oy, ow, oh)),
        ("the miner fee line", (fx, fy, fw, fh)),
    ] {
        assert!(
            x >= px - 1.0 && x + w <= px + pw + 1.0,
            "{what} is within the flick's viewport width (x={x:.1}..{xw:.1}, viewport {px:.1}..{pw2:.1})",
            xw = x + w,
            pw2 = px + pw
        );
        assert!(
            y + h <= py + ph + 1.0,
            "{what} is above the flick's viewport bottom (bottom {:.1} vs viewport {:.1})",
            y + h,
            py + ph
        );
    }

    // The Confirm (the pinned footer's accent button): inside the window and
    // BELOW the last content line (the fixed footer must not overlap the
    // body).
    let (cx, cy, cw, ch) = geo("SendReviewSheet::confirm-btn");
    inside("the Confirm button", (cx, cy, cw, ch));
    assert!(
        cy >= ty + th - 1.0,
        "the Confirm sits below the total line (no overlap: confirm y={cy:.1}, total bottom {:.1})",
        ty + th
    );
}

// ── P6-X144: the page's "Recent activity" ───────────────────────────────────

/// A P6-X144 fixture: one asset transaction (`TxDetail`) — this wallet
/// gained `got` raw units of the asset `id` (asset amounts sit on the 10^8
/// grid, ERRATA P5-A4-1b), the RTM net is `rtm_net` sats (may be zero),
/// confirmed at height `100 + n`.
fn recent_tx(n: u8, timestamp: i64, id: &str, got: i64, rtm_net: i64) -> TxDetail {
    let mut b = [0u8; 32];
    b[31] = n;
    TxDetail {
        summary: TxSummary {
            txid: Txid::from_stored(b),
            height: Some(100 + n as u32),
            timestamp,
            status: TxStatus::Confirmed,
            net_sats: rtm_net,
            label: None,
            instant_locked: false,
            consolidation: false,
            issue: None,
            reward: None,
            kind: Default::default(),
        },
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: Vec::new(),
            address: None,
            value_sats: None,
            is_ours: true,
            asset: Some(AssetTransfer {
                asset_id: id.to_owned(),
                is_unique: false,
                unique_id: None,
                amount: got,
            }),
        }],
        miner_fee_sats: None,
        special_fee_sats: None,
    }
}

/// P6-X144: the five newest asset transactions render UNDER the held-asset
/// list (the "Recent activity" heading between them), newest first, each
/// row titled by the asset's name and carrying the wallet's signed gain of
/// it ("+12.3" = 1_230_000_000 raw at the asset's two decimals).
#[test]
fn recent_activity_rows_render_under_the_held_list() {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &gam,
            Some(meta("GAM", 2, false)),
            1_000_000_000,
            Vec::new(),
        )],
        HashMap::new(),
    );
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").apply_recent_assets(
        (1..=5)
            .map(|n| recent_tx(n as u8, now - i64::from(n) * 600, &gam, 1_230_000_000, 0))
            .collect(),
        105,
    );
    flush();

    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Recent activity")
            .next()
            .is_some(),
        "the section's heading"
    );
    let rows: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details").collect();
    assert_eq!(rows.len(), 5, "the five newest asset transactions");
    // The held asset's row (its tappable area's label) sits above every
    // recent row.
    let held_y = ElementHandle::find_by_accessible_label(app.as_ref(), "Open asset details")
        .next()
        .expect("the held asset's row")
        .absolute_position()
        .y;
    for r in &rows {
        assert!(
            r.absolute_position().y > held_y,
            "a recent row (top y {:.0}) sits above the held list (top y {:.0})",
            r.absolute_position().y,
            held_y
        );
    }
    // The row's accessible text (history-row's composite label): title
    // (the asset's name), date and the wallet's gain at the right.
    let row_labels: Vec<String> = app
        .root_element()
        .query_descendants()
        .find_all()
        .into_iter()
        .filter_map(|e| e.accessible_label())
        .filter(|l| l.starts_with("GAM "))
        .map(|l| l.as_str().to_owned())
        .collect();
    assert!(
        row_labels.iter().any(|l| l.ends_with("+12.3")),
        "a recent row is titled by the asset's name and carries the gain ({row_labels:?})"
    );
}

/// P6-X144: the heading's "See all" opens Activity with ONLY the Assets
/// switch on (the RTM and Futures switches off — `kind-rtm` false,
/// `kind-assets` true), and no search text.
#[test]
fn see_all_opens_activity_with_only_assets_on() {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &gam,
            Some(meta("GAM", 2, false)),
            1_000_000_000,
            Vec::new(),
        )],
        HashMap::new(),
    );
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").apply_recent_assets(
        (1..=5)
            .map(|n| recent_tx(n as u8, now - i64::from(n) * 600, &gam, 1_230_000_000, 0))
            .collect(),
        105,
    );
    flush();

    ElementHandle::find_by_accessible_label(app.as_ref(), "See all")
        .next()
        .expect("the See all button")
        .mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Activity);
    let a = app.global::<rl_gui::Activity>();
    assert_eq!(
        (a.get_kind_rtm(), a.get_kind_futures(), a.get_kind_assets()),
        (false, false, true),
        "only the Assets switch is on"
    );
    assert_eq!(a.get_label_query(), "", "no search");
}

/// P6-X144: without recent rows there is no section at all — no heading,
/// no "See all", no rows (the held list is untouched).
#[test]
fn no_recent_section_without_rows() {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &gam,
            Some(meta("GAM", 2, false)),
            1_000_000_000,
            Vec::new(),
        )],
        HashMap::new(),
    );
    vm.lock()
        .expect("vm lock")
        .apply_recent_assets(Vec::new(), 105);
    flush();

    absent(&app, "Recent activity");
    absent(&app, "See all");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
            .collect::<Vec<_>>()
            .is_empty(),
        "no recent rows"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open asset details")
            .next()
            .is_some(),
        "the held list still shows"
    );
}

/// P6-X144: clicking a recent row opens the transaction page; Back (Escape)
/// returns to Assets.
#[test]
fn recent_row_click_opens_tx_detail_and_back_returns() {
    let (app, vm) = app_on_assets();
    let gam = aid("gam");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &gam,
            Some(meta("GAM", 2, false)),
            1_000_000,
            Vec::new(),
        )],
        HashMap::new(),
    );
    let now = rl_gui::vm::home::unix_now();
    vm.lock()
        .expect("vm lock")
        .apply_recent_assets(vec![recent_tx(1, now - 600, &gam, 1_230_000_000, 0)], 105);
    flush();

    let row = find(&app, "Open transaction details");
    click(app.as_ref(), &row);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the row opens the transaction page"
    );

    press_key(app.as_ref(), Key::Escape);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "Back returns to Assets"
    );
}
