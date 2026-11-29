//! ASSETS LIVE e2e (P5-A4-2): create, mint and send an asset on the regtest
//! harness; the UI wallet shows it and can send it back.
//!
//! One child process (the test binary re-executes itself with
//! `RL_ASSET_PHASE` set), mirroring `ui_send_live.rs`:
//!
//! 1. A fresh wallet created THROUGH the UI (the onboarding form), funded
//!    260 RTM by the harness (`fund` + `mine-tx` + `settle`).
//! 2. On the harness (faucet node): `create-asset` (decimals 4) +
//!    `mint-asset` + `send-asset 25` to the wallet's receive address,
//!    mined and settled. Regtest assets have an EMPTY `referenceHash`
//!    (regtest has no IPFS), so the preview can only reach its not-a-CID
//!    terminal state.
//! 3. While NO Core holds the wallet DB (between core#1 and core#2): seed
//!    the `verified` `asset_meta` row (direct SQL, the `e2e_assets.rs`
//!    ~446 stand-in for the resolver — regtest has no Electrum server, so
//!    the resolver can't verify there; mainnet-ro covers the real
//!    resolver, P4F-5). `draft_asset_send` refuses to spend an asset
//!    whose decimals are not verified, so without the row the send below
//!    would be refused.
//! 4. The wallet (a clean core#2 scan) shows the row VERIFIED on the
//!    Assets screen; a row tap opens the detail, where the REAL-Core IPFS
//!    preview pipeline reaches its TERMINAL state — never "loading" and
//!    never "consent". P5-A4-F1: the reference hash now comes from the
//!    seeded VERIFIED metadata row (the ledger decode is gone — spec 06
//!    keeps the creating tx only for own-created assets, which made the
//!    old lookup error for every RECEIVED asset). The seeded row carries
//!    the regtest asset's empty `referenceHash`, which is not a CID, so
//!    regtest's terminal is "no-preview" (`NotACid`). The consent path is
//!    unreachable live (no CID ever parses here) and is headless-tested
//!    in `ui_assets.rs`.
//! 5. The asset is sent BACK through the detail's form (address + amount)
//!    → the SAME review sheet as the plain send flow (route 10) → password
//!    → Confirm and send → the toast carries the txid and the harness sees
//!    it in node0's mempool.
//! 6. P6-AS9b, P6-AS10: the wallet creates its own asset from the create
//!    form (the name check switched off by its Settings row: nothing here
//!    asks the public explorer), through the review sheet; the
//!    Assets list shows it (`Yours`, waiting for its block), its page keeps
//!    Mint off until the block; a second create of the same name is refused
//!    by the network (S-E1) with nothing spent and the form as it was;
//!    then Mint → the review sheet → Confirm; the
//!    page says the mint is waiting, and after its block the mint count and
//!    the balance have grown. Core accepting both txs into blocks is the
//!    judge (`mine-tx`).
//!
//! The testing backend has NO event loop (`init_no_event_loop`): the
//! review sheet's confirm closure hops through `invoke_from_event_loop`,
//! which can't run here, so [`LiveDoor`] tees the confirm result into a
//! channel and the test applies it with the SAME public functions the
//! closure would call (`send::finish_confirm`, the asset sheet's
//! `ReviewSheetClosed` marker through the VM's result channel, the form's
//! `end_draft`). The asset DRAFT needs no tee: production posts its
//! result on the VM's result channel (`VmResult::AssetDraft`), which the
//! pump applies. Every `Core` call underneath stays real: the asset
//! draft, the confirm, the P2P broadcast, the sync, and the preview
//! pipeline (settings gate → CID parse → outcome, decoded off the Slint
//! thread on the Core runtime).
//!
//! Decision 2 (card): no harness → the `E2E-SKIP:` marker and a pass (G0
//! allows it, G1 fails); the harness comes down at the end of the parent,
//! on panic included (`HarnessDown`).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::api::{CoreError, DraftId, SecretString};
use rl_core::{Chain, Params, Txid};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, assets, send};
use slint::ComponentHandle;
use slint::Model;

mod support;
use support::input::user_click;
use support::*;

/// The vault password shared by the wallet this test creates (a test
/// constant, never printed — closed lane).
const PASSWORD: &str = "Gu7$hYp2!kMz";
/// Funding amount (RTM) for the created wallet: the send-back's fee, and the
/// 100 RTM network fee of a create and of a mint (P6-AS10).
const FUND_RTM: f64 = 260.0;
/// The asset quantity the faucet sends to the wallet (whole units; the
/// asset uses decimals 4, plain digits are a valid amount).
const ASSET_QTY: &str = "25";
/// The quantity the UI sends back to the faucet (in the asset's units).
const SEND_BACK: &str = "5";
/// How long a live balance may take to converge (header sync + the
/// IS-locked funding tx).
const BALANCE_WAIT: Duration = Duration::from_secs(240);
/// P6-W29: the parent's bound on the phase child (a green run takes a few
/// minutes; one child hung 45 minutes with no output).
/// P6-AS10: plus the own asset's create and mint (two blocks, two confirms).
const CHILD_DEADLINE: Duration = Duration::from_secs(1_200);

// ---------------------------------------------------------------------------
// harness plumbing (the ui_send_live.rs shape)

// ---------------------------------------------------------------------------
// small helpers

// ---------------------------------------------------------------------------
// the harness ASSET verbs (the faucet node mints; the wallet's address is
// the destination — the e2e_assets.rs verb shape)

/// The last `txid=<64 hex>` in an asset-verb output (bare or dict forms).
fn parse_txid(out: &str) -> String {
    let marker = "txid=";
    let pos = out
        .rfind(marker)
        .unwrap_or_else(|| panic!("no txid= marker in asset-verb output:\n{out}"));
    let rest = &out[pos + marker.len()..];
    let mut runs: Vec<(usize, usize)> = Vec::new(); // (byte start, len)
    let mut start: Option<usize> = None;
    for (i, ch) in rest.char_indices() {
        if ch.is_ascii_hexdigit() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            runs.push((s, i - s));
        }
    }
    if let Some(s) = start {
        runs.push((s, rest.len() - s));
    }
    for (s, len) in runs.into_iter().rev() {
        if len >= 64 {
            return rest[s..s + 64].to_string();
        }
    }
    panic!("no 64-char txid after txid= in asset-verb output:\n{out}");
}

/// `create-asset NAME [opts…]` → the creating txid (the faucet mints the
/// asset; regtest assets carry an EMPTY `referenceHash`).
fn create_asset(name: &str, opts: &[&str]) -> String {
    let mut verb = vec!["create-asset", name];
    verb.extend_from_slice(opts);
    let out = xtask_regtest(&verb);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("create-asset ok") {
        panic!(
            "create-asset {name} {opts:?} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    let id = parse_txid(&s);
    mark(&format!("created asset {name} (txid {id})"));
    id
}

/// `mint-asset ASSETID`: mint the distribution `amount` to the faucet.
fn mint_asset(asset_id: &str) {
    let out = xtask_regtest(&["mint-asset", asset_id]);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("mint-asset ok") {
        panic!(
            "mint-asset {asset_id} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    mark(&format!("minted {asset_id} to the faucet"));
}

/// `send-asset ASSETID QTY ADDRESS` → the send txid.
fn send_asset(asset_id: &str, qty: &str, addr: &str) -> String {
    let out = xtask_regtest(&["send-asset", asset_id, qty, addr]);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("send-asset ok") {
        panic!(
            "send-asset {asset_id} {qty} {addr} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    parse_txid(&s)
}

/// Write a `verified` `asset_meta` row into the wallet DB (python3 + its
/// stdlib sqlite3 — rl-gui's dev deps are closed). THE RESOLVER'S STAND-IN:
/// regtest has no Electrum server, so the resolver can't verify there — the
/// test writes the same `verified` row the resolver's rung 2 would have
/// written (the `e2e_assets.rs` ~446 shape); mainnet-ro covers the real
/// resolver (P4F-5). `draft_asset_send` refuses to spend an asset whose
/// decimals are not verified (spec 06 §3.6), so without this row the
/// send-back below would be refused. Runs only while no Core holds the DB
/// open (core#1 is stopped by the time this runs).
fn seed_verified_meta(dir: &Path, asset_id: &str, name: &str, decimals: u8) {
    let db = dir
        .join("regtest")
        .join("wallets")
        .join("live-asset.sqlite");
    assert!(
        db.is_file(),
        "the wallet DB must exist before the seed: {}",
        db.display()
    );
    // The values ride argv, not the script text: the asset id and name come
    // from RPC output, and passing them as arguments keeps every quote out
    // of the embedded Python one-liner.
    let script = r#"
import sqlite3, sys
db, aid, name, dec = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
conn = sqlite3.connect(db)
sql = (
    "INSERT INTO asset_meta (asset_id, name, decimals, is_unique, reference_hash, source) "
    "VALUES (?, ?, ?, 0, '', 'verified') ON CONFLICT (asset_id) DO UPDATE SET "
    "name = excluded.name, decimals = excluded.decimals, "
    "is_unique = excluded.is_unique, source = excluded.source"
)
conn.execute(sql, (aid, name, dec))
conn.commit()
conn.close()
"#;
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(db.to_str().expect("the db path is unicode"))
        .arg(asset_id)
        .arg(name)
        .arg(decimals.to_string())
        .output()
        .unwrap_or_else(|e| panic!("python3 not available for the asset_meta seed: {e}"));
    assert!(
        out.status.success(),
        "asset_meta seed failed (db {}):\n{}",
        db.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    mark(&format!(
        "seeded the verified asset_meta row for {asset_id}"
    ));
}

// ---------------------------------------------------------------------------
// the door: real `Core` calls, the confirm result teed (the event-loop hop
// cannot run — the testing backend has no event loop, so the sheet's
// confirm closure never fires; the test applies the SAME result with the
// closure's own public functions). The asset DRAFT needs no tee: its
// result lands on the VM's result channel (the production path), which the
// pump applies.

struct LiveDoor {
    inner: send::CoreDoor,
    confirms: mpsc::Sender<ConfirmResult>,
}

impl LiveDoor {
    fn new(handle: CoreHandle) -> (Arc<Self>, mpsc::Receiver<ConfirmResult>) {
        let (ct, cr) = mpsc::channel();
        (
            Arc::new(Self {
                inner: send::CoreDoor::new(handle),
                confirms: ct,
            }),
            cr,
        )
    }
}

impl send::ReviewDoor for LiveDoor {
    fn draft_send(
        &self,
        req: rl_core::api::SendRequest,
        on_done: Box<dyn FnOnce(Result<rl_core::api::Draft, CoreError>) + Send + 'static>,
    ) {
        self.inner.draft_send(req, on_done);
    }

    fn draft_asset_send(
        &self,
        req: rl_core::api::AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<rl_core::api::Draft, CoreError>) + Send + 'static>,
    ) {
        self.inner.draft_asset_send(req, on_done);
    }

    fn draft_asset_mint(
        &self,
        asset_id: String,
        on_done: Box<dyn FnOnce(Result<rl_core::api::AssetMintDraft, CoreError>) + Send + 'static>,
    ) {
        self.inner.draft_asset_mint(asset_id, on_done);
    }

    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        let tx = self.confirms.clone();
        self.inner.confirm(
            id,
            password,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }
}

/// Wait for one teed confirm result, pumping the app meanwhile.
fn wait_confirm(
    rx: &mpsc::Receiver<ConfirmResult>,
    label: &str,
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) -> ConfirmResult {
    let end = Instant::now() + deadline;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res;
        }
        pump.pass(app, vm, None);
        if Instant::now() >= end {
            panic!(
                "{label}: no result within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Apply a confirm result (the `wire_review` event-loop body — the testing
/// backend has no event loop, so the test applies it here): finish + the
/// asset sheet's `ReviewSheetClosed` marker through the VM's result
/// channel (the closure's job for an ASSET sheet) + the form un-busies.
fn apply_confirm_res(
    app: &Rc<rl_gui::App>,
    appvm: &Rc<Mutex<AppVm>>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: ConfirmResult,
) {
    let asset_sheet = {
        let mut rg = review.lock().expect("review vm lock");
        let asset_sheet = rg.is_asset();
        send::finish_confirm(app, &mut rg, res, false);
        asset_sheet
    };
    if asset_sheet {
        let tx = appvm.lock().expect("vm lock").results_sender();
        let _ = tx.send(rl_gui::vm::VmResult::ReviewSheetClosed);
    }
    let mut sg = send_vm.lock().expect("send vm lock");
    sg.end_draft();
}

/// Wait until the router shows `want` (pumping the app meanwhile).
fn wait_for_route(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    want: Screen,
    deadline: Duration,
    what: &str,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, None);
        if app.get_route_mirror() == want.discriminant() {
            mark(&format!("{what}: route is now {want:?}"));
            return;
        }
        if Instant::now() >= end {
            panic!(
                "{what}: route never reached {want:?} within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The asset row for `name` on the Assets screen:
/// `(amount, caption, unverified)` (P6-UI2d: `ranges` became the row caption).
fn asset_row(app: &rl_gui::App, name: &str) -> Option<(String, String, bool)> {
    let model = app.global::<rl_gui::Assets>().get_rows();
    for i in 0..model.row_count() {
        let r = model.row_data(i)?;
        if r.name.as_str() == name {
            return Some((
                r.amount.as_str().to_owned(),
                r.caption.as_str().to_owned(),
                r.unverified,
            ));
        }
    }
    None
}

/// Wait until the asset row for `name` renders VERIFIED (the seeded row —
/// the amount in the asset's units, no unverified badge).
fn wait_asset_row(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    name: &str,
    deadline: Duration,
) -> (String, String, bool) {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!("asset row {name} never verified within {deadline:?} (last: {last})");
        }
        pump.pass(app, vm, None);
        match asset_row(app, name) {
            Some((amount, caption, unverified)) => {
                last = format!("{amount} {caption} unverified={unverified}");
                if !unverified {
                    mark(&format!("asset row {name} verified: {last}"));
                    return (amount, caption, unverified);
                }
            }
            None => last = "<row not loaded yet>".to_string(),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait until the detail screen's preview LEAVES every non-terminal state
/// (returning the terminal word it landed on). The terminal set is
/// everything except "loading" and "consent": "disabled" (previews off),
/// "no-preview" (`NotACid`), "failed", or a rendered image. The regtest
/// asset lands at "failed" — see the file header.
fn wait_preview_terminal(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!(
                "preview never reached a terminal state within {deadline:?} \
                 (last: {last:?} — stuck in a non-terminal state)"
            );
        }
        pump.pass(app, vm, None);
        let s = app.global::<rl_gui::AssetDetail>().get_preview_state();
        last = s.as_str().to_owned();
        if last != "loading" && last != "consent" {
            mark(&format!("preview reached its terminal state: {last:?}"));
            return last;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait until the detail screen's Send button is enabled (the filled form
/// validates against the verified metadata).
fn wait_send_enabled(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, None);
        if find(app, "Send").accessible_enabled().unwrap_or(false) {
            return;
        }
        if Instant::now() >= end {
            let g = app.global::<rl_gui::AssetDetail>();
            panic!(
                "Send never enabled within {deadline:?} (addr-err={:?} amt-err={:?} \
                 ready={} busy={})",
                g.get_address_error(),
                g.get_amount_error(),
                g.get_send_ready(),
                g.get_send_busy()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// the phase

/// One child process: create the wallet through the UI, build the harness
/// asset (create + mint + send 25 to the wallet, mined), seed the verified
/// metadata row between the two Cores, then — on the clean core#2 scan —
/// show the row VERIFIED, open the detail (the REAL preview pipeline
/// reaches its terminal state) and send the asset back through the SAME
/// review sheet as the plain send flow (form → sheet → confirm → the
/// harness sees the tx in node0's mempool).
fn asset_phase(dir: &Path) {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));

    // ── core#1: the wallet is created through the UI ──
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "asset core#1");
    let (app, appvm) = fresh_app(&handle, Screen::OnboardingCreate);
    let pump = Pumped::start(&handle);
    ui_create_wallet(&app, &appvm, &pump, "live-asset", PASSWORD);
    mark("asset: UI create done; grabbing the receive address, stopping core#1");
    let addr = receive_address(&handle);
    let addr_s = addr.display(&Params::REGTEST).to_string();
    handle.stop();

    // ── the harness asset (no Core involved): create + mint + send to the
    // wallet's address, mined and settled. Regtest assets carry an EMPTY
    // referenceHash — the preview's not-a-CID terminal state is the only
    // reachable one there (mainnet-ro covers a real CID, P4F-5). ──
    // The name is suffixed with the PID: the harness persists between runs
    // and Core rejects a duplicate asset name (the e2e_assets.rs convention).
    let pid = std::process::id();
    let asset_name = format!("ALIVE{pid}");
    let asset_id = create_asset(&asset_name, &["--decimals", "4"]);
    mint_asset(&asset_id);
    let asset_txid = send_asset(&asset_id, ASSET_QTY, &addr_s);
    mark(&format!(
        "sent {ASSET_QTY} {asset_name} to {addr_s} (txid {asset_txid}); mining"
    ));
    mine_tx(&asset_txid);
    settle();

    // ── the verified metadata row (DB closed: core#1 stopped) ──
    seed_verified_meta(dir, &asset_id, &asset_name, 4);

    // ── core#2: a clean startup scan of the created wallet ──
    let handle = start_core(dir.to_path_buf(), connect);
    wait_steady_before_ui(&handle, "asset core#2");
    let (app, appvm) = fresh_app(&handle, Screen::Home);
    let pump = Pumped::start(&handle);
    // The persistent harness chain grows across runs. Once its tip passes
    // the 720-block hidden-tx catch-up window, core#2's startup scan emits
    // the one-shot catch-up WARNING a few steady rounds AFTER the sync
    // already reports steady (gap = tip − wallet floor > 720). It lands in
    // the VM's toast queue; once on screen it would OVERWRITE the confirm's
    // "Sent <txid>" toast, which the send flow shows directly (outside the
    // queue — send.rs `finish_confirm`). Drain any such toast before
    // starting the flow so the confirm's toast is uncontended (Escape
    // dismisses a shown toast — priority 1, no back-stack pop yet here).
    // While tip ≤ 720 the gap can't exceed the window, so no warning comes
    // and the drain is skipped.
    if snapshot_once(&handle).tip_height > 720 {
        let drain_end = Instant::now() + Duration::from_secs(25);
        let mut seen_toast = false;
        let mut quiet_since = Instant::now();
        loop {
            pump.pass(&app, &appvm, None);
            if app.get_toast_visible() {
                seen_toast = true;
                quiet_since = Instant::now();
                appvm.lock().expect("vm lock").escape();
            }
            if seen_toast && quiet_since.elapsed() >= Duration::from_secs(5) {
                break; // the one-shot warning is out
            }
            if Instant::now() >= drain_end {
                break; // none came
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // The production bootstrap reads gui.toml and tells the VMs the chain
    // (main.rs: `set_gui_settings(cfg.network, …)`): the asset send form
    // validates its address against the chain's params — without this the
    // form stays on the Mainnet default and rejects the regtest faucet
    // address.
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
    }
    note_snapshot(&handle);

    // The production bootstrap (src/main.rs, in main's order): the send
    // wiring with the teed door, the asset send wiring, and the IPFS
    // preview wiring with the REAL door (the process CoreHandle).
    let (door, confirms) = LiveDoor::new(handle.clone());
    let door_dyn: Arc<dyn send::ReviewDoor> = door.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn.clone(), Some(&appvm));
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_asset_review(review.clone());
    }
    assets::wire_asset_send(&app, &appvm, &review, &door_dyn);
    let preview_door: Arc<dyn assets::PreviewDoor> =
        Arc::new(assets::AssetCoreDoor::new(handle.clone()));
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_preview_door(preview_door.clone());
    }
    assets::wire_asset_preview(&app, &appvm, &preview_door);

    // Fund the wallet.
    let faucet = faucet_address();
    mark(&format!("funding {addr_s} (faucet {faucet})"));
    fund_and_settle(&addr_s, FUND_RTM);
    wait_home_confirmed(&app, &appvm, &pump, &handle, FUND_RTM, BALANCE_WAIT);
    mark(&format!("Home shows {:.2} RTM", home_rtm(&app)));

    // ── unlock: a clean startup scan leaves the wallet locked; the lock
    // screen drives `Core::unlock` (the field two-way binds the global the
    // VM reads at press) ──
    navigate(&app, &appvm, &pump, None, Screen::Lock);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the lock screen shows"
    );
    ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the lock password field")
        .set_accessible_value(PASSWORD);
    pump.pass(&app, &appvm, None); // the two-way binding lands the password
    user_click(&app, "Unlock");
    mark("asset: Unlock pressed (Core::unlock in flight)");
    pump_until(&app, &appvm, &pump, None, Duration::from_secs(60), |v| {
        v.route() == Screen::Home
    });
    mark("asset: wallet unlocked (back on Home)");

    // ── the Assets screen: the row renders VERIFIED ──
    navigate(&app, &appvm, &pump, None, Screen::Assets);
    let (amount, caption, unverified) =
        wait_asset_row(&app, &appvm, &pump, &asset_name, Duration::from_secs(120));
    // P6-UI2d (ui-design-pass part 2): the row's amount carries the ticker.
    assert_eq!(
        amount,
        format!("{ASSET_QTY} {asset_name}"),
        "the amount in the asset's units, ticker-suffixed"
    );
    // P6-UI2d: a verified fungible row's caption is empty (no unique ranges).
    assert!(caption.is_empty(), "a fungible hold has no unique ranges");
    assert!(!unverified, "the seeded row verifies the metadata");

    // ── a row tap opens the detail: the REAL preview pipeline runs ──
    user_click(&app, "Open asset details");
    wait_for_route(
        &app,
        &appvm,
        &pump,
        Screen::AssetDetail,
        Duration::from_secs(30),
        "the row tap",
    );
    assert_eq!(
        app.global::<rl_gui::AssetDetail>().get_status().as_str(),
        "Verified",
        "the detail shows the verified status"
    );
    // The REAL-Core preview pipeline must reach a TERMINAL state. P5-A4-F1:
    // the reference hash now comes from the seeded VERIFIED metadata row,
    // which carries the regtest asset's EMPTY referenceHash (regtest
    // NewAssets carry none — mainnet-ro covers a real CID, P4F-5): the CID
    // parse refuses it, so the terminal state is "no-preview". Never
    // "loading", never "consent" (see the file header; the consent path
    // is headless-tested).
    let state = wait_preview_terminal(&app, &appvm, &pump, Duration::from_secs(60));
    assert_eq!(
        state, "no-preview",
        "the empty referenceHash is not a CID: the terminal state is \"no-preview\""
    );

    // ── send the asset back: form → sheet → confirm ──
    find(&app, "Address").set_accessible_value(&faucet);
    pump.pass(&app, &appvm, None); // the two-way binding reaches the VM
    find(&app, &format!("Amount ({asset_name})")).set_accessible_value(SEND_BACK);
    pump.pass(&app, &appvm, None);
    wait_send_enabled(&app, &appvm, &pump, Duration::from_secs(60));
    user_click(&app, "Send");
    mark("asset: Send pressed (draft_asset_send in flight)");
    wait_for_route(
        &app,
        &appvm,
        &pump,
        Screen::SendReview,
        Duration::from_secs(60),
        "the asset draft",
    );
    {
        let r = review.lock().expect("review vm lock");
        assert!(r.is_asset(), "the sheet context is an asset draft");
        assert_eq!(
            r.asset_request().map(|q| q.amount),
            // 5 units on the COIN grid (10^8 base per unit; decimals 4
            // constrains the fractional places only).
            Some(500_000_000),
            "the request carries the typed amount"
        );
    }

    find(&app, "Password").set_accessible_value(PASSWORD);
    pump.pass(&app, &appvm, None); // the two-way binding lands the password
    // P6-X54: a toast chip over Confirm takes the click (the harness's
    // "Few peers connected (2)" sits there at 1024x900 and never times out
    // headless): `user_click` clicks it away first, and the press must
    // reach Confirm at once — not a 60 s wait for a result that never comes.
    user_click(&app, "Confirm and send");
    assert!(
        app.global::<rl_gui::SendReview>().get_confirming(),
        "Confirm and send took the click (a toast over it takes it, P6-X54)"
    );
    mark("asset: Confirm pressed (broadcast in flight)");
    let res = wait_confirm(
        &confirms,
        "asset confirm",
        &app,
        &appvm,
        &pump,
        Duration::from_secs(60),
    );
    let txid = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("asset confirm failed: {e}"),
    };
    apply_confirm_res(&app, &appvm, &send_vm, &review, res);
    // P6-W29: read the toast the moment the confirm applies, before any
    // pump pass. `finish_confirm` (via_channel false, the test's stand-in
    // for the closure) writes the "Sent" toast directly and synchronously,
    // outside the VM's queue, so the next pass can overwrite it with a
    // queued Core warning: under load the broadcast comes back Unconfirmed
    // and Core flushes "Sent — waiting for the network to confirm it"
    // (P6-V40b). That once failed the wait below with that text as "last".
    let sent_at_confirm = app.get_toast_message();
    pump.pass(&app, &appvm, None); // the ReviewSheetClosed marker lands
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    // The confirm's "Sent <txid>" toast is shown directly by the send flow
    // (send.rs `finish_confirm`), outside the VM's toast queue — so a stray
    // queued toast landing while it is on screen overwrites it (the scan's
    // one-shot catch-up warning, drained above, or the Unconfirmed send
    // note, see `sent_at_confirm`). P5-FX-010: it shows the txid as first
    // 8…last 8. The toast read at the confirm settles it; else (the direct
    // write did not carry the txid) dismiss any other toast (Escape,
    // priority 1) and keep pumping until the "Sent" one is on screen.
    let want = format!("Sent {}…{}", &txid[..8], &txid[txid.len() - 8..]);
    if sent_at_confirm != want {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            pump.pass(&app, &appvm, None);
            let msg = app.get_toast_message();
            if msg == want {
                break;
            }
            if app.get_toast_visible() && !msg.is_empty() {
                appvm.lock().expect("vm lock").escape();
            }
            if Instant::now() >= end {
                panic!(
                    "the toast never showed {want:?} (at the confirm: {sent_at_confirm:?}; \
                     last: {msg:?})"
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    mark(&format!("asset send-back confirmed: {txid}"));

    // The harness sees it (node0's mempool) — the wallet's P2P broadcast
    // landed.
    wait_mempool_contains(&txid, "the asset send-back");

    mark("asset phase: create/mint/send → UI shows it → sent back");
    mint_own_asset(
        &app, &appvm, &pump, &handle, &confirms, &send_vm, &review, &door_dyn,
    );
    mark("asset phase: done (own asset created, minted from its page)");
}

/// The text box with this label.
fn text_box(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .unwrap_or_else(|| panic!("no text box {label:?}"))
}

/// A click on the rail.
fn rail(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, pump: &Pumped, item: &str, screen: Screen) {
    let el = ElementHandle::find_by_accessible_label(app.as_ref(), item)
        .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .unwrap_or_else(|| panic!("no rail item {item:?}"));
    support::input::clear_toasts_over(app, &el, item);
    support::input::click(app.as_ref(), &el);
    wait_for_route(app, vm, pump, screen, Duration::from_secs(30), item);
}

/// P6-AS9b: the name check off, by its Settings row: regtest has no names on
/// the public explorer, and a test asks it nothing.
fn name_check_off(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    handle: &CoreHandle,
) {
    const SWITCH: &str = "Check asset names with the Raptoreum explorer";
    // Tall enough for the whole settings page and the create's sheet: rows
    // below the fold are off screen, and nothing here scrolls.
    app.window()
        .set_size(slint::LogicalSize::new(1024.0, 3000.0));
    pump.pass(app, vm, None);
    rail(app, vm, pump, "Settings", Screen::Settings);
    let on = || {
        let (tx, rx) = mpsc::channel();
        handle.call(
            |core, rt| rt.block_on(core.asset_name_check_enabled()),
            move |res| {
                let _ = tx.send(res);
            },
        );
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the switch's read")
            .expect("the switch")
    };
    assert!(on(), "on by default");
    let el = ElementHandle::find_by_accessible_label(app.as_ref(), SWITCH)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Switch))
        .expect("the switch's row");
    assert_eq!(el.accessible_checked(), Some(true));
    support::input::clear_toasts_over(app, &el, SWITCH);
    support::input::click(app.as_ref(), &el);
    let end = Instant::now() + Duration::from_secs(30);
    while on() {
        pump.pass(app, vm, None);
        assert!(Instant::now() < end, "the switch was not written");
        std::thread::sleep(Duration::from_millis(100));
    }
    pump.pass(app, vm, None);
    mark("the name check is off (Settings row)");
    rail(app, vm, pump, "Assets", Screen::Assets);
}

/// P6-AS9b: fill the create form (from the Assets list) and press Review →
/// the review sheet of Core's draft. The fee comes from a peer's spork, so a
/// refusal before it arrived is tried again.
fn review_own_create(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, pump: &Pumped, name: &str) {
    wait_ui(app, vm, pump, "the scan settled", |_| {
        rl_core::spv::spv_scan_state() == Some(rl_core::spv::ScanState::Settled)
    });
    user_click(app, "Create asset");
    wait_for_route(
        app,
        vm,
        pump,
        Screen::AssetCreate,
        Duration::from_secs(30),
        "the create form",
    );
    wait_ui(app, vm, pump, "the owner rows are in", |a| {
        !a.global::<rl_gui::AssetCreate>()
            .get_owner_title()
            .is_empty()
    });
    for (label, text) in [
        ("Name", name),
        ("Decimals", "2"),
        ("Amount per mint", "1000"),
        ("Number of mints", "3"),
    ] {
        support::input::type_into(app.as_ref(), &text_box(app, label), text);
        pump.pass(app, vm, None);
    }
    assert!(shown(
        app,
        &format!("Maximum supply: 1000 × 3 mints = 3000 {name}")
    ));
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        user_click(app, "Review");
        wait_ui(app, vm, pump, "Review's answer", |a| {
            a.get_route_mirror() == Screen::SendReview.discriminant()
                || !a.global::<rl_gui::AssetCreate>().get_refusal().is_empty()
        });
        if app.get_route_mirror() == Screen::SendReview.discriminant() {
            return;
        }
        let refusal = app.global::<rl_gui::AssetCreate>().get_refusal();
        mark(&format!("own create not yet: {refusal}"));
        assert!(Instant::now() < end, "refused: {refusal}");
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// P6-AS9b: the open sheet's Confirm, its result landed as the wiring's
/// event-loop body lands it.
#[allow(clippy::too_many_arguments)]
fn confirm_own_create(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    confirms: &mpsc::Receiver<ConfirmResult>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    door: &Arc<dyn send::ReviewDoor>,
) -> ConfirmResult {
    let id = review
        .lock()
        .expect("review vm lock")
        .draft_id()
        .expect("the sheet's draft");
    support::input::type_into(app.as_ref(), &text_box(app, "Password"), PASSWORD);
    pump.pass(app, vm, None);
    user_click(app, "Create asset");
    assert!(
        app.global::<rl_gui::SendReview>().get_confirming(),
        "Confirm took the click"
    );
    let res = wait_confirm(
        confirms,
        "create confirm",
        app,
        vm,
        pump,
        Duration::from_secs(120),
    );
    let tx = vm.lock().expect("vm lock").results_sender();
    send::land_confirm(app, review, send_vm, door, Some(&tx), id, res.clone());
    pump.pass(app, vm, None);
    res
}

/// P6-AS9b: create `name` from the form → the create's txid. The sheet shows
/// Core's draft; after Confirm the Assets list shows and the form is empty.
#[allow(clippy::too_many_arguments)]
fn create_own_asset(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    confirms: &mpsc::Receiver<ConfirmResult>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    door: &Arc<dyn send::ReviewDoor>,
    name: &str,
) -> String {
    review_own_create(app, vm, pump, name);
    for text in [
        format!("Create {name}"),
        format!("Name {name}"),
        "Decimals 2".to_owned(),
        "Amount per mint 1,000".to_owned(),
        "Number of mints 3".to_owned(),
        format!("Maximum supply 1,000 × 3 mints = 3,000 {name}"),
        "Changes later Not allowed".to_owned(),
        "Mint to Same as owner".to_owned(),
        "Creation fee 100 RTM".to_owned(),
        "The creation fee is not refundable. The name and decimals can never be changed."
            .to_owned(),
    ] {
        assert!(shown(app, &text), "the sheet shows {text:?}");
    }
    let res = confirm_own_create(app, vm, pump, confirms, send_vm, review, door);
    let txid = match res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("create confirm failed: {e}"),
    };
    wait_for_route(
        app,
        vm,
        pump,
        Screen::Assets,
        Duration::from_secs(10),
        "the list after the create",
    );
    assert!(!review.lock().expect("review vm lock").is_asset());
    assert_eq!(
        app.global::<rl_gui::AssetCreate>().get_name_text().as_str(),
        "",
        "the form is empty"
    );
    txid
}

/// P6-AS9b: the same name again: the network refuses it (S-E1), nothing is
/// spent, the form keeps its fields and the name shows as taken.
#[allow(clippy::too_many_arguments)]
fn create_the_same_name_again(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    handle: &CoreHandle,
    confirms: &mpsc::Receiver<ConfirmResult>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    door: &Arc<dyn send::ReviewDoor>,
    name: &str,
) {
    let before = snapshot_once(handle).balances;
    // The asset's own page has no rail: its Back control leads to the list
    // (a press while a toast is up closes the toast first).
    let end = Instant::now() + Duration::from_secs(30);
    while app.get_route_mirror() != Screen::Assets.discriminant() {
        assert!(Instant::now() < end, "Back never reached the list");
        user_click(app, "Back");
        pump.pass(app, vm, None);
        std::thread::sleep(Duration::from_millis(200));
    }
    review_own_create(app, vm, pump, name);
    let res = confirm_own_create(app, vm, pump, confirms, send_vm, review, door);
    let want = format!(
        "The name {name} already exists on the network. Nothing was spent. Pick another name and try again."
    );
    match res {
        Err(CoreError::BroadcastRejected { reason, .. }) => assert_eq!(reason, want),
        other => panic!("the second create: {other:?}"),
    }
    wait_for_route(
        app,
        vm,
        pump,
        Screen::AssetCreate,
        Duration::from_secs(10),
        "back on the form",
    );
    assert!(shown(app, &want), "S-E1 on the form");
    assert_eq!(
        text_box(app, "Name").accessible_description().as_deref(),
        Some("This name is taken. Checking names costs nothing.")
    );
    for (label, text) in [
        ("Name", name),
        ("Decimals", "2"),
        ("Amount per mint", "1000"),
        ("Number of mints", "3"),
    ] {
        assert_eq!(
            text_box(app, label).accessible_value().as_deref(),
            Some(text),
            "{label} stays"
        );
    }
    assert_eq!(find(app, "Review").accessible_enabled(), Some(false));
    assert_eq!(snapshot_once(handle).balances, before, "nothing was spent");
    mark(&format!("the second {name} was refused, nothing spent"));
}

/// Is an element with this accessible label on screen?
fn shown(app: &rl_gui::App, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

/// Wait until `done` holds, pumping the app meanwhile.
fn wait_ui(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    what: &str,
    done: impl Fn(&rl_gui::App) -> bool,
) {
    let end = Instant::now() + BALANCE_WAIT;
    loop {
        pump.pass(app, vm, None);
        if done(app) {
            mark(what);
            return;
        }
        if Instant::now() >= end {
            let g = app.global::<rl_gui::AssetDetail>();
            panic!(
                "{what}: not within {BALANCE_WAIT:?} (page: name={:?} minted={:?} \
                 mint-line={:?} enabled={} toast={:?}; scan {:?})",
                g.get_name(),
                g.get_minted(),
                g.get_mint_line(),
                g.get_mint_enabled(),
                app.get_toast_message(),
                rl_core::spv::spv_scan_state()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Open the asset page of `name` by a click on its row.
fn open_asset_row(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, pump: &Pumped, name: &str) {
    navigate(app, vm, pump, None, Screen::Assets);
    wait_ui(app, vm, pump, &format!("row {name} is listed"), |a| {
        asset_row(a, name).is_some()
    });
    let model = app.global::<rl_gui::Assets>().get_rows();
    let at = (0..model.row_count())
        .find(|i| model.row_data(*i).is_some_and(|r| r.name.as_str() == name))
        .expect("the row");
    let row = ElementHandle::find_by_accessible_label(app.as_ref(), "Open asset details")
        .nth(at)
        .expect("the row is on screen");
    support::input::clear_toasts_over(app, &row, "the asset row");
    support::input::click(app.as_ref(), &row);
    wait_for_route(
        app,
        vm,
        pump,
        Screen::AssetDetail,
        Duration::from_secs(30),
        "the own asset's row",
    );
}

/// P6-AS10: the own asset's life in the GUI (header, step 6).
#[allow(clippy::too_many_arguments)]
fn mint_own_asset(
    app: &Rc<rl_gui::App>,
    appvm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    handle: &CoreHandle,
    confirms: &mpsc::Receiver<ConfirmResult>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    door: &Arc<dyn send::ReviewDoor>,
) {
    let name = format!("OWN{}", std::process::id());
    name_check_off(app, appvm, pump, handle);
    let create = create_own_asset(app, appvm, pump, confirms, send_vm, review, door, &name);
    wait_mempool_contains(&create, "the own create");
    mark(&format!("created {name} from the form ({create})"));

    // Owned before its block: listed, marked, Mint off with the reason.
    open_asset_row(app, appvm, pump, &name);
    let row = asset_row(app, &name).expect("the row");
    assert_eq!(row.0, format!("0 {name}"), "nothing minted yet");
    assert_eq!(row.1, "Waiting for the first block");
    assert!(shown(app, "You own this asset"));
    assert!(shown(app, "Waiting for the asset's first block."));
    let mint_label = format!("Mint 1,000 {name}");
    assert_eq!(find(app, &mint_label).accessible_enabled(), Some(false));

    // The create's block: Mint comes on by itself (Core wrote the verified
    // metadata row from the raw tx).
    mine_tx(&create);
    settle();
    wait_ui(
        app,
        appvm,
        pump,
        "Mint is on after the create's block",
        |a| a.global::<rl_gui::AssetDetail>().get_mint_enabled(),
    );
    assert!(shown(
        app,
        &format!("Minted: 0 of 3 mints (0 {name} of 3,000 {name})")
    ));
    let model = app.global::<rl_gui::Assets>().get_rows();
    assert!(
        model.iter().any(|r| r.name.as_str() == name && r.yours),
        "the list marks it as this wallet's"
    );

    // P6-AS9b: the name is taken now, and trying costs nothing.
    create_the_same_name_again(
        app, appvm, pump, handle, confirms, send_vm, review, door, &name,
    );
    open_asset_row(app, appvm, pump, &name);
    wait_ui(app, appvm, pump, "Mint is on again", |a| {
        a.global::<rl_gui::AssetDetail>().get_mint_enabled()
    });

    user_click(app, &mint_label);
    wait_for_route(
        app,
        appvm,
        pump,
        Screen::SendReview,
        Duration::from_secs(60),
        "the mint draft",
    );
    assert!(shown(app, &format!("Mint {name}")), "the sheet's title");
    assert!(shown(app, &format!("You receive 1,000 {name}")));
    assert!(shown(app, "Mint 1 of 3"));
    assert!(shown(app, "Mint fee 100 RTM"));
    support::input::type_into(app.as_ref(), &find(app, "Password"), PASSWORD);
    pump.pass(app, appvm, None);
    user_click(app, "Mint");
    assert!(
        app.global::<rl_gui::SendReview>().get_confirming(),
        "Mint took the click"
    );
    let res = wait_confirm(
        confirms,
        "mint confirm",
        app,
        appvm,
        pump,
        Duration::from_secs(120),
    );
    let mint = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("mint confirm failed: {e}"),
    };
    apply_confirm_res(app, appvm, send_vm, review, res);
    pump.pass(app, appvm, None);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the mint's confirm lands on Home"
    );
    assert!(!review.lock().expect("review vm lock").is_asset());
    wait_mempool_contains(&mint, "the mint");
    mark(&format!("minted {name} from its page ({mint})"));

    // Until its block: no second mint.
    open_asset_row(app, appvm, pump, &name);
    wait_ui(app, appvm, pump, "the mint waits for a block", |a| {
        shown(a, "A mint is waiting for a block.")
    });
    assert_eq!(find(app, &mint_label).accessible_enabled(), Some(false));

    // Its block: the count and the balance grow, Mint is on again.
    mine_tx(&mint);
    settle();
    let minted = format!("Minted: 1 of 3 mints (1,000 {name} of 3,000 {name})");
    wait_ui(app, appvm, pump, "the mint count grew", |a| {
        shown(a, &minted) && a.global::<rl_gui::AssetDetail>().get_mint_enabled()
    });
    navigate(app, appvm, pump, None, Screen::Assets);
    let want = format!("1,000 {name}");
    wait_ui(app, appvm, pump, "the balance grew", |a| {
        asset_row(a, &name).is_some_and(|r| r.0 == want && r.1.is_empty() && !r.2)
    });
}

// ---------------------------------------------------------------------------
// the test

#[test]
fn asset_live() {
    init_no_event_loop();

    // CHILD mode: the parent re-executed this binary for the phase
    // (`RL_ASSET_PHASE` set; the harness is already up). Run it, exit with
    // its outcome (a failure panics → non-zero exit).
    if let Ok(p) = std::env::var("RL_ASSET_PHASE") {
        let phase: u8 = p.parse().unwrap_or_default();
        let dir = PathBuf::from(std::env::var("RL_ASSET_DIR").unwrap_or_default());
        assert_eq!(phase, 1, "unknown RL_ASSET_PHASE {phase}");
        asset_phase(&dir);
        return;
    }

    // PARENT mode: bring the harness up (decision 2: down at the end / on
    // any panic), run the phase child, take it down.
    let connect = match bring_up() {
        Some(ports) => ports,
        None => return,
    };
    let _guard = HarnessDown;

    let dir = temp_dir("asset", "asset-phase");
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}"));
    // Full child logs go to files (the trace runs long); a failure names
    // the paths so the operator reads them directly. P6-W29: the paths
    // carry this run's pid — concurrent G0s from other trees wrote the same
    // two files — and the child writes straight into them, so a hung
    // child's trace is on disk too.
    let run = std::process::id();
    let tmp = std::env::temp_dir();
    let so = tmp.join(format!("rl-gui-asset-live-child-{run}.stdout.log"));
    let se = tmp.join(format!("rl-gui-asset-live-child-{run}.stderr.log"));
    let create = |p: &Path| {
        std::fs::File::create(p).unwrap_or_else(|e| panic!("create {}: {e}", p.display()))
    };
    let mut child = Command::new(exe)
        .arg("asset_live")
        .arg("--exact")
        .arg("--nocapture")
        .env("RL_ASSET_PHASE", "1")
        .env("RL_ASSET_DIR", &dir)
        .stdout(create(&so))
        .stderr(create(&se))
        .spawn()
        .unwrap_or_else(|e| panic!("spawn the phase child: {e}"));
    mark(&format!(
        "asset phase child {} running; logs: {} and {}",
        child.id(),
        so.display(),
        se.display()
    ));
    let logs_tail = || {
        let read = |p: &Path| std::fs::read(p).unwrap_or_default();
        format!(
            "FULL child logs: {} and {}\n--- child stdout (tail) ---\n{}\n--- child stderr (tail) ---\n{}",
            so.display(),
            se.display(),
            tail(&read(&so), 60),
            tail(&read(&se), 60)
        )
    };
    // P6-W29: a deadline on the wait (a child once hung 45 minutes with no
    // output). On timeout the child is killed and the panic unwinds through
    // `_guard`, which takes the harness down.
    let deadline = Instant::now() + CHILD_DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("waiting on the asset phase child: {e}; {}", logs_tail());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "asset phase child timed out: no exit within {} s, killed (the harness \
                 comes down by the guard); {}",
                CHILD_DEADLINE.as_secs(),
                logs_tail()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    if !status.success() {
        panic!(
            "asset phase failed (exit {:?}); {}",
            status.code(),
            logs_tail()
        );
    }
    // Green: the logs were written only on a failure before; drop them.
    let _ = std::fs::remove_file(&so);
    let _ = std::fs::remove_file(&se);
    let _ = connect;
    mark("asset live: green (harness down by the guard)");
}
