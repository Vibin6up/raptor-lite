//! Owned assets and minting (P6-AS10; ASSET-CREATE-SPEC section 4): the
//! Assets list marks what this wallet owns and lists it at a zero balance
//! too; the asset page's owner block says what is minted, where the mints go
//! and why Mint is off; Mint opens the shared review sheet with the mint's
//! own rows; a double click on Confirm mints once; Cancel and Escape keep
//! nothing; a refusal shows Core's own sentence.
//!
//! Node-less, by ui_assets.rs's rules: the fetch results are fed straight
//! into the app VM, the `Core` calls go to a recording door, and every press
//! is a real pointer press or key.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::support::input::{click, click_disabled, press_key, type_into};
use crate::ui_focus::{Bx, rings};
use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
use rl_core::api::{
    AssetBalance, AssetMintDraft, AssetSendRequest, CoreError, Draft, DraftId, OwnedAsset,
    ScriptView, SecretString, SendRequest, SyncPhase, SyncProgress,
};
use rl_core::spv::ScanState;
use rl_core::{Address, AssetMeta, Chain, MetaSource, Params, Txid};
use rl_gui::events::UiFlush;
use rl_gui::vm::asset_mint::{self, OwnedRow, mint_error_message};
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{ReviewDoor, ReviewVm, SendVm, confirm_error_message};
use rl_gui::vm::{self, AppVm, VmResult};
use slint::platform::{Key, PointerEventButton};
use slint::{ComponentHandle, Model};

// ── fixtures ────────────────────────────────────────────────────────────────

/// The wallet's own address (the owner and, by default, the target).
const OWN: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
/// An address that is not this wallet's.
const OTHER: &str = "yLMQFeatLD6TbHJW7v7yvsHigPwMLvx6Gc";
const OTHER_SHORT: &str = "yLMQFe…Lvx6Gc";
const GOLD: &str = "gold";
const PASSWORD: &str = "s3cret-test-only";

fn aid(prefix: &str) -> String {
    format!("{prefix:0<64}")
}

fn addr(s: &str) -> Address {
    Address::parse(s, &Params::REGTEST).expect("address")
}

/// `GOLD`: 1,000 per mint, 1 of 10 mints in the chain, everything ready.
fn gold() -> OwnedAsset {
    OwnedAsset {
        asset_id: aid(GOLD),
        name: "GOLD".to_owned(),
        decimals: 2,
        updatable: false,
        amount_per_mint: 1_000,
        max_mints: 10,
        mints_confirmed: 1,
        mint_pending: false,
        created_confirmed: true,
        reference_hash: String::new(),
        owner: addr(OWN),
        target: addr(OWN),
    }
}

fn owned(a: OwnedAsset) -> OwnedRow {
    OwnedRow::from_core(vec![a], &[addr(OWN)]).remove(0)
}

fn bal(prefix: &str, name: &str, decimals: u8, balance: i64) -> AssetBalance {
    AssetBalance {
        asset_id: aid(prefix),
        meta: Some(AssetMeta {
            name: name.to_owned(),
            decimals,
            unique: false,
        }),
        balance,
        unique_ids: Vec::new(),
    }
}

fn verified(ids: &[&str]) -> HashMap<String, MetaSource> {
    ids.iter().map(|p| (aid(p), MetaSource::Verified)).collect()
}

fn mint_draft(a: &OwnedAsset, target_in_wallet: bool) -> AssetMintDraft {
    AssetMintDraft {
        draft: Draft {
            id: DraftId(7),
            inputs: Vec::new(),
            // The 100 RTM fee output and the change: never shown as rows.
            outputs: vec![ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00],
                address: Some(addr(OWN)),
                value_sats: Some(500_000_000),
                is_ours: true,
                asset: None,
            }],
            miner_fee_sats: 1_234,
            special_fee_sats: Some(10_000_000_000),
            size_bytes: 300,
            warnings: vec![
                "minting costs a network fee of 100 RTM".to_owned(),
                "a warning the user should read".to_owned(),
            ],
            change_index: Some(0),
            asset_change_index: None,
        },
        asset_id: a.asset_id.clone(),
        name: a.name.clone(),
        decimals: a.decimals,
        amount_per_mint: a.amount_per_mint,
        mint_number: a.mints_confirmed + 1,
        max_mints: a.max_mints,
        owner: a.owner.clone(),
        owner_label: None,
        owner_imported: false,
        target: a.target.clone(),
        target_in_wallet,
        fee_rtm: 100,
    }
}

type MintDone = Box<dyn FnOnce(Result<AssetMintDraft, CoreError>) + Send + 'static>;

/// The recording `Core` door: the mint drafts asked for (with their
/// completions) and the drafts confirmed.
#[derive(Default)]
struct MintDoor {
    mints: Mutex<Vec<String>>,
    done: Mutex<Option<MintDone>>,
    confirms: Mutex<Vec<DraftId>>,
}

impl ReviewDoor for MintDoor {
    fn draft_send(
        &self,
        _req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }
    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }
    fn draft_asset_mint(&self, asset_id: String, on_done: MintDone) {
        self.mints.lock().unwrap().push(asset_id);
        *self.done.lock().unwrap() = Some(on_done);
    }
    fn confirm(
        &self,
        id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.confirms.lock().unwrap().push(id);
    }
}

struct Rig {
    app: Rc<rl_gui::App>,
    vm: Rc<Mutex<AppVm>>,
    door: Arc<MintDoor>,
    review: Arc<Mutex<ReviewVm>>,
    send: Arc<Mutex<SendVm>>,
}

impl Rig {
    /// The app on Assets through the production wiring, on a synced wallet.
    fn new(w: f32, h: f32) -> Self {
        backend();
        let app = Rc::new(rl_gui::App::new().expect("app builds"));
        app.show().expect("app shows");
        let vm = Rc::new(Mutex::new(AppVm::new(
            app.clone(),
            None,
            Duration::ZERO,
            Screen::Assets,
        )));
        {
            let mut v = vm.lock().unwrap();
            v.start();
            v.set_gui_settings(Chain::Regtest, false);
            v.set_scan_state_seam(Some(ScanState::Settled));
        }
        vm::wire(&app, &vm);
        let door = Arc::new(MintDoor::default());
        let d: Arc<dyn ReviewDoor> = door.clone();
        let (send, review) = vm::wire_send(&app, Chain::Regtest, d.clone(), Some(&vm));
        vm.lock().unwrap().set_asset_review(review.clone());
        vm::assets::wire_asset_send(&app, &vm, &review, &d);
        let rig = Self {
            app,
            vm,
            door,
            review,
            send,
        };
        rig.size(w, h);
        rig.sync(SyncPhase::SteadyState, None);
        rig
    }

    /// `GOLD` owned and held (12.5), its page open.
    fn on_gold(a: OwnedAsset) -> Self {
        let rig = Self::new(1024.0, 900.0);
        rig.open_owned(a);
        rig
    }

    fn open_owned(&self, a: OwnedAsset) {
        let id = a.asset_id.clone();
        {
            let mut v = self.vm.lock().unwrap();
            v.apply_owned_assets(vec![owned(a)]);
            v.apply_assets(vec![bal(GOLD, "GOLD", 2, 1_250_000_000)], verified(&[GOLD]));
            v.open_asset_detail(id);
        }
        self.flush();
    }

    fn size(&self, width: f32, height: f32) {
        self.app
            .window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width,
                height,
            }));
        self.flush();
    }

    fn sync(&self, phase: SyncPhase, uncovered_below: Option<u64>) {
        self.vm.lock().unwrap().handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase,
                height: 900,
                target_height: 900,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below,
            }),
            ..Default::default()
        });
        self.flush();
    }

    fn flush(&self) {
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
        }
    }

    fn all(&self, label: &str) -> Vec<ElementHandle> {
        ElementHandle::find_by_accessible_label(self.app.as_ref(), label).collect()
    }

    fn find(&self, label: &str) -> ElementHandle {
        self.all(label)
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
    }

    fn shown(&self, label: &str) -> bool {
        !self.all(label).is_empty()
    }

    /// Every `(x, y, w, h)` of an element id, in order.
    fn boxes(&self, id: &str) -> Vec<(f32, f32, f32, f32)> {
        ElementHandle::find_by_element_id(self.app.as_ref(), id)
            .map(|e| {
                let (p, s) = (e.absolute_position(), e.size());
                (p.x, p.y, s.width, s.height)
            })
            .collect()
    }

    fn one_box(&self, id: &str) -> (f32, f32, f32, f32) {
        let b = self.boxes(id);
        assert_eq!(b.len(), 1, "{id}: {b:?}");
        b[0]
    }

    fn route(&self) -> Screen {
        let r = self.vm.lock().unwrap().route();
        assert_eq!(self.app.get_route_mirror(), r.discriminant(), "shown route");
        r
    }

    /// The list as displayed: `(name, amount, caption, unverified, yours)`.
    fn rows(&self) -> Vec<(String, String, String, bool, bool)> {
        let m = self.app.global::<rl_gui::Assets>().get_rows();
        (0..m.row_count())
            .map(|i| {
                let r = m.row_data(i).unwrap();
                (
                    r.name.to_string(),
                    r.amount.to_string(),
                    r.caption.to_string(),
                    r.unverified,
                    r.yours,
                )
            })
            .collect()
    }

    fn mints(&self) -> usize {
        self.door.mints.lock().unwrap().len()
    }

    fn confirms(&self) -> usize {
        self.door.confirms.lock().unwrap().len()
    }

    /// Click the page's Mint button: one draft goes out.
    fn press_mint(&self, label: &str) {
        let before = self.mints();
        click(self.app.as_ref(), &self.find(label));
        self.flush();
        assert_eq!(self.mints(), before + 1, "the press asked for a draft");
    }

    /// The draft's result, as the command thread delivers it.
    fn deliver(&self, res: Result<AssetMintDraft, CoreError>) {
        self.door.done.lock().unwrap().take().expect("on_done")(res);
        assert!(self.vm.lock().unwrap().pump_results());
        self.flush();
    }

    /// Mint pressed and its draft landed: the sheet is open.
    fn open_sheet(&self, d: AssetMintDraft) {
        self.press_mint("Mint 1,000 GOLD");
        self.deliver(Ok(d));
        assert_eq!(self.route(), Screen::SendReview, "the sheet opened");
    }

    /// The confirm's result, as the event loop delivers it.
    fn land(&self, res: Result<Txid, CoreError>) {
        let tx = self.vm.lock().unwrap().results_sender();
        let door: Arc<dyn ReviewDoor> = self.door.clone();
        vm::send::land_confirm(
            &self.app,
            &self.review,
            &self.send,
            &door,
            Some(&tx),
            DraftId(7),
            res,
        );
        let _ = self.vm.lock().unwrap().pump_results();
        self.flush();
    }

    fn issue_rows(&self) -> Vec<(String, String)> {
        let m = self.app.global::<rl_gui::SendReview>().get_issue_rows();
        (0..m.row_count())
            .map(|i| {
                let r = m.row_data(i).unwrap();
                (r.label.to_string(), r.value.to_string())
            })
            .collect()
    }

    /// The sheet's confirm button (the row labelled `Mint` is a text with
    /// its value in its label, so the plain word is the button).
    fn confirm_button(&self) -> ElementHandle {
        self.find("Mint")
    }

    /// Tab until the one focus ring marks `el`.
    fn tab_to(&self, el: &ElementHandle, what: &str) {
        let at = Bx::of(el);
        for _ in 0..40 {
            press_key(self.app.as_ref(), Key::Tab);
            mock_elapsed_time(Duration::from_millis(10));
            if rings(self.app.as_ref())
                .first()
                .is_some_and(|b| b.marks(&at))
            {
                return;
            }
        }
        panic!("Tab never reached {what}");
    }

    /// Wheel the page down until `label` is fully inside the window.
    fn wheel_to(&self, flick: &str, label: &str) -> ElementHandle {
        let f = ElementHandle::find_by_element_id(self.app.as_ref(), flick)
            .next()
            .expect("the Flickable");
        let (fp, fs) = (f.absolute_position(), f.size());
        for _ in 0..120 {
            if let Some(e) = self.all(label).into_iter().next() {
                let (p, s) = (e.absolute_position(), e.size());
                if s.height > 0.0 && p.y >= fp.y - 0.5 && p.y + s.height <= fp.y + fs.height + 0.5 {
                    return e;
                }
            }
            f.scroll(0.0, -24.0);
            self.flush();
        }
        panic!("{label:?} never scrolled into view");
    }
}

/// The headless backend, once per test thread (a test may build several rigs).
fn backend() {
    thread_local!(static UP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !UP.replace(true) {
        init_no_event_loop();
    }
}

/// A name longer than any row (one word, as Core allows).
const LONG: &str = "ULTRALONGASSETNAMEWITHONEHUNDREDANDTWENTYEIGHTCHARACTERSTOFILLTHEWHOLEROWANDMOREXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX8E3W2";

// ── 1. the list ─────────────────────────────────────────────────────────────

/// An owned asset is marked, also one the wallet holds none of; an asset that
/// is owned AND held is one row; one only held is not marked; one not in a
/// block yet says so.
#[test]
fn owned_assets_are_marked_and_a_zero_balance_one_is_listed() {
    let rig = Rig::new(1024.0, 700.0);
    let silver = OwnedAsset {
        asset_id: aid("silv"),
        name: "SILVER".to_owned(),
        mints_confirmed: 0,
        ..gold()
    };
    let fresh = OwnedAsset {
        asset_id: aid("fre5"),
        name: "FRESH".to_owned(),
        mints_confirmed: 0,
        created_confirmed: false,
        ..gold()
    };
    {
        let mut v = rig.vm.lock().unwrap();
        v.apply_owned_assets(vec![owned(gold()), owned(silver), owned(fresh)]);
        v.apply_assets(
            vec![
                bal(GOLD, "GOLD", 2, 1_250_000_000),
                bal("held", "HELD", 0, 300_000_000),
            ],
            verified(&[GOLD, "held", "silv"]),
        );
    }
    rig.flush();
    let row =
        |n: &str, a: &str, c: &str, y: bool| (n.to_owned(), a.to_owned(), c.to_owned(), false, y);
    let mut rows = rig.rows();
    rows.sort();
    let mut want = vec![
        row("FRESH", "0 FRESH", "Waiting for the first block", true),
        row("GOLD", "12.5 GOLD", "", true),
        row("HELD", "3 HELD", "", false),
        row("SILVER", "0 SILVER", "", true),
    ];
    want.sort();
    assert_eq!(rows, want);
    // The marks are on screen: one `Yours` badge per owned row.
    let badges = rig.boxes("AssetListRow::yours-badge");
    assert_eq!(badges.len(), 3, "{badges:?}");
    assert!(badges.iter().all(|b| b.2 > 0.0 && b.3 > 0.0), "{badges:?}");
}

/// A row of a zero-balance owned asset opens its page with the owner block,
/// and the page has no Send (the wallet holds none).
#[test]
fn a_zero_balance_owned_row_opens_its_page() {
    let rig = Rig::new(1024.0, 700.0);
    {
        let mut v = rig.vm.lock().unwrap();
        v.apply_owned_assets(vec![owned(OwnedAsset {
            mints_confirmed: 0,
            ..gold()
        })]);
        v.apply_assets(Vec::new(), verified(&[GOLD]));
    }
    rig.flush();
    assert_eq!(rig.rows().len(), 1);
    click(rig.app.as_ref(), &rig.find("Open asset details"));
    rig.flush();
    assert_eq!(rig.route(), Screen::AssetDetail);
    assert!(rig.shown("You own this asset"));
    assert!(rig.shown("Minted: 0 of 10 mints (0 GOLD of 10,000 GOLD)"));
    assert!(!rig.shown("Send"), "nothing to send");
    rig.press_mint("Mint 1,000 GOLD");
}

/// A wallet that owns nothing (a watch-only one: Core lists none) shows no
/// mark and no owner block; a fetch whose owned query failed (a locked
/// wallet) keeps the last list.
#[test]
fn no_owned_asset_shows_no_block_and_a_failed_query_keeps_the_list() {
    let rig = Rig::on_gold(gold());
    assert!(rig.shown("You own this asset"));
    let tx = rig.vm.lock().unwrap().results_sender();
    let fetch = |owned: Option<Vec<OwnedRow>>| VmResult::Assets {
        balances: vec![bal(GOLD, "GOLD", 2, 1_250_000_000)],
        sources: verified(&[GOLD]),
        owned,
        recent: Vec::new(),
        tip: 0,
    };
    tx.send(fetch(None)).unwrap();
    assert!(rig.vm.lock().unwrap().pump_results());
    rig.flush();
    assert!(rig.shown("You own this asset"), "a failed query keeps it");
    tx.send(fetch(Some(Vec::new()))).unwrap();
    assert!(rig.vm.lock().unwrap().pump_results());
    rig.flush();
    assert!(!rig.shown("You own this asset"));
    assert!(!rig.shown("Mint 1,000 GOLD"));
    press_key(rig.app.as_ref(), Key::Escape);
    rig.flush();
    assert_eq!(rig.route(), Screen::Assets);
    assert!(!rig.rows()[0].4, "not marked");
}

/// Row fix (asset-names shots): a name longer than the row keeps the name and
/// the amount inside the row at 1024x700 and at the minimum window, the
/// amount at the row's right edge with the number's start in view.
#[test]
fn a_long_name_keeps_the_amount_inside_the_row() {
    for (w, h) in [(1024.0, 700.0), (720.0, 600.0), (480.0, 360.0)] {
        let rig = Rig::new(w, h);
        rig.vm
            .lock()
            .unwrap()
            .apply_assets(vec![bal("10n6", LONG, 0, 500_000_000)], verified(&["10n6"]));
        rig.flush();
        let rows: Vec<Bx> =
            ElementHandle::find_by_element_type_name(rig.app.as_ref(), "AssetListRow")
                .map(|e| Bx::of(&e))
                .collect();
        assert_eq!(rows.len(), 1);
        let (rx, _, rw, _) = rig.one_box("AssetListRow::touch");
        assert!(rx >= 0.0 && rx + rw <= w + 0.5, "the row is in the window");
        let narrow = !rig.boxes("AssetListRow::title-n").is_empty();
        let (title, amount) = if narrow {
            ("AssetListRow::title-n", "AssetListRow::amount-n")
        } else {
            ("AssetListRow::title-w", "AssetListRow::amount-w")
        };
        let (tx, _, tw, _) = rig.one_box(title);
        let (ax, _, aw, _) = rig.one_box(amount);
        let right = rx + rw;
        assert!(
            tw > 40.0 && tx + tw <= right,
            "{w}: title {tx}+{tw} in {right}"
        );
        assert!(
            aw > 40.0 && ax + aw <= right,
            "{w}: the amount {ax}+{aw} stays inside the row's right edge {right}"
        );
        if !narrow {
            assert!(tx + tw <= ax + 0.5, "{w}: the name ends before the amount");
            assert!(
                right - (ax + aw) < 24.0,
                "{w}: the amount keeps its place at the right edge"
            );
        }
    }
}

// ── 2. the owner block ──────────────────────────────────────────────────────

/// The block: supply and mints used, the owner address, the target, and the
/// outside line for an external target only.
#[test]
fn the_owner_block_names_the_outside_target_only() {
    let rig = Rig::on_gold(gold());
    assert!(rig.shown("You own this asset"));
    assert!(rig.shown("Minted: 1 of 10 mints (1,000 GOLD of 10,000 GOLD)"));
    assert!(rig.shown(&format!("Owner {OWN}")));
    assert!(rig.shown("Mint to Same as owner"));
    let outside = format!("Minted to {OTHER_SHORT} · outside this wallet");
    assert!(!rig.shown(&outside));
    // Another address of this wallet: no outside line.
    let to_other = OwnedAsset {
        target: addr(OTHER),
        ..gold()
    };
    let ours = OwnedRow::from_core(vec![to_other.clone()], &[addr(OWN), addr(OTHER)]);
    rig.vm.lock().unwrap().apply_owned_assets(ours);
    rig.flush();
    assert!(rig.shown(&format!("Mint to {OTHER}")));
    assert!(!rig.shown(&outside), "a target of ours is not outside");
    // Not this wallet's: the line shows.
    rig.vm
        .lock()
        .unwrap()
        .apply_owned_assets(vec![owned(to_other)]);
    rig.flush();
    assert!(rig.shown(&format!("Mint to {OTHER}")));
    assert!(rig.shown(&outside));
}

/// Mint is off with its reason; a click on it asks Core for nothing.
#[test]
fn mint_is_off_with_its_reason() {
    let cases: [(&str, OwnedAsset, &str); 4] = [
        (
            "not in a block yet",
            OwnedAsset {
                created_confirmed: false,
                mints_confirmed: 0,
                ..gold()
            },
            "Waiting for the asset's first block.",
        ),
        (
            "a mint is out",
            OwnedAsset {
                mint_pending: true,
                ..gold()
            },
            "A mint is waiting for a block.",
        ),
        (
            "all used",
            OwnedAsset {
                mints_confirmed: 10,
                ..gold()
            },
            "All 10 mints are used.",
        ),
        // The order is Core's: a used-up asset says so, also when a mint of
        // it is still out somewhere.
        (
            "waiting wins over used",
            OwnedAsset {
                mint_pending: true,
                mints_confirmed: 10,
                ..gold()
            },
            "A mint is waiting for a block.",
        ),
    ];
    for (what, a, reason) in cases {
        let rig = Rig::on_gold(a);
        assert!(rig.shown(reason), "{what}: the reason shows");
        click_disabled(rig.app.as_ref(), &rig.find("Mint 1,000 GOLD"));
        rig.flush();
        assert_eq!(rig.mints(), 0, "{what}: no draft");
        assert_eq!(rig.route(), Screen::AssetDetail, "{what}");
    }
}

/// The wallet behind the tip: off with the sync sentence while any sync step
/// runs or blocks are left unscanned, on again by itself at the tip.
#[test]
fn mint_follows_the_sync_state() {
    let rig = Rig::on_gold(gold());
    let mint = || rig.find("Mint 1,000 GOLD").accessible_enabled();
    assert_eq!(mint(), Some(true), "synced: on");
    assert!(!rig.shown(asset_mint::NOT_SYNCED));
    for (phase, gap) in [
        (SyncPhase::Scanning, None),
        (SyncPhase::SteadyState, Some(500)),
    ] {
        rig.sync(phase, gap);
        assert!(rig.shown(asset_mint::NOT_SYNCED), "{phase:?} {gap:?}");
        click_disabled(rig.app.as_ref(), &rig.find("Mint 1,000 GOLD"));
        rig.flush();
        assert_eq!(rig.mints(), 0);
    }
    rig.sync(SyncPhase::SteadyState, None);
    assert_eq!(mint(), Some(true), "at the tip: on by itself");
    rig.press_mint("Mint 1,000 GOLD");
}

/// P6-AS9b (review F4): synced with a scan that has no state yet, or is not
/// settled, is not synced for a mint — as Core reads it. The page follows on
/// the tick.
#[test]
fn mint_waits_for_a_settled_scan() {
    let rig = Rig::on_gold(gold());
    let mint = || rig.find("Mint 1,000 GOLD").accessible_enabled();
    let scan = |s: Option<ScanState>| {
        rig.vm.lock().unwrap().set_scan_state_seam(s);
        mock_elapsed_time(Duration::from_millis(200));
        rig.flush();
    };
    assert_eq!(mint(), Some(true), "settled: on");
    for s in [
        None,
        Some(ScanState::Initial),
        Some(ScanState::Recheck),
        Some(ScanState::CatchUp),
    ] {
        scan(s);
        assert!(rig.shown(asset_mint::NOT_SYNCED), "{s:?}");
        click_disabled(rig.app.as_ref(), &rig.find("Mint 1,000 GOLD"));
        rig.flush();
        assert_eq!(rig.mints(), 0, "{s:?}");
        scan(Some(ScanState::Settled));
        assert_eq!(mint(), Some(true), "settled again: on by itself");
    }
}

/// P6-AS9b (review F2): a closed sheet and an unlock on an asset page read
/// what the wallet owns again (a mint may be out since).
#[test]
fn a_closed_sheet_and_an_unlock_read_the_assets_again() {
    let rig = Rig::on_gold(gold());
    let reads = || rig.vm.lock().unwrap().assets_refreshes();
    rig.open_sheet(mint_draft(&gold(), true));
    let before = reads();
    click(rig.app.as_ref(), &rig.find("Cancel"));
    rig.flush();
    assert_eq!(rig.route(), Screen::AssetDetail);
    assert_eq!(reads(), before + 1, "the sheet's Cancel");

    // The strip's padlock (the rig's wallet was never unlocked here).
    click(rig.app.as_ref(), &rig.find("Wallet locked"));
    mock_elapsed_time(Duration::from_millis(400));
    rig.flush();
    assert_eq!(rig.route(), Screen::Lock);
    let before = reads();
    type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
    click(rig.app.as_ref(), &rig.find("Unlock"));
    let tx = rig.vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::Unlock(Ok(())));
    mock_elapsed_time(Duration::from_millis(400));
    rig.flush();
    assert_eq!(rig.route(), Screen::AssetDetail, "back on the page");
    assert_eq!(reads(), before + 1, "the unlock");
}

/// Before the first sync answer the wallet is not synced.
#[test]
fn mint_is_off_before_the_first_sync_answer() {
    let rig = Rig::new(1024.0, 900.0);
    // A fresh VM with no sync line at all.
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::LogicalSize::new(1024.0, 900.0));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Assets,
    )));
    vm.lock().unwrap().start();
    vm::wire(&app, &vm);
    let fresh = Rig { app, vm, ..rig };
    fresh.open_owned(gold());
    assert!(fresh.shown(asset_mint::NOT_SYNCED));
    assert_eq!(
        fresh.find("Mint 1,000 GOLD").accessible_enabled(),
        Some(false)
    );
}

/// Unverified metadata: the page's own reason (Core wrote the owned asset's
/// verified row, so this is an asset whose row is missing).
#[test]
fn mint_is_off_for_unverified_metadata() {
    let rig = Rig::new(1024.0, 900.0);
    {
        let mut v = rig.vm.lock().unwrap();
        v.apply_owned_assets(vec![owned(gold())]);
        v.apply_assets(
            vec![bal(GOLD, "GOLD", 2, 1_250_000_000)],
            HashMap::from([(aid(GOLD), MetaSource::Unverified)]),
        );
        v.open_asset_detail(aid(GOLD));
    }
    rig.flush();
    assert!(rig.shown(asset_mint::UNVERIFIED));
    click_disabled(rig.app.as_ref(), &rig.find("Mint 1,000 GOLD"));
    assert_eq!(rig.mints(), 0);
}

// ── 3. the review sheet ─────────────────────────────────────────────────────

/// Mint → the sheet with exactly what Core drafted; a double click on Confirm
/// mints once; the success lands on Home and frees the shared sheet.
#[test]
fn a_double_click_on_confirm_mints_once() {
    let rig = Rig::on_gold(gold());
    rig.press_mint("Mint 1,000 GOLD");
    // The draft is out: the button waits, a second press asks nothing.
    click_disabled(rig.app.as_ref(), &rig.find("Mint 1,000 GOLD"));
    rig.flush();
    assert_eq!(rig.mints(), 1, "one draft");
    assert_eq!(*rig.door.mints.lock().unwrap(), vec![aid(GOLD)]);
    rig.deliver(Ok(mint_draft(&gold(), true)));
    assert_eq!(rig.route(), Screen::SendReview);

    assert!(rig.shown("Mint GOLD"), "the title");
    let row = |l: &str, v: &str| (l.to_owned(), v.to_owned());
    assert_eq!(
        rig.issue_rows(),
        vec![
            row("You receive", "1,000 GOLD"),
            row("Mint", "2 of 10"),
            row("Mint fee", "100 RTM"),
            row("Network fee", "0.00001234 RTM"),
        ]
    );
    for l in ["You receive 1,000 GOLD", "Mint 2 of 10", "Mint fee 100 RTM"] {
        assert!(rig.shown(l), "{l} is on screen");
    }
    assert!(rig.shown("Total 100.00001234"), "both fees");
    assert!(!rig.shown("Confirm and send"));
    assert!(
        !rig.shown("Miner fee 0.00001234 RTM"),
        "the send's fee rows"
    );
    let g = rig.app.global::<rl_gui::SendReview>();
    assert_eq!(g.get_output_rows().row_count(), 0, "no output rows");
    let warnings = rig.review.lock().unwrap().warnings();
    assert_eq!(warnings, vec!["a warning the user should read".to_owned()]);

    let b = rig.confirm_button();
    assert_eq!(b.accessible_enabled(), Some(false), "no password yet");
    type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
    rig.flush();
    let b = rig.confirm_button();
    click(rig.app.as_ref(), &b);
    b.mock_single_click(PointerEventButton::Left);
    rig.flush();
    press_key(rig.app.as_ref(), Key::Return);
    rig.flush();
    assert_eq!(rig.confirms(), 1, "one mint");
    assert_eq!(*rig.door.confirms.lock().unwrap(), vec![DraftId(7)]);

    rig.land(Ok(Txid::of(&[7])));
    assert_eq!(rig.route(), Screen::Home);
    let toast = rig.app.get_toast_message().to_string();
    assert!(toast.starts_with("Sent"), "{toast}");
    let r = rig.review.lock().unwrap();
    assert!(!r.is_asset() && r.issue().is_none(), "the sheet is free");
}

/// A target outside the wallet: the sheet says where the units go.
#[test]
fn the_sheet_names_an_outside_target() {
    let a = OwnedAsset {
        target: addr(OTHER),
        ..gold()
    };
    let rig = Rig::on_gold(a.clone());
    rig.open_sheet(mint_draft(&a, false));
    let rows = rig.issue_rows();
    assert_eq!(
        rows[..2],
        [
            (
                "Minted to".to_owned(),
                format!("{OTHER_SHORT} · outside this wallet")
            ),
            ("Amount".to_owned(), "1,000 GOLD".to_owned()),
        ]
    );
    assert!(!rig.shown("You receive 1,000 GOLD"));
}

/// The keyboard's confirm is Return on the focused button (the sheet's own
/// rule: Return in the password box sends nothing), once for a double press.
#[test]
fn return_on_the_button_confirms_once() {
    let rig = Rig::on_gold(gold());
    rig.open_sheet(mint_draft(&gold(), true));
    type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
    press_key(rig.app.as_ref(), Key::Return);
    rig.flush();
    assert_eq!(rig.confirms(), 0, "Return in the box, as for an asset send");
    rig.tab_to(&rig.confirm_button(), "Mint");
    press_key(rig.app.as_ref(), Key::Return);
    press_key(rig.app.as_ref(), Key::Return);
    rig.flush();
    assert_eq!(rig.confirms(), 1);
}

/// Cancel and Escape leave nothing behind: no confirm, no draft, no mint
/// context, the page as it was; the next press is a new draft.
#[test]
fn cancel_and_escape_keep_nothing() {
    for escape in [false, true] {
        let rig = Rig::on_gold(gold());
        for _ in 0..2 {
            rig.open_sheet(mint_draft(&gold(), true));
            type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
            if escape {
                press_key(rig.app.as_ref(), Key::Escape);
            } else {
                click(rig.app.as_ref(), &rig.find("Cancel"));
            }
            rig.flush();
            assert_eq!(rig.route(), Screen::AssetDetail, "escape {escape}");
            {
                let r = rig.review.lock().unwrap();
                assert!(r.draft_id().is_none() && r.issue().is_none() && !r.is_asset());
            }
            let g = rig.app.global::<rl_gui::SendReview>();
            assert!(g.get_issue_title().is_empty() && !g.get_sheet_open());
            assert_eq!(g.get_issue_rows().row_count(), 0);
            assert!(!rig.shown(asset_mint::NOT_SYNCED));
        }
        assert_eq!(rig.confirms(), 0);
        assert_eq!(rig.mints(), 2);
    }
}

/// A draft whose page is gone (or shows another asset) opens nothing and
/// leaves no mint context behind for the next asset sheet.
#[test]
fn a_draft_that_lands_after_the_page_is_left_opens_nothing() {
    let rig = Rig::on_gold(gold());
    rig.press_mint("Mint 1,000 GOLD");
    press_key(rig.app.as_ref(), Key::Escape);
    rig.flush();
    assert_eq!(rig.route(), Screen::Assets);
    rig.deliver(Ok(mint_draft(&gold(), true)));
    assert_eq!(rig.route(), Screen::Assets, "no sheet over the list");
    {
        // P6-AS9b (review F3): and no asset context for the next send sheet.
        let r = rig.review.lock().unwrap();
        assert!(r.draft_id().is_none() && r.issue().is_none() && !r.is_asset());
    }
    // The page works again.
    rig.vm.lock().unwrap().open_asset_detail(aid(GOLD));
    rig.flush();
    rig.open_sheet(mint_draft(&gold(), true));
}

// ── 4. refusals ─────────────────────────────────────────────────────────────

/// A refused draft shows Core's own sentence under the button, which works
/// again: nothing looks dead.
#[test]
fn a_refused_draft_shows_cores_sentence_on_the_page() {
    let sentence = |s: &str| (CoreError::Other(s.to_owned()), s.to_owned());
    let cases = [
        sentence(
            "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.",
        ),
        sentence("The network has asset creation switched off right now. Try again later."),
        sentence(
            "The network's asset fee is 300 RTM, above this wallet's limit of 255 RTM. Nothing was sent.",
        ),
        sentence("Not enough RTM. You need 101 RTM for the fee."),
        sentence("This is a watch-only wallet, so it can't create or mint assets."),
        sentence("The wallet could not confirm it holds the owner key. Nothing was sent."),
        sentence("This wallet doesn't own this asset, so it can't mint it."),
        sentence("A mint is waiting for a block."),
        sentence("Waiting for the asset's first block."),
        sentence("All 10 mints are used."),
        (CoreError::StillSyncing, asset_mint::NOT_SYNCED.to_owned()),
        // Anything else: the send's words.
        (
            CoreError::WalletLocked,
            confirm_error_message(&CoreError::WalletLocked),
        ),
        (
            CoreError::Other("disk on fire".to_owned()),
            confirm_error_message(&CoreError::Other("disk on fire".to_owned())),
        ),
    ];
    let rig = Rig::on_gold(gold());
    for (e, text) in cases {
        rig.press_mint("Mint 1,000 GOLD");
        rig.deliver(Err(e.clone()));
        assert_eq!(rig.route(), Screen::AssetDetail, "{e:?}");
        assert!(rig.shown(&text), "{e:?}: {text}");
        assert!(rig.review.lock().unwrap().issue().is_none(), "{e:?}");
        assert!(!rig.app.get_toast_visible(), "{e:?}: the page says it");
    }
    // The next press takes the line away.
    rig.press_mint("Mint 1,000 GOLD");
    assert!(!rig.shown("Send failed: disk on fire"));
    // A refusal after the page was left is a toast.
    press_key(rig.app.as_ref(), Key::Escape);
    rig.flush();
    rig.deliver(Err(CoreError::StillSyncing));
    assert_eq!(rig.route(), Screen::Assets);
    assert_eq!(rig.app.get_toast_message().as_str(), asset_mint::NOT_SYNCED);
}

/// A confirm the network or Core refused: Core's own sentence in the toast
/// (never the send's wrapper around it), the sheet closed, nothing left; a
/// mint that may still go through is never called failed.
#[test]
fn a_refused_confirm_shows_cores_sentence() {
    let reject = |s: &str| {
        (
            CoreError::BroadcastRejected {
                reason: s.to_owned(),
                fee: false,
            },
            s.to_owned(),
        )
    };
    let own = |s: &str| (CoreError::Other(s.to_owned()), s.to_owned());
    let kept = format!(
        "{} (tx: bad-txns). {}.",
        rl_core::broadcast::REFUSED_BY_TWO_PEERS,
        rl_core::broadcast::MAY_STILL_GO_THROUGH
    );
    let cases = [
        reject("All mints of GOLD are already used. Nothing was spent."),
        reject("The network's asset fee just changed. Nothing was spent. Try again in a minute."),
        reject(
            "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.",
        ),
        reject(
            "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.",
        ),
        reject("The network did not accept this. Nothing was spent. (bad-new-asset-x)"),
        own("The asset fee changed while you were reviewing. Nothing was sent. Review again."),
        own("The asset's mints changed while you were reviewing. Nothing was sent. Review again."),
        (CoreError::Other(kept.clone()), kept),
        // A reject in words that are not an issue's: the send's message.
        (
            CoreError::BroadcastRejected {
                reason: "64: dust".to_owned(),
                fee: false,
            },
            confirm_error_message(&CoreError::BroadcastRejected {
                reason: "64: dust".to_owned(),
                fee: false,
            }),
        ),
    ];
    for (e, text) in cases {
        let rig = Rig::on_gold(gold());
        rig.open_sheet(mint_draft(&gold(), true));
        type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
        click(rig.app.as_ref(), &rig.confirm_button());
        rig.flush();
        assert_eq!(rig.confirms(), 1);
        rig.land(Err(e.clone()));
        let toast = rig.app.get_toast_message().to_string();
        assert_eq!(toast, text, "{e:?}");
        assert!(!toast.contains("failed"), "{toast}");
        assert_ne!(rig.route(), Screen::SendReview, "{e:?}: the sheet closed");
        assert!(rig.review.lock().unwrap().issue().is_none(), "{e:?}");
    }
}

/// The refusals the sheet keeps (a wrong password) stay on it, as for an
/// asset send.
#[test]
fn a_wrong_password_keeps_the_sheet() {
    let rig = Rig::on_gold(gold());
    rig.open_sheet(mint_draft(&gold(), true));
    type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
    click(rig.app.as_ref(), &rig.confirm_button());
    rig.flush();
    rig.land(Err(CoreError::WrongPassword));
    assert_eq!(rig.route(), Screen::SendReview);
    assert!(rig.shown("Mint GOLD"), "still the mint");
    let g = rig.app.global::<rl_gui::SendReview>();
    assert_eq!(g.get_confirm_error().as_str(), "Wrong password");
    type_into(rig.app.as_ref(), &rig.find("Password"), PASSWORD);
    click(rig.app.as_ref(), &rig.confirm_button());
    rig.flush();
    assert_eq!(rig.confirms(), 2, "Confirm works again");
}

/// A send that is not a mint keeps the send's words for the same refusals.
#[test]
fn the_mint_words_are_the_mints_only() {
    let e = CoreError::BroadcastRejected {
        reason: "All mints of GOLD are already used. Nothing was spent.".to_owned(),
        fee: false,
    };
    assert_ne!(mint_error_message(&e), confirm_error_message(&e));
    let rig = Rig::new(1024.0, 700.0);
    let r = rig.review.lock().unwrap();
    assert_eq!(r.refusal_message(DraftId(7), &e), confirm_error_message(&e));
}

// ── 5. the minimum window, the keyboard, the look ───────────────────────────

/// 480x360 with the longest name and an outside target: every line of the
/// owner block is inside the window's width, the page scrolls to the Mint
/// button, and the sheet's title and rows scroll while its Mint stays in view.
#[test]
fn the_block_and_the_sheet_fit_the_minimum_window() {
    let a = OwnedAsset {
        name: LONG.to_owned(),
        target: addr(OTHER),
        ..gold()
    };
    let rig = Rig::new(480.0, 360.0);
    rig.open_owned(a.clone());
    let label = "Mint 1,000 ULTRALONGA…X8E3W2";
    // Wide enough to see the whole page at once, at the narrow width.
    rig.size(480.0, 1800.0);
    for id in [
        "name-t",
        "unit-t",
        "owner-card",
        "owner-title-t",
        "minted-t",
        "owner-t",
        "target-t",
        "outside-t",
        "mint-b",
    ] {
        let (x, _, w, h) = rig.one_box(&format!("AssetDetailScreen::{id}"));
        assert!(w > 0.0 && h > 0.0, "{id} renders");
        assert!(x >= 15.5 && x + w <= 464.5, "{id}: {x}+{w}");
    }
    let (_, cy, _, ch) = rig.one_box("AssetDetailScreen::owner-card");
    let (_, by, _, bh) = rig.one_box("AssetDetailScreen::mint-b");
    assert!(by + bh <= cy + ch, "the button is inside its card");
    let (_, oy, _, oh) = rig.one_box("AssetDetailScreen::outside-t");
    assert!(oy + oh <= by, "the lines stack");
    rig.size(480.0, 360.0);
    let b = rig.wheel_to("AssetDetailScreen::flick", label);
    click(rig.app.as_ref(), &b);
    rig.flush();
    assert_eq!(rig.mints(), 1);
    rig.deliver(Ok(mint_draft(&a, false)));
    assert_eq!(rig.route(), Screen::SendReview);
    let (x, y, w, h) = rig.one_box("SendReviewSheet::confirm-btn");
    assert!(
        x >= 0.0 && x + w <= 480.0 && y >= 0.0 && y + h <= 360.0,
        "{x} {y} {w} {h}"
    );
    let m = rig.wheel_to("SendReviewSheet::flick", "Mint 2 of 10");
    let (p, s) = (m.absolute_position(), m.size());
    assert!(p.x >= 0.0 && p.x + s.width <= 480.0);
    rig.size(480.0, 2400.0);
    for (x, _, w, h) in rig
        .boxes("SendReviewSheet::issue-value")
        .into_iter()
        .chain(rig.boxes("SendReviewSheet::title-t"))
    {
        assert!(w > 0.0 && h > 0.0 && x >= 0.0 && x + w <= 480.0, "{x}+{w}");
    }
}

/// Tab reaches Mint, with its ring, before the page's Send form; Return on it
/// is the press.
#[test]
fn tab_reaches_mint_before_the_send_form() {
    let rig = Rig::on_gold(gold());
    let at = Bx::of(&rig.find("Mint 1,000 GOLD"));
    let form = Bx::of(&rig.find("Address"));
    for _ in 0..40 {
        press_key(rig.app.as_ref(), Key::Tab);
        mock_elapsed_time(Duration::from_millis(10));
        let r = rings(rig.app.as_ref());
        assert!(
            !r.iter().any(|b| b.marks(&form)),
            "the form came before Mint"
        );
        if r.first().is_some_and(|b| b.marks(&at)) {
            press_key(rig.app.as_ref(), Key::Return);
            rig.flush();
            assert_eq!(rig.mints(), 1, "Return pressed it");
            return;
        }
    }
    panic!("Tab never reached Mint");
}
