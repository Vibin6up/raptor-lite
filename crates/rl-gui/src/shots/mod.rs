//! Headless PNG screenshot registry (P5-T2, PLAN §7.5 point 4) — every scene through
//! the bootstrap (P6-W6a, Fable P5 030), two worlds (P6-W6a-F1).
//!
//! Before P6-W6a each scene file hand-seeded view-models and globals by hand: a screen
//! could show anything its author typed in, states the product can never produce (a fiat
//! line with no price source, "4/8 peers" with no connected peer, an outgoing lock before
//! the feature landed, two networks' addresses in one wallet). Now EVERY app scene boots
//! the real product — [`rl_gui::bootstrap`] — then drives the app the way a user would
//! (the welcome screen's buttons, the create flow's callbacks, the nav rail, the settings
//! pages) before drawing. A scene therefore shows only what the product can show.
//!
//! Two worlds (P6-W6a-F1):
//!
//! * **Mainnet dead** (`WorldKind::MainnetDead`) — W6a's scripted world: one dead
//!   loopback endpoint (port 10226, where nothing listens). The Core dials it, reaches
//!   nothing, and reports exactly what an offline wallet sees. It serves the scenes that
//!   need no chain data (welcome, onboarding, lock, settings, about, kits, receive).
//!   The fiat price toggle is switched OFF through the product's own setting on the
//!   onboarding services screen (`OnboardingServices.fiat-price-changed(false)`) in the
//!   services stage, before Done persists it — so no shot ever makes a price-service
//!   call.
//! * **Regtest live** (`WorldKind::Regtest`) — the real product on `Chain::Regtest`
//!   against the regtest harness (the same entry points the live suites use:
//!   `cargo xtask regtest fund | mine-tx | settle | create-asset | mint-asset |
//!   send-asset | rpc`). It serves the data scenes — home, activity, tx-detail,
//!   assets, asset-detail, address-book, send, send-review, send-review-future,
//!   asset-review-sheet, asset-review-sheet-unique, futures — where the wallet is
//!   created through onboarding, the harness funds its receive address, real sends in
//!   and out give the history rows, and the review sheets come from real
//!   `Core::draft_send` drafts.
//!
//! The runner passes the harness P2P ports to the binary through the
//! `RL_SHOTS_REGTEST_PORTS` env var (comma-separated `host:port` pairs); without it
//! the data scenes print `E2E-SKIP:` (from `ui_shots.rs`) and the offline scenes still
//! render. P6-X85: it also starts the harness's regtest Electrum server and passes
//! its endpoints through `RL_SHOTS_REGTEST_ELECTRUM`; the live regtest world then
//! turns Electrum on, so the asset ladder's Verified rung resolves real names and
//! the asset scenes reach the real review sheet. Without it those scenes degrade to
//! the unverified detail (option B, see `rt_asset_sheet`).
//!
//! The render functions are driven by a shared [`ShotCtx`] (the two worlds + the
//! product-path stage helpers); they return typed errors and never install a platform.
//! The single `set_platform` call lives in `src/bin/ui_shots.rs`, so this tool and any
//! `i-slint-backend-testing` test binary (a different process) share nothing — one
//! process installs one platform (Fable 047).
//!
//! The crate stays free of raw-code blocks (PLAN §9.6; the xtask token scan keeps it
//! that way).

pub mod about;
pub mod activity;
pub mod activity_empty; // P6-W6b
pub mod activity_legend; // P6-BADGE-2
pub mod activity_long; // P6-W6b
pub mod address_book;
pub mod address_book_empty; // P6-W6b
pub mod app;
pub mod asset_create; // P6-AS9a
pub mod asset_detail;
pub mod asset_review_sheet;
pub mod assets;
pub mod assets_empty; // P6-W6b
pub mod assets_long; // P6-W6b
pub mod futures;
pub mod home;
pub mod home_error; // P6-W6b
pub mod home_price_unavailable; // P6-X39
pub mod home_tips; // P6-X109
pub mod kit_1;
pub mod kit_2;
pub mod lock;
pub mod lock_forgot; // P6-X140
pub mod lock_wrong_password; // P6-W6b
pub mod onboarding_create;
pub mod onboarding_create_verify; // P6-W6b
pub mod onboarding_import;
pub mod onboarding_import_progress; // P6-X118
pub mod onboarding_import_wrong_key; // P6-X135
pub mod onboarding_restore;
pub mod onboarding_restore_months; // P6-X136
pub mod onboarding_restore_progress; // P6-W6b
pub mod onboarding_services;
pub mod onboarding_welcome; // P5-FX-002a
pub mod receive;
pub mod row_badges; // P6-X111
pub mod send;
pub mod send_all; // P6-V05
pub mod send_review;
pub mod send_review_changed; // P6-W6b
pub mod send_review_future;
pub mod settings;
pub mod settings_busy; // P6-W6b
pub mod settings_network;
pub mod settings_security;
pub mod settings_security_words; // P6-W6b
pub mod sync_bar; // P6-X110
pub mod tools; // P6-X35
pub mod tx_detail;

use rl_core::Chain;
use rl_core::api::SyncPhase;
use rl_gui::bootstrap::{RunningApp, bootstrap};
use rl_gui::config::GuiConfig;
use rl_gui::vm::onboarding_create::Step;
use rl_gui::vm::onboarding_restore::Step as RestoreStep;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::price::PriceSource;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{AppVm, PRICE_REFRESH};
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The error a render can fail with: a Slint platform error, a bootstrap failure, or a
/// no-repaint result.
pub type ShotError = Box<dyn std::error::Error>;

/// The `slint::invoke_from_event_loop` closures queued while no event loop is running. The
/// product's Core door results (a draft, a confirm, an asset-sheet close) post their apply
/// step through `invoke_from_event_loop`; under the software platform there is no loop, so the
/// platform's proxy in `ui_shots.rs` enqueues them here and [`World::tick_once`] runs them on
/// every tick — what the real event loop would have done.
static SHOT_EVENT_QUEUE: Mutex<VecDeque<Box<dyn FnOnce() + Send>>> = Mutex::new(VecDeque::new());

/// Bumped once per [`World::tick_once`]. The runner's watchdog thread reads it to tell a
/// scene that is still pumping (the counter advances on every tick) from one whose main
/// thread wedged on a lock (the counter freezes): a hard block returns no `Result`, so
/// without this the run would hang forever with the harness left up.
pub static LIVENESS: AtomicU64 = AtomicU64::new(0);

/// Queue a closure for the next tick's drain (the `SoftwarePlatform` proxy in `ui_shots.rs`
/// calls this from `invoke_from_event_loop`).
pub fn queue_event(event: Box<dyn FnOnce() + Send>) {
    SHOT_EVENT_QUEUE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push_back(event);
}

/// Run every queued closure, in order, on the calling thread (the main thread; the closures
/// touch Slint state only). The queue lock is dropped before the first closure runs: the
/// closures may themselves call `slint::invoke_from_event_loop` (a sheet-open apply
/// triggering the .slint-side callbacks that post the next stage), and `std::sync::Mutex`
/// is not re-entrant — running them under the lock would hang the main thread on its own
/// push. A closure posted while draining lands on the next tick's drain, like a real event
/// loop would defer it.
pub fn drain_events() {
    let events: Vec<Box<dyn FnOnce() + Send>> = {
        let mut q = SHOT_EVENT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
        q.drain(..).collect()
    };
    if events.is_empty() {
        return;
    }
    // P6-W6a-F2: trace each non-empty drain batch — a closure that deadlocks
    // freezes the main thread mid-batch, so the last "starting" line without a
    // following "done" names the wedge site (the run-9/run-10 wedges).
    let n = events.len();
    for (i, event) in events.into_iter().enumerate() {
        println!("drain: event {i}/{n} starting");
        event();
    }
    println!("drain: {n} event(s) done");
}

/// Renders one screen at a window size. `ctx` is the shared shot world (the two
/// bootstrapped products + the stage helpers the scenes call); `dark` picks
/// the theme; `(width, height)` is the window size in physical pixels. Returns the RGBA
/// pixel buffer, row-major (w*h entries).
pub type RenderFn = fn(
    &mut ShotCtx,
    &Rc<MinimalSoftwareWindow>,
    bool,
    u32,
    u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError>;

/// Which stage of the product's life a scene shows. Informational: the registry order
/// IS the lifecycle order, and each scene picks its world explicitly (`use_mainnet` /
/// `use_regtest`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Phase {
    /// The kit galleries (component previews; no app).
    Kit,
    /// A never-opened wallet: welcome → create → restore → import (one-way).
    Onboarding,
    /// The outbound-services screen (the created wallet, pre-Done).
    Services,
    /// The unlocked app after onboarding.
    Unlocked,
    /// The relaunch on a dir that already holds a wallet.
    Locked,
}

/// Which world a scene runs on (P6-W6a-F1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShotWorld {
    /// The offline mainnet world (the scripted dead endpoint).
    Mainnet,
    /// The live regtest world (the harness; `E2E-SKIP` when the runner passed no ports).
    Regtest,
    /// The throwaway onboarding-verify world (P6-W6b: the verify screen is a
    /// one-pass state, so each render rebuilds a fresh wallet on a fresh dir —
    /// offline kind, no harness needed; the registry marks the scene `Mainnet`).
    Verify,
    /// The restore-vector world (P6-W6b: the harness world that restores the
    /// BIP39 vector wallet for the "Restoring…" and revealed-words scenes —
    /// regtest kind, harness-gated; the registry marks its scenes `Regtest`).
    Restore,
}

/// Frame equality for the scroll stability check: the software renderer's color
/// carries no `PartialEq`, so compare the four u8 channels (a deterministic renderer
/// emits identical frames for identical scene state).
fn frames_equal(a: &[PremultipliedRgbaColor], b: &[PremultipliedRgbaColor]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.red == y.red && x.green == y.green && x.blue == y.blue && x.alpha == y.alpha
        })
}

/// One screen: its registry name, its lifecycle phase, its world and its render function.
#[derive(Clone, Copy)]
pub struct Shot {
    /// Registry name — the `<name>` in the PNG file name and the `--screen <name>` value.
    pub name: &'static str,
    /// Which lifecycle phase renders this screen.
    pub phase: Phase,
    /// Which world renders this screen.
    pub world: ShotWorld,
    /// Renders this screen through the shared world.
    pub render: RenderFn,
}

/// Every screen the GUI ships, in a fixed order. The order IS the lifecycle order:
/// ALL mainnet scenes run first (the one-way onboarding flow, then the unlocked
/// mainnet app — `receive` → `settings` → `about` — and `lock` LAST, the only scene
/// that relaunches the offline world), then the regtest data scenes (their render
/// calls `use_regtest` first; without harness ports they print `E2E-SKIP:`).
/// `lock` must stay after every mainnet scene: a mainnet scene facing the relaunched
/// (locked) world would find the services screen off-screen, and a navigation into
/// Home before the services save has landed would flip the route out from under the
/// next scene and fire the fiat-price fetch while the toggle is still ON in the
/// persisted settings (a real internet call that blocks the single command thread).
pub const SCREENS: &[Shot] = &[
    Shot {
        name: "app",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: app::render,
    },
    Shot {
        name: "kit-1",
        phase: Phase::Kit,
        world: ShotWorld::Mainnet,
        render: kit_1::render,
    },
    Shot {
        name: "kit-2",
        phase: Phase::Kit,
        world: ShotWorld::Mainnet,
        render: kit_2::render,
    },
    Shot {
        name: "onboarding-welcome", // P5-FX-002a
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_welcome::render,
    },
    Shot {
        name: "onboarding-create",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_create::render,
    },
    Shot {
        name: "onboarding-restore",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_restore::render,
    },
    Shot {
        name: "onboarding-restore-months", // P6-X136: the month list open
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_restore_months::render,
    },
    Shot {
        name: "onboarding-import",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_import::render,
    },
    Shot {
        name: "onboarding-import-wrong-key",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_import_wrong_key::render,
    },
    Shot {
        name: "onboarding-import-progress",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_import_progress::render,
    },
    Shot {
        name: "onboarding-services",
        phase: Phase::Services,
        world: ShotWorld::Mainnet,
        render: onboarding_services::render,
    },
    Shot {
        name: "receive",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: receive::render,
    },
    Shot {
        // The box a wallet of imported keys shows on "New address".
        name: "receive-none",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: receive::render_none,
    },
    Shot {
        name: "settings",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: settings::render,
    },
    Shot {
        name: "settings-network",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: settings_network::render,
    },
    Shot {
        name: "settings-security",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: settings_security::render,
    },
    Shot {
        name: "about",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: about::render,
    },
    Shot {
        // P6-X35: Tools → Input consolidation, the form and the review sheet
        // (a stand-in door plans: the scripted wallet holds no coins).
        name: "tools",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: tools::render,
    },
    Shot {
        // Tools → Export transactions: the range view.
        name: "tools-export",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: tools::render_export,
    },
    Shot {
        name: "tools-review",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: tools::render_review,
    },
    Shot {
        // P6-X44: the "run again" notice after a one-round run of a plan
        // that had more rounds.
        name: "tools-run-notice",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: tools::render_run_notice,
    },
    Shot {
        // P6-W6b empty states (the offline world: the list screens with a fresh
        // wallet and no chain data — "No activity yet" / the empty rows).
        name: "activity-empty",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: activity_empty::render,
    },
    Shot {
        // P6-AS9a: the create-asset form (the `Create asset` button's route)
        // in the offline world — the door's two owner rows, the Mint-to box
        // on its default, every field empty.
        name: "asset-create",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: asset_create::render,
    },
    Shot {
        // P6-AS9b: the sheet the form's Review opens.
        name: "asset-create-review",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: asset_create::render_review,
    },
    Shot {
        name: "assets-empty",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: assets_empty::render,
    },
    Shot {
        name: "address-book-empty",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: address_book_empty::render,
    },
    Shot {
        // P6-W6b error state: Home on the offline world — the sync pill in its
        // backoff line ("Retrying in N s" + the user-safe dial error) over the
        // empty recent-rows list.
        name: "home-error",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: home_error::render,
    },
    // P6-X109 item 2: the help popups open beside the hovered item (one shared
    // PopPos placement everywhere). Both scenes hover a balance row on the
    // offline world and draw after the kit's 300 ms hover delay: the Available
    // tip beside its row (the rc.2 bug: it used to open over the Maturing
    // column) and the Maturing tip beside its own row.
    Shot {
        name: "home-tip-available",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: home_tips::render_available,
    },
    Shot {
        name: "home-tip-maturing",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: home_tips::render_maturing,
    },
    // P6-X111: the row badges (locked, unlocked, mined, node) on Home and
    // Activity, and the legend that names them.
    Shot {
        name: "home-badges",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: row_badges::render_home,
    },
    Shot {
        name: "activity-badges",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: row_badges::render_activity,
    },
    // P6-X111-f1: the first row's badge under the pointer, its sentence open.
    Shot {
        name: "home-badge-tip",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: row_badges::render_home_tip,
    },
    Shot {
        name: "activity-badge-tip",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: row_badges::render_activity_tip,
    },
    Shot {
        name: "activity-badges-legend",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: row_badges::render_legend,
    },
    // P6-X110: the sync bar's three states on the offline world.
    Shot {
        name: "sync-bar",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: sync_bar::render_first,
    },
    Shot {
        name: "sync-bar-catchup",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: sync_bar::render_catchup,
    },
    Shot {
        name: "sync-bar-done",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: sync_bar::render_done,
    },
    Shot {
        name: "scan-notice",
        phase: Phase::Unlocked,
        world: ShotWorld::Mainnet,
        render: sync_bar::render_notice,
    },
    Shot {
        name: "lock",
        phase: Phase::Locked,
        world: ShotWorld::Mainnet,
        render: lock::render,
    },
    Shot {
        // P6-W6b security state: the lock screen with a wrong password typed —
        // the "Wrong password" error line and the cleared field (the VM's own
        // outcome; the vault holds VAULT_PASSWORD, so this attempt always fails).
        // Runs on the offline world right after `lock` (same relaunched app).
        name: "lock-wrong-password",
        phase: Phase::Locked,
        world: ShotWorld::Mainnet,
        render: lock_wrong_password::render,
    },
    Shot {
        // P6-X140: the forgotten-password form over the lock screen (same
        // relaunched app).
        name: "lock-forgot",
        phase: Phase::Locked,
        world: ShotWorld::Mainnet,
        render: lock_forgot::render,
    },
    Shot {
        // P6-W6b security state: the create flow's VERIFY step (three "Word N"
        // slots + empty fields — no word text rendered, closed lane). Runs on the
        // throwaway verify world (a fresh wallet per render, offline kind). LAST
        // mainnet-side scene: its world swap stops the relaunched mainnet world
        // (a re-boot on that dir would land on the lock screen, so it must not run
        // before any mainnet scene), and the regtest scenes stop the verify
        // world in turn.
        name: "onboarding-create-verify",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_create_verify::render,
    },
    // The regtest data scenes run LAST: the first one stops the offline world
    // (its relaunch at `lock` must never precede a mainnet scene) and boots the
    // regtest world's two-phase lifecycle once.
    Shot {
        name: "home",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: home::render,
    },
    // P6-X39: the funded Home while no price is available (`≈ —` in the fiat
    // line's place); runs after `home`, so the funded balance is already there.
    Shot {
        name: "home-price-unavailable",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: home_price_unavailable::render,
    },
    // No `home-busy` scene: the pill's "Syncing N %" line exists only during a
    // cold-start IBD (the phase leaves SteadyState only then), which completes
    // during onboarding before Home is reachable; a steady-state rescan of any
    // size keeps the phase at SteadyState (probe-verified: 100-block rescan,
    // ~4000 samples at 1 ms, zero non-steady reads), and a finality outage
    // cannot be induced (a missing/stale ChainLock reports Ok(not-live), never
    // Err — spork-off probe). The product's observable multi-second home busy
    // state is the transport-failure retry backoff ("Retrying in N s"), which
    // `home-error` renders for the offline world.
    Shot {
        name: "activity",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: activity::render,
    },
    Shot {
        // P6-W6b long-text scene: one more real outgoing send, labelled with a
        // 64-char label (the product's name limit) — the activity row's
        // clipping check.
        name: "activity-long",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: activity_long::render,
    },
    // P6-BADGE-2 item 2: the status legend behind the info button, rendered
    // OPEN (the `activity` scene documents the closed default).
    Shot {
        name: "activity-legend",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: activity_legend::render,
    },
    Shot {
        name: "tx-detail",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: tx_detail::render,
    },
    // The plain `send` and `send-review` scenes run before ANY future flow
    // (P6-W6a-F2): the send form and the plain review sheet first; the `futures`
    // list (now an empty-state scene that starts no send) and the future review
    // sheet after them. The future-flow scenes and the asset review sheets stay
    // LAST among the data scenes: their draft/confirm apply closures are the ones
    // observed to wedge the main thread on a lock under the headless runner (the
    // 600 s watchdog then ends the run), so every non-flow scene renders its
    // evidence first.
    Shot {
        name: "assets",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: assets::render,
    },
    Shot {
        // P6-W6b long-text scene: a second asset issued through the harness with
        // a long (40-char) uppercase root-asset name — the Assets row's
        // clipping check. P6-X68: second Assets render, BEFORE any row-tap
        // scene (asset-detail's tap retires the first-sight note for good) —
        // so this one still shows the note. Selection-safe: the row-selecting
        // scenes pick THIS run's named SHOTS row, not row 0.
        name: "assets-long",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: assets_long::render,
    },
    Shot {
        name: "asset-detail",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: asset_detail::render,
    },
    Shot {
        name: "address-book",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: address_book::render,
    },
    Shot {
        name: "send",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send::render,
    },
    Shot {
        // P6-V05 (Fable 002): Send all on with a landed preview — the
        // read-only box shows the after-fee amount, the Fee and Total rows
        // sit under it, Fee included shows locked on. The scene turns Send
        // all off again after drawing (the next scene drafts a plain send).
        name: "send-all",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send_all::render,
    },
    Shot {
        name: "send-review",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send_review::render,
    },
    Shot {
        // P6-W6b security state: the review sheet WITH A CHANGE — the form's fee
        // preset switched off its default (Minimum → Priority) before Next, so the
        // sheet's miner-fee line shows the changed rate (not "Wallet default").
        name: "send-review-changed",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send_review_changed::render,
    },
    Shot {
        name: "futures",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: futures::render,
    },
    Shot {
        name: "send-review-future",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send_review_future::render,
    },
    Shot {
        name: "asset-review-sheet",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: asset_review_sheet::render,
    },
    Shot {
        name: "asset-review-sheet-unique",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: asset_review_sheet::render_unique,
    },
    // P6-W6b restore-vector world (harness-gated like the data scenes): a third
    // world whose wallet is RESTORED from the BIP39 vector mnemonic (not created),
    // for the "Restoring…" busy state and the revealed-words security state. The
    // lifecycle runs once across the three scenes: restore-progress rebuilds a
    // fresh world per render (a one-pass state) and leaves the last one mid-
    // restore; security-words completes it (services → Done → Home) and reveals
    // the vector words; settings-busy re-enters Settings for its fresh-load
    // "Loading…" line (each visit re-reads the wallet's values).
    Shot {
        name: "onboarding-restore-progress",
        phase: Phase::Onboarding,
        world: ShotWorld::Regtest,
        render: onboarding_restore_progress::render,
    },
    Shot {
        name: "settings-security-words",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: settings_security_words::render,
    },
    Shot {
        name: "settings-busy",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: settings_busy::render,
    },
];

/// The wallet name the scripted onboarding creates (never printed or stored anywhere
/// else; it only names `<dir>/shots.sqlite`).
const WALLET_NAME: &str = "shots";
/// The vault password for the scripted onboarding (a shot constant, 16+ chars = Strong;
/// it never leaves the process and is never written to a file by the shots).
const VAULT_PASSWORD: &str = "Vq7#xZ2!mLp4";
/// The deliberately WRONG vault password for the `lock-wrong-password` scene (a shot
/// constant; the vault holds `VAULT_PASSWORD`, so the attempt always fails with the
/// product's own "Wrong password" error line).
const WRONG_PASSWORD: &str = "shot-wrong-password-2026";
/// The deliberately UNREADABLE WIF for the `onboarding-import-wrong-key` scene
/// (a shot constant; a junk string, not a key — the masked field renders it
/// as dots and the parser refuses it, which is the point of the scene).
const JUNK_WIF: &str = "definitely-not-a-wif";
/// The official BIP39 128-bit zero-entropy vector (the published spec example — the
/// same twelve words rl-core's tests parse, `wallet_runtime.rs` M12): eleven
/// "abandon" + "about". Public spec data, not a secret; it only ever lives in the
/// restore world's temp-dir wallet (P6-W6b: the "Restoring…" and revealed-words
/// scenes restore THIS wallet — a restore of a vector the card allows).
const VECTOR_12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// The long 64-char contact name the address book adds (the product's name limit — it
/// exercises the row's clipping). Shared by [`World::rt_contacts`] and the address-book
/// scene's label wait (P6-W6b-F1).
pub fn long_contact_name() -> String {
    "Clipping-Check-Contact-".to_string() + &"x".repeat(64 - "Clipping-Check-Contact-".len())
}

/// Whether the address book already has a row with `label`. The label-based waits
/// (P6-W6b-F1): the activity scene's send auto-saves its "shots" recipient to the book
/// mid-run, so a COUNT can include a foreign row while one of the scene's own contacts
/// is still in flight — the waits key off labels, never counts.
pub fn book_has_label(b: &rl_gui::AddressBook, label: &str) -> bool {
    let rows = b.get_rows();
    (0..rows.row_count()).any(|i| rows.row_data(i).is_some_and(|r| r.label.as_str() == label))
}

/// The scripted dead endpoint: the mainnet P2P port on loopback, where nothing on
/// this machine listens. Mainnet requires EVERY supplied endpoint to sit on port
/// 10226 (rl-spv's `Live::new` rejects anything else as `BadEndpoint`), so that is
/// the only shape a dead entry can take: the Core dials it, reaches nothing, and
/// reports exactly what an offline wallet sees (no peers, no prices, no history;
/// local vault work still succeeds).
const DEAD_ENDPOINT: (&str, u16) = ("127.0.0.1", 10226);

/// The asset-row wait (secs): how long the issuance scenes pump for the row to
/// appear. The condition wait exits the moment the row is present, so a healthy
/// run pays nothing extra. The budget exists for the cold-start case: on a fresh
/// env the harness pre-mines ~630 DKG blocks before the asset scenes, so the
/// wallet's scan can have a ~659-block backlog to work through; the asset UTXO
/// books only once the scan reaches that block.
///
/// P6-FSHOTS-F1 attempt 2 (fresh env, with P6-F014b's concurrent full-block
/// catch-up and P6-FSHOTS-F1a's flush refetch): the wallet tracks the DKG burst
/// in real time (header tip at its peers' from the start — no backlog builds),
/// so issuance → row measured ~1–5 s (SHOTS: block 833 mined 10:55:16, utxo
/// booked 10:55:17, row rendered seconds later; the NFT row on the next Assets
/// fetch). Per the card the wait is twice the measured time, floored at 240 s.
const ASSET_ROW_WAIT_SECS: u64 = 240;

/// How a [`World`]'s Core reaches the network.
#[derive(Clone)]
enum WorldKind {
    /// The offline world: one dead loopback endpoint (W6a's scripted world).
    MainnetDead,
    /// The live regtest world: the harness node P2P ports.
    Regtest(Vec<(String, u16)>),
}

/// One bootstrapped product world: a temp data dir and whatever app is bootstrapped on
/// it. Every scene action lives here — a [`ShotCtx`] holds the two worlds and
/// delegates to the active one.
struct World {
    /// The temp data dir (the wallet the product creates lives here).
    dir: PathBuf,
    /// How this world's Core reaches the network.
    kind: WorldKind,
    /// The currently bootstrapped app (None = nothing running).
    app: Option<RunningApp>,
    /// A wallet exists on disk in `dir` (the product's onboarding created it).
    created: bool,
    /// The wallet is unlocked in the current app (post-onboarding/unlock).
    unlocked: bool,
    /// The wallet's receive address (product-local; the RT scenes fund it).
    self_address: String,
    /// Per-run suffix for the harness-issued asset names (see `asset_name`).
    asset_suffix: String,
    /// This run's harness asset issuances: `(name, step, create_txid)` where
    /// `step` is 1 = created, 2 = minted, 3 = sent to our receive address. A
    /// scene re-render (each size/theme re-runs `render`) resumes where the
    /// previous render left off instead of re-running a step — re-creating
    /// collides on the asset name ("already in use") and re-minting an NFT is
    /// refused by the node.
    issued_assets: Vec<(String, u8, String)>,
    /// The idle auto-lock is off in this world (the live regtest world only,
    /// see [`World::cfg`]).
    auto_lock_off: bool,
    /// P6-X85: the harness's regtest Electrum servers (the live regtest world
    /// only, from `RL_SHOTS_REGTEST_ELECTRUM`). Empty = Electrum off, the
    /// product default (see [`World::cfg`]).
    electrum: Vec<String>,
}

/// The shared shot world: the offline mainnet world, the live regtest world (only when
/// the runner passed harness ports through `RL_SHOTS_REGTEST_PORTS`), and which one is
/// active.
///
/// The lifecycle (`ui_shots` walks the registry in order; each scene picks its world
/// with `use_mainnet` / `use_regtest`): the kits render with no app → one bootstrap
/// on a FRESH dir (first route: the welcome screen) walks onboarding (create flow
/// with the product's own callbacks) → services (fiat toggle off) → the unlocked
/// mainnet scenes (`receive`, `settings`, `about`) → the offline world's relaunch
/// (`lock`, LAST of the mainnet scenes) → the regtest world boots its own two-phase
/// lifecycle (steady → onboarding → Done → relaunch → unlock → steady, then funded +
/// real sends) for the data scenes. Each world's addresses stay in its own network
/// (one network per scene).
pub struct ShotCtx {
    /// The offline mainnet world (always present).
    mainnet: World,
    /// The live regtest world (only when the runner passed harness ports).
    regtest: Option<World>,
    /// The throwaway onboarding-verify world (P6-W6b): rebuilt fresh per render of
    /// the `onboarding-create-verify` scene — the verify screen is a one-pass state
    /// the mainnet world's flow never re-enters, so each render gets a genuine
    /// first-time verify draw.
    verify: Option<World>,
    /// The restore-vector world (P6-W6b): the third (harness-kind) world whose
    /// wallet is restored from [`VECTOR_12`]; serves the restore-progress,
    /// security-words and settings-busy scenes.
    restore: Option<World>,
    /// Render counter for the verify world's per-render fresh dirs (unique names).
    verify_seq: u32,
    /// Dirs of superseded verify/restore worlds (Drop removes them; the live
    /// world's own dir is removed alongside it).
    dead_dirs: Vec<PathBuf>,
    /// Which world the next scene action targets.
    active: ShotWorld,
}

impl ShotCtx {
    /// A fresh world: empty temp dirs (any leftover from an earlier run of this process
    /// is removed first) and the regtest world only when the runner passed harness
    /// ports through `RL_SHOTS_REGTEST_PORTS`.
    pub fn new() -> Result<Self, ShotError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let mainnet_dir = base.join(format!("rl-ui-shots-mainnet-{pid}"));
        let _ = std::fs::remove_dir_all(&mainnet_dir);
        std::fs::create_dir_all(&mainnet_dir)
            .map_err(|e| format!("create {}: {e}", mainnet_dir.display()))?;
        let mainnet = World::new(WorldKind::MainnetDead, mainnet_dir);
        let regtest = match std::env::var("RL_SHOTS_REGTEST_PORTS") {
            Ok(v) if !v.trim().is_empty() => {
                let ports = parse_port_list(&v);
                assert!(
                    !ports.is_empty(),
                    "RL_SHOTS_REGTEST_PORTS is set but parses to no host:port pairs: {v:?}"
                );
                let dir = base.join(format!("rl-ui-shots-regtest-{pid}"));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("create {}: {e}", dir.display()))?;
                let mut world = World::new(WorldKind::Regtest(ports), dir);
                world.auto_lock_off = true;
                world.electrum = parse_electrum_list(
                    &std::env::var("RL_SHOTS_REGTEST_ELECTRUM").unwrap_or_default(),
                );
                Some(world)
            }
            _ => None,
        };
        Ok(Self {
            mainnet,
            regtest,
            verify: None,
            restore: None,
            verify_seq: 0,
            dead_dirs: Vec::new(),
            active: ShotWorld::Mainnet,
        })
    }

    /// True when the runner passed harness ports (the data scenes can run; without
    /// them they print `E2E-SKIP:` instead of rendering).
    pub fn has_regtest(&self) -> bool {
        self.regtest.is_some()
    }

    /// Targets the offline mainnet world. Switches the active world (stopping the
    /// regtest app first if it is running) and boots the world if it is stopped —
    /// a fresh dir opens at the welcome screen for the onboarding scenes.
    ///
    /// It deliberately does NOT navigate or unlock: the registry order keeps every
    /// mainnet scene on the young instance (`lock`, the only scene that relaunches
    /// this world — an existing wallet then opens on the lock screen — runs LAST of
    /// them), so a scene never faces a locked relaunch here. And a navigation into
    /// Home before the services save has landed would both flip the route out from
    /// under the next scene and fire the fiat-price fetch while the toggle is still
    /// ON in the persisted settings — a real internet call that blocks the single
    /// command thread and can stall the wallet work the scenes queue behind it. The
    /// scenes land on Home themselves (the rail lives there).
    pub fn use_mainnet(&mut self) -> Result<(), ShotError> {
        self.stop_others_except(ShotWorld::Mainnet);
        self.active = ShotWorld::Mainnet;
        if self.mainnet.app.is_none() {
            self.mainnet.boot()?;
        }
        Ok(())
    }

    /// Stops every world except `keep` (drains their Cores). The Core slot is
    /// process-wide, so only one world's app may run at a time; stopping the
    /// others before booting the kept one keeps the slot free (a stop may take
    /// a few seconds to drain past the product's shutdown bound — the boot's
    /// own retry loop covers the tail).
    fn stop_others_except(&mut self, keep: ShotWorld) {
        if keep != ShotWorld::Mainnet {
            self.mainnet.stop();
        }
        if keep != ShotWorld::Regtest {
            self.regtest.as_mut().map(World::stop);
        }
        if keep != ShotWorld::Verify {
            self.verify.as_mut().map(World::stop);
        }
        if keep != ShotWorld::Restore {
            self.restore.as_mut().map(World::stop);
        }
    }

    /// Targets the live regtest world. An error when the runner passed no ports.
    /// Runs the full two-phase lifecycle when the wallet does not exist yet (see
    /// [`World::stage_rt_unlocked_home`]); on a later switch it reboots the stopped
    /// world and unlocks it.
    pub fn use_regtest(&mut self) -> Result<(), ShotError> {
        if self.regtest.is_none() {
            return Err(Box::<dyn std::error::Error>::from(
                "no regtest world (RL_SHOTS_REGTEST_PORTS unset)",
            ));
        }
        // The Core slot is process-wide: stop the other worlds before this one
        // runs (a no-op when they are already stopped).
        self.stop_others_except(ShotWorld::Regtest);
        if self.active != ShotWorld::Regtest {
            self.active = ShotWorld::Regtest;
        }
        let Some(rt) = self.regtest.as_mut() else {
            return Err(Box::<dyn std::error::Error>::from(
                "no regtest world (RL_SHOTS_REGTEST_PORTS unset)",
            ));
        };
        if rt.unlocked && rt.app.is_some() {
            // Already up and unlocked (a data scene ran before this one).
            if self.route_now()? != Screen::Home {
                let app = self.app()?;
                app.global::<rl_gui::Nav>().invoke_item_selected(5); // Home
                self.pump("home", 10, |v| v.route() == Screen::Home)?;
            }
            return Ok(());
        }
        rt.stage_rt_unlocked_home()
    }

    /// Rebuilds the throwaway onboarding-verify world from scratch (P6-W6b) and
    /// drives it to the VERIFY step: fresh temp dir → bootstrap → welcome → create
    /// → name + password → the words step → the verify step. The verify screen is a
    /// one-pass state (the mainnet world's flow completes past it in
    /// [`Self::stage_services`] and the create VM has no transition back), so every
    /// render of `onboarding-create-verify` gets a genuine first-time verify draw —
    /// a fresh wallet on a fresh dir each time. The superseded world's dir moves to
    /// [`Self::dead_dirs`] (Drop removes it).
    pub fn use_verify_fresh(&mut self) -> Result<(), ShotError> {
        self.stop_others_except(ShotWorld::Verify);
        if let Some(mut old) = self.verify.take() {
            old.stop();
            self.dead_dirs.push(old.dir);
        }
        self.verify_seq += 1;
        let base = std::env::temp_dir();
        let dir = base.join(format!(
            "rl-ui-shots-verify-{}-{}",
            std::process::id(),
            self.verify_seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let mut world = World::new(WorldKind::MainnetDead, dir);
        world.boot()?;
        self.active = ShotWorld::Verify;
        self.verify = Some(world);
        let app = self.app()?;
        app.global::<rl_gui::OnboardingWelcome>()
            .invoke_create_selected();
        self.pump("verify: create screen", 10, |v| {
            v.route() == Screen::OnboardingCreate
        })?;
        let app = self.app()?;
        let o = app.global::<rl_gui::Onboarding>();
        o.set_name(WALLET_NAME.into());
        o.set_password(VAULT_PASSWORD.into());
        o.set_confirm_password(VAULT_PASSWORD.into());
        o.invoke_create_requested();
        self.pump("verify: create wallet", 30, |v| {
            v.onboarding_create().step() == Step::Words && v.onboarding_create().created()
        })?;
        app.global::<rl_gui::Onboarding>().invoke_wrote_down();
        self.pump("verify: verify step", 10, |v| {
            v.onboarding_create().step() == Step::Verify
        })
    }

    /// Boots a FRESH restore-vector world on a new temp dir (the harness-kind
    /// world; the superseded one, if any, is stopped and its dir moved to
    /// [`Self::dead_dirs`]). Shared by [`Self::use_restore_world`] and
    /// [`Self::stage_restore_restoring`].
    fn restore_boot_fresh(&mut self) -> Result<(), ShotError> {
        let ports = match self.regtest.as_ref().map(|r| &r.kind) {
            Some(WorldKind::Regtest(ports)) => ports.clone(),
            _ => {
                return Err(Box::<dyn std::error::Error>::from(
                    "no regtest world (RL_SHOTS_REGTEST_PORTS unset)",
                ));
            }
        };
        self.stop_others_except(ShotWorld::Restore);
        self.active = ShotWorld::Restore;
        if let Some(mut old) = self.restore.take() {
            old.stop();
            self.dead_dirs.push(old.dir);
        }
        self.verify_seq += 1;
        let base = std::env::temp_dir();
        let dir = base.join(format!(
            "rl-ui-shots-restore-{}-{}",
            std::process::id(),
            self.verify_seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let mut world = World::new(WorldKind::Regtest(ports), dir);
        world.boot()?;
        self.restore = Some(world);
        Ok(())
    }

    /// Targets the restore-vector world (P6-W6b): the third world, regtest-harness
    /// kind, whose wallet is RESTORED from [`VECTOR_12`] rather than created. Boots
    /// it when it has no app yet and leaves it running for the restore-progress /
    /// security-words / settings-busy scenes. An error when the runner passed no
    /// harness ports (the registry marks those scenes `Regtest`, so they skip
    /// without a harness anyway).
    pub fn use_restore_world(&mut self) -> Result<(), ShotError> {
        if self.restore.as_ref().is_some_and(|r| r.app.is_some()) {
            self.stop_others_except(ShotWorld::Restore);
            if self.active != ShotWorld::Restore {
                self.active = ShotWorld::Restore;
            }
            return Ok(());
        }
        self.restore_boot_fresh()
    }

    /// Drives the restore-vector world to its "Restoring…" state (P6-W6b):
    /// welcome → create → the restore screen → the vector form filled → restore
    /// fired → the Restoring step with a live progress line. The wallet is a fresh
    /// dir restored from [`VECTOR_12`] (the BIP39 vector the card allows); the
    /// scene draws mid-restore and the world is left here for the security-words
    /// scene to complete (services → Done → Home).
    ///
    /// A world left by a previous variant is already PAST its welcome screen (its
    /// restore ran and finished), and the restore form can only be driven from
    /// the welcome screen — so any non-welcome route rebuilds on a fresh dir.
    pub fn stage_restore_restoring(&mut self) -> Result<(), ShotError> {
        let has = self.restore.as_ref().is_some_and(|r| r.app.is_some());
        // Reuse only when the world is still on its welcome screen (a fresh boot
        // lands there); a world left by a previous variant is past its one-pass
        // form, and a world with no app needs booting either way.
        let at_welcome = has && matches!(self.route_now().ok(), Some(Screen::OnboardingWelcome));
        if !has || !at_welcome {
            self.restore_boot_fresh()?;
        } else {
            self.stop_others_except(ShotWorld::Restore);
            if self.active != ShotWorld::Restore {
                self.active = ShotWorld::Restore;
            }
        }
        let app = self.app()?;
        app.global::<rl_gui::OnboardingWelcome>()
            .invoke_create_selected();
        self.pump("restore: create screen", 10, |v| {
            v.route() == Screen::OnboardingCreate
        })?;
        let app = self.app()?;
        app.global::<rl_gui::OnboardingWelcome>()
            .invoke_restore_selected();
        self.pump("restore: restore screen", 10, |v| {
            v.route() == Screen::OnboardingRestore
        })?;
        let app = self.app()?;
        let r = app.global::<rl_gui::OnboardingRestore>();
        r.set_name(WALLET_NAME.into());
        r.set_password(VAULT_PASSWORD.into());
        r.set_confirm_password(VAULT_PASSWORD.into());
        r.set_words(VECTOR_12.into());
        r.invoke_words_edited(VECTOR_12.into());
        // begin_restore gates on words_ok, which becomes true only when the
        // check_words round-trip lands (vm/onboarding_restore.rs
        // begin_check/apply_check_words) — a restore request fired before that
        // is dropped and the step stays on the form forever.
        self.pump("restore: words valid", 20, |v| {
            v.onboarding_restore().words_ok()
        })?;
        let app = self.app()?;
        app.global::<rl_gui::OnboardingRestore>()
            .invoke_restore_requested();
        // Fast cadence: the Restoring step lives only as long as the restore scan
        // is in flight — a few ms on the regtest mesh (the IBD of a few hundred
        // empty blocks is one 500-block batch), so the 10 ms pump cadence never
        // samples it (its catch coalesces with the step's completion into one
        // drain).
        self.pump_fast("restore: restoring", 60, |v| {
            let r = v.onboarding_restore();
            r.step() == RestoreStep::Restoring && !r.progress().is_empty()
        })
    }

    /// Completes the restore-vector world's lifecycle from "Restoring…" to an
    /// unlocked Home (P6-W6b): the scan settles → the VM routes the services
    /// screen → the settings load → the fiat toggle OFF (no price fetch) → Done →
    /// Home → steady. Idempotent when the world is already at Home or parked
    /// on any app screen by a previous render's navigation (it then only
    /// settles); a world left on the restore form resumes its restore.
    pub fn stage_restore_home(&mut self) -> Result<(), ShotError> {
        self.use_restore_world()?;
        let route = self.route_now()?;
        match route {
            // The restore already completed and a previous render navigated on
            // (settings-security-words' own reveal leaves the world on
            // SettingsSecurity): a re-render must not re-run the lifecycle —
            // the world is done, just settle it.
            Screen::Home
            | Screen::Activity
            | Screen::TxDetail
            | Screen::Futures
            | Screen::Send
            | Screen::SendReview
            | Screen::SendReviewFuture
            | Screen::Assets
            | Screen::AssetDetail
            | Screen::Receive
            | Screen::AddressBook
            | Screen::Settings
            | Screen::SettingsNetwork
            | Screen::SettingsSecurity
            | Screen::About
            | Screen::Lock => return self.wait_steady("restore world steady"),
            // Left on the restore form with a dropped request (fired before
            // words_ok landed → begin_restore never started). Wait for the
            // check result, then re-fire: the form properties persist in the
            // live world, and a restore already in flight makes the re-fire a
            // no-op (begin_restore bails while restore_in_flight).
            Screen::OnboardingRestore => {
                self.pump("restore: words valid", 20, |v| {
                    v.onboarding_restore().words_ok()
                })?;
                let app = self.app()?;
                app.global::<rl_gui::OnboardingRestore>()
                    .invoke_restore_requested();
            }
            // OnboardingServices: already there — the pump passes immediately.
            // The wallet-less screens can't reach it — the pump times out
            // honestly (an upstream scene failed).
            Screen::OnboardingServices
            | Screen::OnboardingWelcome
            | Screen::OnboardingCreate
            | Screen::OnboardingImport => {}
            // A route added after this screen set: the world is past onboarding —
            // settle it like the app screens above.
            _ => return self.wait_steady("restore world steady"),
        }
        self.pump("restore: complete → services", 180, |v| {
            v.route() == Screen::OnboardingServices
        })?;
        self.pump("restore: services load", 30, |v| {
            v.onboarding_services().load_state() == LoadState::Loaded
        })?;
        self.set_fiat_off()?;
        let app = self.app()?;
        app.global::<rl_gui::OnboardingServices>()
            .invoke_done_requested();
        self.pump("restore: services done → home", 30, |v| {
            v.onboarding_services().saved() && v.route() == Screen::Home
        })?;
        self.wait_steady("restore world steady")
    }

    /// Stops whatever app the active world is running (the kit scenes render
    /// standalone components and must free the window; the Core slot frees up, so a
    /// second bootstrap can start in this process).
    pub fn stop(&mut self) {
        match self.active {
            ShotWorld::Mainnet => self.mainnet.stop(),
            ShotWorld::Regtest => {
                if let Some(rt) = self.regtest.as_mut() {
                    rt.stop();
                }
            }
            ShotWorld::Verify => {
                if let Some(v) = self.verify.as_mut() {
                    v.stop();
                }
            }
            ShotWorld::Restore => {
                if let Some(r) = self.restore.as_mut() {
                    r.stop();
                }
            }
        }
    }

    // -- delegate to the active world ----------------------------------------

    /// The current app (an error while none is running).
    pub fn app(&self) -> Result<&Rc<rl_gui::App>, ShotError> {
        self.active_world().app()
    }

    /// The current route without pumping.
    pub fn route_now(&self) -> Result<Screen, ShotError> {
        self.active_world().route_now()
    }

    /// P6-X35: hand the app VM a Tools door (the consolidation scenes' fixed
    /// plans: the scripted wallet holds no coins to plan with).
    pub fn set_tools_door(
        &self,
        door: std::sync::Arc<dyn rl_gui::vm::tools::ToolsDoor>,
    ) -> Result<(), ShotError> {
        let vm = self.active_world().vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_tools_door(door);
        Ok(())
    }

    /// P6-AS9a: hand the app VM a create-asset door (the form's shot world:
    /// the offline mainnet has no Core to ask for the owner choices).
    pub fn set_asset_create_door(
        &self,
        door: std::sync::Arc<dyn rl_gui::vm::asset_create::AssetCreateDoor>,
    ) -> Result<(), ShotError> {
        let vm = self.active_world().vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_asset_create_door(door);
        Ok(())
    }

    /// Switches the active world's fiat-price toggle OFF through the product's own
    /// onboarding-services setting (delegates to [`World::set_fiat_off`]) — no shot
    /// settles a live price.
    pub fn set_fiat_off(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().set_fiat_off()
    }

    /// P6-X39: swaps the active world's price lookup (the VM's price seam — the
    /// stand-in for the price server, never view-model state) and makes the next
    /// lookup due, so the product's own schedule asks the new source on the next
    /// pump (delegates to [`World::swap_price_source`]).
    pub fn swap_price_source(&self, source: PriceSource) -> Result<(), ShotError> {
        self.active_world().swap_price_source(source)
    }

    /// P6-X110: [`World::feed_sync`] on the active world.
    pub fn feed_sync(
        &self,
        sync: rl_core::api::SyncProgress,
        state: rl_core::spv::ScanState,
        t_ms: i64,
    ) -> Result<(), ShotError> {
        self.active_world().feed_sync(sync, state, t_ms)
    }

    /// P6-X110: [`World::reset_bar`] on the active world.
    pub fn reset_bar(&self) -> Result<(), ShotError> {
        self.active_world().reset_bar()
    }

    /// A fixed number of ticks — for screens whose offline result is deterministic
    /// (a local call failing fast, an empty list settling).
    pub fn pump_ticks(&self, n: usize) {
        self.active_world().pump_ticks(n)
    }

    /// Pump until `pred` holds or `secs` elapse (tests wait for a condition, never a
    /// fixed duration; the sleep is the poll interval).
    pub fn pump(
        &self,
        what: &str,
        secs: u64,
        pred: impl Fn(&AppVm) -> bool,
    ) -> Result<(), ShotError> {
        self.active_world().pump(what, secs, pred)
    }

    /// Fast-cadence pump (see [`World::pump_fast`]) — transient states on the
    /// regtest mesh. A scene that draws the state this pump caught must call
    /// `draw` immediately after (draw does not tick first, so the frame shows
    /// exactly the caught state; a later tick would race the transient out of
    /// its window).
    pub fn pump_fast(
        &self,
        what: &str,
        secs: u64,
        pred: impl Fn(&AppVm) -> bool,
    ) -> Result<(), ShotError> {
        self.active_world().pump_fast(what, secs, pred)
    }

    /// Waits for this world's Core to reach its steady state (the product's `Home`
    /// sync status) before drawing: a scene that shows Home draws the settled
    /// state, never a mid-rescan pill (P6-W6a-F3 — a funded rescan still running at
    /// draw time left `Syncing 100 %` in the shot while another showed `Synced · #N`).
    pub fn wait_steady(&self, what: &str) -> Result<(), ShotError> {
        self.active_world().wait_steady(what)
    }

    /// True when this world's Home sync pill is already at its steady value
    /// (a plain read — no pumping).
    pub fn steady_now(&self) -> bool {
        self.active_world().steady_now()
    }

    /// Mines one empty block through the harness so the tip advances (see
    /// [`World::rt_mine_empty`]).
    pub fn rt_mine_empty(&self) -> Result<(), ShotError> {
        self.active_world().rt_mine_empty()
    }

    /// Draw the current app at `(width, height)` in `dark` mode (the shared draw
    /// procedure: theme, size, forced repaint, buffer).
    pub fn draw(
        &self,
        window: &Rc<MinimalSoftwareWindow>,
        dark: bool,
        width: u32,
        height: u32,
    ) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
        self.active_world().draw(window, dark, width, height)
    }

    /// Scroll the screen's Flickable to the end of its content with REAL window input
    /// (P6-W6b-F1). Two press+drag gestures over `pos` (`drag_pass`):
    ///
    /// 1. A normalizing drag of the content toward the TOP. The ui_shots main loop
    ///    reuses one world and one software window for every theme and size variant, so
    ///    the flickable's `content_y` persists between variants: by the third variant it
    ///    can already be clamped at the BOTTOM for the current size (a smaller variant
    ///    scrolls further than the larger one allows, and the resize back clamps it to
    ///    exactly that max) — an upward drag from there would change no frame at all.
    ///    Dragging to the top first puts every variant in the same known state (a no-op
    ///    when already there; zero changed steps is fine in this pass).
    /// 2. The scroll itself: drag the pointer UP in 40 px steps (the pointer may leave
    ///    the window — once the flickable grabs it, positions are never re-hit-tested),
    ///    release, then pump until two consecutive frames are identical.
    ///
    /// A slint Flickable (`mouse-drag-pan-enabled` by default) intercepts a press
    /// followed, within 500 ms (`DURATION_THRESHOLD`, flickable.rs), by a move of more
    /// than 8 px (`DISTANCE_THRESHOLD`) in a scrollable direction, GRABS the pointer and
    /// applies every mouse delta directly to `content_y` (clamped by `ensure_in_bound`);
    /// once captured, later moves are intercepted whatever the time. Unlike a wheel
    /// event — probed: accepted only in the left ~20 % label column, dropped everywhere
    /// else — a captured drag is never stolen by a child, so the last child lands flush
    /// with the flickable's bottom edge at every size, even when the drag path crosses
    /// the word card's bounded inner list (which therefore stays at rest). The last
    /// three steps are 2 px to keep the release velocity (and the momentum fling) near
    /// zero.
    ///
    /// Timing hazard: `current_tick()` is REAL time, refreshed only by
    /// `update_timers_and_animations()` — which `draw` and `tick_once` call around every
    /// render — and in this debug build one render plus one app tick can elapse more
    /// than 500 ms. A first `PointerMoved` after such a gap is NOT intercepted and the
    /// whole drag silently does nothing (the darkx1024 failure). Each gesture therefore
    /// refreshes the tick immediately before the press and sends its FIRST move (40 px,
    /// over the distance threshold) straight after the press, with no pump or draw in
    /// between.
    ///
    /// `pos` must be a point whose press falls through to the flickable: the left ~20 %
    /// column (non-interactive label texts) is probed live at both sizes. Returns an
    /// error unless the scrolling gesture changed the frame on at least three drag
    /// steps — the shot fails loudly instead of silently rendering the unscrolled fold.
    pub fn scroll_to_bottom(
        &self,
        window: &Rc<MinimalSoftwareWindow>,
        dark: bool,
        width: u32,
        height: u32,
        pos: LogicalPosition,
    ) -> Result<(), ShotError> {
        // Normalizing pass: the content to the top (a no-op when already there).
        let _at_top = self.drag_pass(window, dark, width, height, pos, true)?;
        // The scroll: the content to the bottom, with the loud check.
        let changed_steps = self.drag_pass(window, dark, width, height, pos, false)?;
        if changed_steps < 3 {
            return Err(format!(
                "the flickable never scrolled from a press+drag over {pos:?} (changed {changed_steps} steps)"
            )
            .into());
        }
        Ok(())
    }

    /// One press+drag gesture: press over `pos`, then move the pointer in 40 px steps in
    /// the `dir` direction (UP when `toward_top` is false — content toward the bottom —
    /// DOWN when true; the last three steps are 2 px), release, and pump until two
    /// consecutive frames are identical (so any momentum fling settles at its clamped
    /// edge). Returns the number of steps whose frame changed.
    /// P6-X55: hides an on-screen toast before a coordinate press. Headless, a toast
    /// never times out (no clock), and since P6-X54 the chip takes a click (it closes
    /// the toast), so a chip over the press point would swallow it. The app's own
    /// `toast-hide()` clears it (the frame then shows no stale toast either).
    pub fn hide_toast_before_press(&self) -> Result<(), ShotError> {
        let app = self.app()?;
        if app.get_toast_visible() {
            println!(
                "ui-shots: toast {:?} hidden before a press",
                app.get_toast_message().as_str()
            );
            app.invoke_toast_hide();
        }
        Ok(())
    }

    fn drag_pass(
        &self,
        window: &Rc<MinimalSoftwareWindow>,
        dark: bool,
        width: u32,
        height: u32,
        pos: LogicalPosition,
        toward_top: bool,
    ) -> Result<u32, ShotError> {
        self.hide_toast_before_press()?;
        let app = self.app()?;
        let win = app.window();
        let button = PointerEventButton::Left;
        let dir: f32 = if toward_top { 1.0 } else { -1.0 };
        // Fresh real-time tick right before the press, and the first move straight
        // after it (no pump, no draw): the flickable's 500 ms intercept window is
        // measured against `current_tick()`, which only moves on
        // `update_timers_and_animations` — see `scroll_to_bottom`.
        slint::platform::update_timers_and_animations();
        win.dispatch_event_with_result(WindowEvent::PointerPressed {
            position: pos,
            button,
        })
        .map_err(|e| format!("press not dispatched: {e}"))?;
        let mut prev: Option<Vec<PremultipliedRgbaColor>> = None;
        let mut stable = 0u32;
        let mut changed_steps = 0u32;
        let mut y = pos.y;
        for i in 0..60 {
            let step = if i >= 57 { 2.0 } else { 40.0 };
            y += dir * step;
            win.dispatch_event_with_result(WindowEvent::PointerMoved {
                position: LogicalPosition::new(pos.x, y),
            })
            .map_err(|e| format!("drag move not dispatched: {e}"))?;
            if i == 0 {
                // The first move lands inside the intercept window: no tick ran
                // between the press and this move.
                continue;
            }
            self.pump_ticks(1);
            let frame = self.draw(window, dark, width, height)?;
            if prev.as_ref().is_some_and(|p| !frames_equal(p, &frame)) {
                changed_steps += 1;
                stable = 0;
            } else if prev.is_some() {
                stable += 1;
            }
            prev = Some(frame);
            if stable >= 2 && i >= 3 {
                break;
            }
        }
        win.dispatch_event_with_result(WindowEvent::PointerReleased {
            position: LogicalPosition::new(pos.x, y),
            button,
        })
        .map_err(|e| format!("release not dispatched: {e}"))?;
        // Let any momentum fling settle — it clamps at the same edge.
        let mut stable = 0u32;
        for _ in 0..150 {
            self.pump_ticks(1);
            let frame = self.draw(window, dark, width, height)?;
            stable = if prev.as_ref().is_some_and(|p| frames_equal(p, &frame)) {
                stable + 1
            } else {
                0
            };
            prev = Some(frame);
            if stable >= 2 {
                break;
            }
        }
        Ok(changed_steps)
    }

    // -- scene stage helpers (delegate to the active world) -------------------

    /// A never-opened wallet: one bootstrap (first route: the welcome screen).
    /// Forward-idempotent: onboarding is one-way (welcome → create → restore →
    /// import → services), so a re-entry after the flow already moved past the
    /// welcome counts as satisfied — the welcome scene itself runs before any
    /// forward move, when the route is genuinely the welcome screen.
    pub fn stage_welcome(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_welcome()
    }

    /// The create screen (the welcome's "Create" choice).
    pub fn stage_create(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_create()
    }

    /// The restore screen (the welcome's "Restore" choice, reached through create —
    /// onboarding is one-way forward).
    pub fn stage_restore(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_restore()
    }

    /// The import screen (the welcome's "Import" choice, reached through create and
    /// restore — onboarding is one-way forward).
    pub fn stage_import(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_import()
    }

    /// The outbound-services screen: the whole create flow through the product's own
    /// callbacks (back to create → name + password → the words → verify three → the
    /// services screen, loaded). Idempotent once the wallet exists.
    pub fn stage_services(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_services()
    }

    /// The unlocked home: finish the services screen (Done → the wallet's settings
    /// save, local) and land on Home. Idempotent once unlocked.
    pub fn stage_home(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_home()
    }

    /// A rail pick by screen (the nav rail's `item-selected` callback — the product
    /// path for Home/Activity/Futures/Assets/AddressBook/Settings).
    pub fn rail(&mut self, screen: Screen) -> Result<(), ShotError> {
        self.active_world().rail(screen)
    }

    /// The relaunch on a dir that already holds a wallet (first route: the lock
    /// screen). Creates the wallet through the product's onboarding first if needed
    /// (a `--screen lock` run still gets a real wallet, not a hand-made one).
    pub fn stage_locked(&mut self) -> Result<(), ShotError> {
        self.active_world_mut().stage_locked()
    }

    // -- regtest data-scene helpers (delegate to the regtest world) -----------

    /// The regtest world's receive address, read through the product's own receive
    /// screen (Home → receive → the address text).
    pub fn rt_receive_address(&mut self) -> Result<String, ShotError> {
        self.require_regtest()?.rt_receive_address()
    }

    /// A live faucet address from the harness (the send-recipient target).
    pub fn rt_faucet_address(&mut self) -> Result<String, ShotError> {
        self.require_regtest()?.rt_faucet_address()
    }

    /// Funds this world's receive address with `rtm` RTM through the harness (fund →
    /// mine-tx → settle) and waits for the confirmed balance to show it in the
    /// product.
    pub fn rt_fund(&mut self, rtm: f64) -> Result<(), ShotError> {
        self.require_regtest()?.rt_fund(rtm)
    }

    /// Ensures the world's funding fixture (home's 5 RTM) shows in the product:
    /// takes the receive address, then funds — a no-op when the confirmed
    /// balance already shows the fixture (P6-X90). Scenes whose preconditions
    /// need spendable funds or booked rows call this first: on a slow machine
    /// home's own gate can expire before the faucet payment lands, leaving a
    /// later scene an unfunded world, and a standalone run never runs home at
    /// all.
    pub fn rt_ensure_world_funded(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_ensure_world_funded()
    }

    /// A real plain send through the product's send form (see [`World::rt_plain_send`]).
    pub fn rt_plain_send(
        &mut self,
        to: &str,
        rtm: f64,
        label: &str,
        preset: u32,
    ) -> Result<(), ShotError> {
        self.require_regtest()?
            .rt_plain_send(to, rtm, label, preset)
    }

    /// Fills the send form (address + amount + label + fee preset; see
    /// [`World::rt_fill_form`]) and waits for Next to enable.
    pub fn rt_fill_form(
        &mut self,
        to: &str,
        rtm: f64,
        label: &str,
        preset: u32,
    ) -> Result<(), ShotError> {
        self.require_regtest()?.rt_fill_form(to, rtm, label, preset)
    }

    /// Turns Send all on (waiting for the preview to land) or off (see
    /// [`World::rt_send_all`]) — P6-V05 `send-all`.
    pub fn rt_send_all(&mut self, on: bool) -> Result<(), ShotError> {
        self.require_regtest()?.rt_send_all(on)
    }

    /// Closes an open send sheet through the product's cancel button.
    pub fn rt_sheet_cancel(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_sheet_cancel()
    }

    /// Issues a plain asset through the harness with `name` (see
    /// [`World::rt_asset_issue`]) — P6-W6b `assets-long`.
    pub fn rt_asset_issue(&mut self, name: &str, amount: &str) -> Result<(), ShotError> {
        self.require_regtest()?.rt_asset_issue(name, amount)
    }

    /// Confirms an open plain-send sheet (vault password → confirm) and waits for the
    /// broadcasted txid; returns it (display form — the same format the harness RPCs
    /// take).
    pub fn rt_sheet_confirm(&mut self) -> Result<String, ShotError> {
        self.require_regtest()?.rt_sheet_confirm()
    }

    /// Converts the open plain draft into a future draft (`blocks` lock) and waits
    /// for the future fields to be ready (the sheet stays open).
    pub fn rt_future_build(&mut self, blocks: u64) -> Result<(), ShotError> {
        self.require_regtest()?.rt_future_build(blocks)
    }

    /// This run's name for a harness-issued asset (`base` + the per-run suffix;
    /// the shared long-lived env keeps earlier runs' assets, so fixed names
    /// collide — see [`World::asset_name`]).
    pub fn asset_name(&mut self, base: &str) -> Result<String, ShotError> {
        Ok(self.require_regtest()?.asset_name(base))
    }

    /// True when an Assets row matching `name` is already on screen (the scene
    /// idempotency guard on a reused env — see [`World::asset_row_present`]).
    pub fn asset_row_present(&mut self, name: &str) -> Result<bool, ShotError> {
        Ok(self.require_regtest()?.asset_row_present(name))
    }

    /// The number of rows on the Assets screen (scene list-length guards).
    pub fn asset_row_count(&mut self) -> Result<usize, ShotError> {
        Ok(self.require_regtest()?.asset_row_count())
    }

    /// The number of rows on the Activity screen (scene list-length guards).
    pub fn activity_row_count(&mut self) -> Result<usize, ShotError> {
        Ok(self.require_regtest()?.asset_row_count_activity())
    }

    /// Issues a plain asset through the harness (create + mint + send to our receive
    /// address) and waits for the Assets screen to show the row. The asset resolves
    /// as Verified from its on-chain NewAsset payload, so the product allows sending
    /// it.
    pub fn rt_assets(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_assets()
    }

    /// Selects the plain asset row (the detail form opens) and waits for it.
    pub fn rt_asset_select(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_asset_select()
    }

    /// Drives the product to the fungible-asset review sheet (see [`World::rt_asset_sheet`]).
    pub fn rt_asset_sheet(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_asset_sheet()
    }

    /// Drives the product to the unique (NFT) review sheet (see
    /// [`World::rt_asset_unique_sheet`]); `false` = the Assets list is left on screen.
    pub fn rt_asset_unique_sheet(&mut self) -> Result<bool, ShotError> {
        self.require_regtest()?.rt_asset_unique_sheet()
    }

    /// The asset scenes' last check before the draw (see
    /// [`World::rt_asset_sheet_recheck`]); `unique` picks the NFT variant.
    pub fn rt_asset_sheet_recheck(&mut self, unique: bool) -> Result<(), ShotError> {
        self.require_regtest()?.rt_asset_sheet_recheck(unique)
    }

    /// Adds `n` address-book entries through the product's own add-contact flow (one
    /// is a long 64-char contact name — the product's name limit — to exercise
    /// clipping).
    pub fn rt_contacts(&mut self, n: usize, faucet: &str) -> Result<(), ShotError> {
        self.require_regtest()?.rt_contacts(n, faucet)
    }

    /// Opens a tx detail through the product's own row click: Activity → first row →
    /// its txid → the detail screen (waits for the detail to load).
    pub fn rt_open_tx_detail(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_open_tx_detail()
    }

    /// Mines a broadcasted tx (`mine-tx`) and lets the chain settle (`settle`) on the
    /// regtest world (the product then sees it confirmed on its next sync tick).
    pub fn rt_mine_settle(&mut self, txid: &str) -> Result<(), ShotError> {
        self.require_regtest()?.rt_mine_settle(txid)
    }

    /// The regtest world (an error when the runner passed no ports).
    fn require_regtest(&mut self) -> Result<&mut World, ShotError> {
        self.regtest.as_mut().ok_or_else(|| {
            Box::<dyn std::error::Error>::from("no regtest world (RL_SHOTS_REGTEST_PORTS unset)")
        })
    }

    /// The active world (immutable).
    fn active_world(&self) -> &World {
        match self.active {
            ShotWorld::Mainnet => &self.mainnet,
            ShotWorld::Regtest => self.regtest.as_ref().unwrap_or(&self.mainnet),
            // The Verify/Restore worlds are built on demand by their use_*
            // helpers; when one is active its slot is populated (the helpers set
            // `active` only after building). A stopped sibling world still sits
            // in its slot (app=None), so each arm reads ONLY its own slot —
            // falling back to the mainnet world when its own slot is empty (a
            // defensive read, never a panic on external data).
            ShotWorld::Verify => self.verify.as_ref().unwrap_or(&self.mainnet),
            ShotWorld::Restore => self.restore.as_ref().unwrap_or(&self.mainnet),
        }
    }

    /// The active world (mutable).
    fn active_world_mut(&mut self) -> &mut World {
        match self.active {
            ShotWorld::Mainnet => &mut self.mainnet,
            ShotWorld::Regtest => self.regtest.as_mut().unwrap_or(&mut self.mainnet),
            ShotWorld::Verify => match self.verify.as_mut() {
                Some(w) => w,
                None => &mut self.mainnet,
            },
            ShotWorld::Restore => match self.restore.as_mut() {
                Some(w) => w,
                None => &mut self.mainnet,
            },
        }
    }
}

impl Drop for ShotCtx {
    fn drop(&mut self) {
        self.mainnet.stop();
        if let Some(rt) = self.regtest.as_mut() {
            rt.stop();
        }
        if let Some(v) = self.verify.as_mut() {
            v.stop();
        }
        if let Some(r) = self.restore.as_mut() {
            r.stop();
        }
        let _ = std::fs::remove_dir_all(&self.mainnet.dir);
        if let Some(rt) = &self.regtest {
            let _ = std::fs::remove_dir_all(&rt.dir);
        }
        if let Some(v) = &self.verify {
            let _ = std::fs::remove_dir_all(&v.dir);
        }
        if let Some(r) = &self.restore {
            let _ = std::fs::remove_dir_all(&r.dir);
        }
        for d in &self.dead_dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// Parses `RL_SHOTS_REGTEST_PORTS` (comma-separated `host:port` pairs).
fn parse_port_list(v: &str) -> Vec<(String, u16)> {
    v.split(',')
        .filter_map(|part| {
            let (host, port) = part.split_once(':')?;
            let host = host.trim();
            if host.is_empty() {
                return None;
            }
            Some((host.to_string(), port.trim().parse().ok()?))
        })
        .collect()
}

/// Parses `RL_SHOTS_REGTEST_ELECTRUM` (P6-X85): the harness's regtest Electrum
/// endpoints, comma-separated `host:port`; unset or empty = none.
fn parse_electrum_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when the asset review sheet is ON SCREEN: the sheet's global says an
/// asset draft is open AND the router shows the sheet. P6-X85-F1: the global
/// alone is not enough — `use_regtest` sends a re-render back to Home while the
/// draft is still held, so `sheet-open` stays true behind another screen.
fn asset_sheet_on_screen(route: Screen, sheet_open: bool, is_asset: bool) -> bool {
    route == Screen::SendReview && sheet_open && is_asset
}

/// The per-run asset-name suffix: four uppercase letters/digits derived from
/// the process id and boot time (stable for the life of this process, unique
/// across runs sharing a long-lived env — see [`World::asset_name`]).
fn asset_name_suffix() -> String {
    const ABC: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let pid = u64::from(std::process::id());
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let x = pid.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(t);
    (0..4)
        .map(|i| ABC[((x >> (8 * i)) % ABC.len() as u64) as usize] as char)
        .collect()
}

impl World {
    fn new(kind: WorldKind, dir: PathBuf) -> Self {
        Self {
            dir,
            kind,
            app: None,
            created: false,
            unlocked: false,
            self_address: String::new(),
            asset_suffix: asset_name_suffix(),
            issued_assets: Vec::new(),
            auto_lock_off: false,
            electrum: Vec::new(),
        }
    }

    /// A harness-issued asset's name for this run: the `base` plus the per-run
    /// suffix. The regtest env outlives a single ui-shots run (it is shared and
    /// long-lived), and asset names are unique per chain — a fixed name from an
    /// earlier run makes the next run's `createasset` fail ("asset already
    /// exists", P6-FSHOTS). The suffix is derived from the process id + boot
    /// time, so it is unique per run yet STABLE across the run's scenes (they
    /// must target the same asset).
    pub fn asset_name(&self, base: &str) -> String {
        format!("{base}{}", self.asset_suffix)
    }

    /// This run's progress on `name`'s issuance: `(step, create_txid)` or None
    /// (see `issued_assets`).
    fn issued_entry(&self, name: &str) -> Option<(u8, &str)> {
        self.issued_assets
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, step, id)| (*step, id.as_str()))
    }

    /// Record `name`'s issuance progress (`step` >= the stored one).
    fn set_issued(&mut self, name: &str, step: u8, id: &str) {
        match self.issued_assets.iter_mut().find(|(n, _, _)| n == name) {
            Some(e) if e.1 < step => {
                e.1 = step;
                e.2 = id.to_string();
            }
            Some(_) => {}
            None => self
                .issued_assets
                .push((name.to_string(), step, id.to_string())),
        }
    }

    /// True when a row matching `name` (by metadata name or asset id) is
    /// already on the Assets screen — the idempotency guard for the issuance
    /// scenes on a reused env (earlier runs' assets may already be rows).
    fn asset_row_present(&self, name: &str) -> bool {
        self.app().is_ok_and(|app| {
            let rows = app.global::<rl_gui::Assets>().get_rows();
            (0..rows.row_count()).any(|i| {
                rows.row_data(i)
                    .is_some_and(|r| r.name == name || r.asset_id == name)
            })
        })
    }

    /// The number of rows on the Assets screen (0 when no world/app yet).
    fn asset_row_count(&self) -> usize {
        self.app()
            .map(|app| app.global::<rl_gui::Assets>().get_rows().row_count())
            .unwrap_or(0)
    }

    /// The number of rows on the Activity screen (0 when no world/app yet).
    fn asset_row_count_activity(&self) -> usize {
        self.app()
            .map(|app| app.global::<rl_gui::Activity>().get_rows().row_count())
            .unwrap_or(0)
    }

    /// The Core config for this world: the product defaults on our temp dir, with the
    /// network and connect list set per world kind (the offline world keeps the
    /// mainnet default + one dead endpoint; the regtest world dials the harness).
    fn cfg(&self) -> GuiConfig {
        let mut cfg = GuiConfig::defaults(self.dir.clone());
        cfg.language = language();
        // Auto-lock disabled in the live regtest world (P6-FSHOTS): its issuance
        // scenes pump for up to ASSET_ROW_WAIT_SECS with no user action while
        // the wallet's scan works through the DKG-batch backlog — the product's
        // 10-minute idle auto-lock (AppVm::on_auto_lock_tick) would lock the
        // wallet mid-run and the next scene that spends would die with "The
        // wallet is locked" (run 4's send-review SCENE-FAIL). Zero disables it
        // in the product (auto_lock.is_zero() short-circuits the tick).
        // P6-X30: every other world keeps the product default (10). Those
        // worlds render the Security page (`settings-security` offline,
        // `settings-security-words` on the restore world), where a 0 showed
        // "0" and "Enter between 1 and 60 minutes" in the Idle minutes box: a
        // value no gui.toml can hold (the load clamps it into 1–60). Their
        // waits stay far below ten minutes (the longest is the restore's
        // 180 s), and each scene's rail pick counts as activity.
        if self.auto_lock_off {
            cfg.auto_lock_minutes = 0;
        }
        match &self.kind {
            WorldKind::MainnetDead => {
                cfg.connect = vec![(DEAD_ENDPOINT.0.to_string(), DEAD_ENDPOINT.1)];
            }
            WorldKind::Regtest(ports) => {
                cfg.network = Chain::Regtest;
                cfg.connect = ports.clone();
                // P6-X85: the harness's regtest Electrum server, when the runner
                // started one — the metadata ladder's Verified rung, so the asset
                // scenes show real names and reach the real review sheet.
                if !self.electrum.is_empty() {
                    cfg.electrum_enabled = true;
                    cfg.electrum_servers = self.electrum.clone();
                }
            }
        }
        cfg
    }

    /// Bootstrap the real product on `dir` (fresh dir → the welcome screen; a dir with
    /// a wallet → the lock screen — the first-route pick the bootstrap makes).
    ///
    /// The previous app's Core may still be draining past the product's 5 s shutdown
    /// bound (its stop thread runs on after the watchdog detaches — the live side
    /// keeps its dial to the endpoint going until the driver ends it). The Core
    /// slot is process-wide, so until that stop lands, a fresh start reports
    /// `core is already started`: retry with a 250 ms poll until the slot frees (the
    /// stop always finishes on its own — this is a bounded wait on a condition, not
    /// a fixed sleep).
    fn boot(&mut self) -> Result<(), ShotError> {
        if self.app.is_some() {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            match bootstrap(&self.cfg()) {
                Ok(app) => {
                    self.app = Some(app);
                    return Ok(());
                }
                Err(e) => {
                    let msg = e.to_string();
                    let slot_busy = msg.contains("already started");
                    if !slot_busy || started.elapsed() > Duration::from_secs(60) {
                        return Err(format!("bootstrap: start failed: {msg}").into());
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }

    /// Stop the current app (the PLAN §4.5 close path; the Core slot frees up, so a
    /// second bootstrap can start in this process).
    fn stop(&mut self) {
        if let Some(app) = self.app.take() {
            app.stop();
            self.unlocked = false;
        }
    }

    /// The current app (an error while none is running).
    fn app(&self) -> Result<&Rc<rl_gui::App>, ShotError> {
        self.app
            .as_ref()
            .map(|a| &a.app)
            .ok_or_else(|| "no app is bootstrapped".into())
    }

    /// The current app's VM.
    fn vm(&self) -> Result<Rc<Mutex<AppVm>>, ShotError> {
        self.app
            .as_ref()
            .map(|a| a.app_vm.clone())
            .ok_or_else(|| "no app is bootstrapped".into())
    }

    /// The current app's route (the VM locked for the read; a poisoned lock hands
    /// back the inner value — a panic there is unrecoverable anyway).
    fn route_now(&self) -> Result<Screen, ShotError> {
        let handle = self.vm()?;
        let g = handle.lock().unwrap_or_else(|p| p.into_inner());
        Ok(g.route())
    }

    /// P6-X110: one sync line (with its peers and scan state) into the app's VM
    /// at the bar's clock seam `t_ms`.
    fn feed_sync(
        &self,
        sync: rl_core::api::SyncProgress,
        state: rl_core::spv::ScanState,
        t_ms: i64,
    ) -> Result<(), ShotError> {
        let handle = self.vm()?;
        let mut g = handle.lock().unwrap_or_else(|p| p.into_inner());
        g.home_mut().bar_mut().set_time_ms(Some(t_ms));
        g.home_mut().set_scan_state(Some(state));
        g.handle_flush(&rl_gui::events::UiFlush {
            peers: Some(rl_core::api::PeerSummary {
                connected: sync.peers,
                limit: 8,
                distinct_subnets: 5,
            }),
            sync: Some(sync),
            ..Default::default()
        });
        Ok(())
    }

    /// P6-X110: a fresh sync bar on the real clock.
    fn reset_bar(&self) -> Result<(), ShotError> {
        let handle = self.vm()?;
        let mut g = handle.lock().unwrap_or_else(|p| p.into_inner());
        g.home_mut().bar_mut().reset();
        g.home_mut().bar_mut().set_time_ms(None);
        Ok(())
    }

    /// One 200 ms tick by hand (the `RunningApp` test hook: the repeating timer never
    /// fires under a platform without an event loop), then the queued
    /// `invoke_from_event_loop` closures (the Core door-result apply steps, drained in
    /// place of the absent event loop), then two binding-evaluation passes so the
    /// globals the VM just wrote reach the items.
    fn tick_once(&self) {
        if let Some(app) = self.app.as_ref() {
            app.tick();
        }
        drain_events();
        slint::platform::update_timers_and_animations();
        slint::platform::update_timers_and_animations();
        LIVENESS.fetch_add(1, Ordering::Relaxed);
    }

    /// A fixed number of ticks.
    fn pump_ticks(&self, n: usize) {
        for _ in 0..n {
            self.tick_once();
        }
    }

    /// Pump until `pred` holds or `secs` elapse (tests wait for a condition, never a
    /// fixed duration; the sleep is the poll interval).
    fn pump(&self, what: &str, secs: u64, pred: impl Fn(&AppVm) -> bool) -> Result<(), ShotError> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            self.tick_once();
            let reached = {
                let handle = self.vm().map_err(|e| format!("{what}: {e}"))?;
                let g = handle.lock().unwrap_or_else(|p| p.into_inner());
                pred(&g)
            };
            if reached {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("{what}: state not reached within {secs}s").into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `pump` at a 1 ms cadence — for product states that live only a few
    /// milliseconds on the regtest mesh (P6-W6b). The 10 ms `pump` cadence
    /// cannot sample them: a steady-state rescan of a small block delta and the
    /// restore IBD each complete in ~5-20 ms (BATCH_SIZE=500 pipelined across
    /// 2-4 peers), and their `Scanning`/`Restoring` emit lands back-to-back with
    /// the following steady one, so a 10 ms drain coalesces the pair and never
    /// sees the transient (probe: the pill reads `SteadyState(tip)` on the very
    /// first sample after the mine — the whole rescan is gone).
    fn pump_fast(
        &self,
        what: &str,
        secs: u64,
        pred: impl Fn(&AppVm) -> bool,
    ) -> Result<(), ShotError> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            self.tick_once();
            let reached = {
                let handle = self.vm().map_err(|e| format!("{what}: {e}"))?;
                let g = handle.lock().unwrap_or_else(|p| p.into_inner());
                pred(&g)
            };
            if reached {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("{what}: state not reached within {secs}s").into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Draw the current app at `(width, height)` in `dark` mode (the shared draw
    /// procedure: theme, size, forced repaint, buffer).
    fn draw(
        &self,
        window: &Rc<MinimalSoftwareWindow>,
        dark: bool,
        width: u32,
        height: u32,
    ) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
        let app = self.app()?;
        app.global::<rl_gui::Theme>().set_dark(dark);
        app.global::<rl_gui::Theme>().set_scheme(scheme().index());
        rl_gui::i18n::select(language().as_str());
        window.set_size(PhysicalSize::new(width, height));
        app.window().request_redraw();
        slint::platform::update_timers_and_animations();
        slint::platform::update_timers_and_animations();
        let mut buf = vec![PremultipliedRgbaColor::default(); (width * height) as usize];
        let drew = window.draw_if_needed(|r| {
            let _ = r.render(&mut buf, width as usize);
        });
        if !drew {
            return Err("the software window did not repaint after a forced redraw".into());
        }
        Ok(buf)
    }

    /// Puts the router on the create screen: forward from the welcome (a fresh boot
    /// lands there and onboarding is one-way FORWARD), or BACK through Escape (the
    /// window-level binding the product uses) from a deeper onboarding screen.
    fn back_to_create(&mut self) -> Result<(), ShotError> {
        for _ in 0..8 {
            let app = self.app()?;
            match self.route_now()? {
                Screen::OnboardingCreate => return Ok(()),
                Screen::OnboardingWelcome => {
                    app.global::<rl_gui::OnboardingWelcome>()
                        .invoke_create_selected();
                }
                _ => app.global::<rl_gui::Router>().invoke_escape(),
            }
            self.tick_once();
        }
        Err("could not get back to the create screen".into())
    }

    /// P6-X39: swaps this world's price lookup and moves the last lookup a full
    /// refresh into the past, so the next pump on Home asks `source`.
    fn swap_price_source(&self, source: PriceSource) -> Result<(), ShotError> {
        let handle = self.vm()?;
        let mut vm = handle.lock().unwrap_or_else(|p| p.into_inner());
        vm.set_price_source(source);
        vm.backdate_price_lookup(PRICE_REFRESH);
        Ok(())
    }

    /// Switches the fiat price toggle OFF through the product's own setting on the
    /// onboarding services screen (`OnboardingServices.fiat-price-changed(false)` →
    /// the onboarding services VM). That is the instance Done persists (`begin_save`
    /// → `Core::set_settings`) — NOT the Settings screen's own services VM (which an
    /// earlier version fired and asserted, so the toggle never persisted off and every
    /// run fetched a live price: P6-W6a-F3). The read-back asserts the same
    /// onboarding instance before Done, so a wrong VM fails the shot instead of
    /// passing silently (P6-W6a-F1).
    fn set_fiat_off(&mut self) -> Result<(), ShotError> {
        let app = self.app()?;
        app.global::<rl_gui::OnboardingServices>()
            .invoke_fiat_price_changed(false);
        self.tick_once();
        let handle = self.vm()?;
        let off = handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .onboarding_services()
            .fiat_price();
        if off {
            return Err("the fiat toggle did not switch off".into());
        }
        Ok(())
    }

    /// Unlocks this world's app from its lock screen (the product's own
    /// `request_unlock`, which reads the `Lock` global's password).
    fn unlock(&mut self) -> Result<(), ShotError> {
        let app = self.app()?;
        app.global::<rl_gui::Lock>()
            .set_password(VAULT_PASSWORD.into());
        app.global::<rl_gui::Lock>().invoke_unlock_requested();
        self.pump("unlock → home", 60, |v| v.route() == Screen::Home)?;
        self.unlocked = true;
        Ok(())
    }

    /// Waits for this world's Core to reach its steady state (the product's `Home`
    /// sync status). The RT lifecycle needs it before creating the wallet and after
    /// every relaunch.
    fn wait_steady(&self, what: &str) -> Result<(), ShotError> {
        self.pump(what, 180, |v| {
            v.home()
                .sync()
                .is_some_and(|s| s.phase == SyncPhase::SteadyState)
        })
    }

    /// The Home sync pill is at its steady value right now (a plain read of the
    /// last `SyncProgress` — no pumping).
    fn steady_now(&self) -> bool {
        match self.vm() {
            Ok(handle) => handle
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .home()
                .sync()
                .is_some_and(|s| s.phase == SyncPhase::SteadyState),
            Err(_) => false,
        }
    }

    /// Mines ONE EMPTY block through the harness (`mine 1` — the verb waits for
    /// whole-mesh convergence before returning). The live pump re-emits the pill's
    /// steady state only on a new tip (its `SteadyState` emission rides the `Tip`
    /// event; a finished rescan emits none), so on a quiet chain the pill sits at
    /// "Syncing 100 %" after the last rescan until a block advances the tip
    /// (P6-W6a-F3). The caller checks [`Self::steady_now`] first, so a re-render on
    /// an already-steady world pays nothing.
    fn rt_mine_empty(&self) -> Result<(), ShotError> {
        self.harness(&["mine", "1"]).map(|_out| ())
    }

    /// The regtest world's full lifecycle: a fresh dir → steady → onboarding create
    /// through services (fiat off) → Done → a second bootstrap on the same dir (the
    /// clean startup scan of the created wallet) → lock → unlock → home → steady.
    /// With the harness's Electrum server (P6-X85) that start scan is the fast
    /// restore, and a third bootstrap follows (see Phase C below).
    /// Mirrors `tests/ui_onboarding_live.rs` core#1/core#2. Idempotent: an
    /// already-unlocked running world is left as-is (made sure it is on Home).
    fn stage_rt_unlocked_home(&mut self) -> Result<(), ShotError> {
        if self.unlocked && self.app.is_some() {
            if self.route_now()? != Screen::Home {
                let app = self.app()?;
                app.global::<rl_gui::Nav>().invoke_item_selected(5); // Home
                self.pump("home", 10, |v| v.route() == Screen::Home)?;
            }
            return Ok(());
        }
        if self.created {
            // Reboot path (a data scene stopped this world earlier): boot on the
            // existing wallet dir → lock → unlock → steady.
            self.stop();
            self.boot()?;
            self.pump("boot to lock", 30, |v| v.route() == Screen::Lock)?;
            self.unlock()?;
            return self.wait_steady("regtest steady after unlock");
        }
        // Phase A — a fresh dir. The Core's one-shot start scan reads
        // `wallet.watch()` once at boot, so the wallet must be created AFTER the
        // scan reaches its steady state (a wallet born mid-scan would have its
        // funded coins dropped while the scanned height persisted).
        self.boot()?;
        self.wait_steady("regtest steady before create")?;
        self.stage_home()?;
        // Phase B — the second bootstrap on the same dir (core#2).
        self.stop();
        self.boot()?;
        self.pump("boot to lock", 30, |v| v.route() == Screen::Lock)?;
        self.unlock()?;
        self.wait_steady("regtest steady after unlock")?;
        if !self.electrum.is_empty() {
            // P6-X85: with Electrum on, the Phase B start scan of the new wallet
            // is the Electrum fast restore. After a fast restore the product
            // never hands the wallet's watch set to the live side (rl-core
            // `spv.rs` sets only its own watch; the side's `last_watch` is set
            // by `scan_batch`/`extend_watch` alone), so the startup mempool
            // phase and every steady round of that process skip the wallet and
            // a later payment never shows. Phase C — one more bootstrap on the
            // same dir: the scanned height is now stored, so the start scan is
            // the P2P one and the live side watches the wallet. Drop this once
            // the product hands the watch over after a fast restore.
            self.stop();
            self.boot()?;
            self.pump("boot to lock", 30, |v| v.route() == Screen::Lock)?;
            self.unlock()?;
            self.wait_steady("regtest steady after the fast-restore reboot")?;
        }
        Ok(())
    }

    /// Runs a regtest harness verb (`cargo xtask regtest <args>` from the workspace
    /// root) and returns its stdout. The harness is the same entry point the live
    /// suites use (fund / mine-tx / settle / create-asset / mint-asset / send-asset /
    /// rpc).
    fn harness(&self, args: &[&str]) -> Result<String, ShotError> {
        let root = workspace_root()?;
        let mut argv: Vec<&str> = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
        argv.extend_from_slice(args);
        let label = args.first().copied().unwrap_or("");
        let out = std::process::Command::new("cargo")
            .current_dir(&root)
            .args(&argv)
            .output()
            .map_err(|e| format!("regtest {label}: spawn cargo: {e}"))?;
        if !out.status.success() {
            // rl_env.py prints its diagnostics (the `ERROR:` line included) to
            // STDOUT, so a failed harness call must carry the stdout tail too —
            // stderr alone is just xtask's `exited with code` wrapper (P6-FSHOTS).
            let stdout_lines = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr_lines = String::from_utf8_lossy(&out.stderr).into_owned();
            let out_tail: Vec<&str> = stdout_lines.lines().rev().take(12).collect();
            let err_tail: Vec<&str> = stderr_lines.lines().take(8).collect();
            let mut shown: Vec<&str> = Vec::new();
            for line in err_tail.iter().chain(out_tail.iter().rev()) {
                if !line.trim().is_empty() && !shown.contains(line) {
                    shown.push(line);
                }
                if shown.len() >= 12 {
                    break;
                }
            }
            return Err(format!(
                "regtest {label} failed (exit {:?}):\n{}",
                out.status.code(),
                shown.join("\n")
            )
            .into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// This world's receive address, read through the product's own receive screen
    /// (Home → receive → the address text).
    fn rt_receive_address(&mut self) -> Result<String, ShotError> {
        let app = self.app()?;
        app.global::<rl_gui::Home>().invoke_receive_requested();
        let r = app.global::<rl_gui::Receive>();
        self.pump("receive address", 60, |_| !r.get_address_text().is_empty())?;
        let addr = r.get_address_text().to_string();
        self.self_address = addr.clone();
        Ok(addr)
    }

    /// A live faucet address from the harness (the send-recipient target).
    fn rt_faucet_address(&self) -> Result<String, ShotError> {
        let out = self.harness(&["rpc", "0", "getnewaddress"])?;
        let t = out.trim();
        let inner = t
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(t)
            .trim()
            .to_string();
        if inner.is_empty() {
            return Err(format!("no address in: {out}").into());
        }
        Ok(inner)
    }

    /// Funds this world's receive address with `rtm` RTM through the harness (fund →
    /// mine-tx → settle) and waits for the confirmed balance to show it in the
    /// product.
    fn rt_fund(&mut self, rtm: f64) -> Result<(), ShotError> {
        let addr = self.self_address.clone();
        if addr.is_empty() {
            return Err("no receive address yet (rt_receive_address first)"
                .to_string()
                .into());
        }
        let need = (rtm * rl_core::amount::COIN as f64) as u64;
        // Idempotent: a re-render of the same scene (theme/size) must not fund again.
        {
            let handle = self.vm()?;
            let g = handle.lock().unwrap_or_else(|p| p.into_inner());
            if g.home().balances().confirmed_sats >= need {
                return Ok(());
            }
        }
        let amt = format!("{rtm}");
        let out = self.harness(&["fund", &addr, &amt])?;
        let txid = parse_hex_after(&out, "txid=")?;
        self.rt_mine_settle(&txid)?;
        self.pump("funded balance", 180, move |v| {
            v.home().balances().confirmed_sats >= need
        })
    }

    /// The funded balance this world's scenes expect (RTM) — home's fixture
    /// amount (`home::render`); see [`Self::rt_ensure_world_funded`].
    const FUNDED_RTM: f64 = 5.0;

    /// Takes the receive address (idempotent — its text is already there once
    /// a prior scene visited Receive) and ensures the funded balance:
    /// `rt_fund` no-ops when the confirmed balance already shows the fixture,
    /// otherwise it funds through the harness and waits for the product to
    /// show it (a state wait — never a sleep).
    fn rt_ensure_world_funded(&mut self) -> Result<(), ShotError> {
        let _addr = self.rt_receive_address()?;
        self.rt_fund(Self::FUNDED_RTM)
    }

    /// Mines a broadcasted tx (`mine-tx`) and lets the chain settle (`settle`) —
    /// the product then sees it confirmed on its next sync tick.
    fn rt_mine_settle(&self, txid: &str) -> Result<(), ShotError> {
        self.harness(&["mine-tx", txid])?;
        self.harness(&["settle"]).map(|_out| ())
    }

    /// A real plain send through the product's send form (address + amount +
    /// label → Next → the draft sheet opens). Leaves the sheet open. A no-op when
    /// an OPEN draft sheet is already on screen without a txid (a re-render of the
    /// same scene mid-flow). A COMPLETED sheet (a confirmed txid — the product
    /// keeps it open as the receipt; `can_confirm` needs `txid.is_none()`, so it
    /// can never re-enable there) is closed first through the product's own
    /// `cancel-pressed` path (the draft is dropped and the route returns to the
    /// Send form), which is what lets a later scene start a fresh send (P6-FSHOTS:
    /// `activity-long`'s second send used to no-op against the `activity`
    /// scene's completed sheet). `preset` as in [`Self::rt_fill_form`].
    fn rt_plain_send(
        &mut self,
        to: &str,
        rtm: f64,
        label: &str,
        preset: u32,
    ) -> Result<(), ShotError> {
        let app = self.app()?;
        let s = app.global::<rl_gui::SendReview>();
        if s.get_sheet_open() {
            if s.get_txid().is_empty() {
                return Ok(());
            }
            // The slint global wrapper is not Clone: re-fetch it for the probe
            // (each `global` call returns a fresh handle to the same state).
            let probe = app.global::<rl_gui::SendReview>();
            s.invoke_cancel_pressed();
            self.pump("stale sheet closed", 30, |_| !probe.get_sheet_open())?;
        }
        self.rt_fill_form(to, rtm, label, preset)?;
        let app = self.app()?;
        let f = app.global::<rl_gui::SendForm>();
        // P6-X55: the toast still on screen from an earlier scene (e.g. the
        // last "Sent …" of `activity-long`) is not this draft's result.
        let toast_before = app.get_toast_message().to_string();
        f.invoke_next_pressed();
        let s = app.global::<rl_gui::SendReview>();
        // A failed draft surfaces as a toast (the sheet never opens): sample the
        // toast line while waiting so the timeout carries the Core error text.
        // P6-X90: the draft round-trip includes P6-X77's first-scan gate — on a
        // slow machine the wallet's first scan (and this draft's read behind it)
        // can outlast 90 s; the state wait stands, the guard widens to 180 s.
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut last_toast = String::new();
        loop {
            self.tick_once();
            if s.get_sheet_open() {
                return Ok(());
            }
            let t = app.get_toast_message().to_string();
            if !t.is_empty() && t != toast_before {
                last_toast = t;
            }
            if Instant::now() > deadline {
                // P6-X55: a Next the form refused fires no draft and no toast;
                // its reason is the form's own error line.
                return Err(format!(
                    "draft sheet open: state not reached within 180s (new toast: {last_toast:?}; toast before Next: {toast_before:?}; form next-enabled={}, custom-error={:?})",
                    f.get_next_enabled(),
                    f.get_custom_error().as_str()
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Fills the send form (clearing first — the VM keeps values across screen
    /// visits) and waits for Next to enable. Each field is filled BOTH ways
    /// (P6-W6b, P6-W6a-R2 note 2): the global's value property (the field's
    /// `value <=> SendForm.*-value` binding — the same path the field's
    /// `accessible-action-set-value` action takes, so the field SHOWS the text;
    /// callbacks alone left the VM filled while the fields drew their
    /// placeholders) and the product's edit callback (the VM's own validation).
    /// `preset` picks the fee-preset chip by the form's own row index
    /// (`SendForm.preset-index`, P6-V06): 0 Minimum (the default) · 1 Priority;
    /// a non-default choice reaches the draft's miner-fee line. 2 (Custom) needs
    /// a typed rate this helper does not fill: Next would only show the rate
    /// error. The chip is set on every fill (P6-X55), so a scene never inherits
    /// the chip an earlier scene left.
    fn rt_fill_form(
        &mut self,
        to: &str,
        rtm: f64,
        label: &str,
        preset: u32,
    ) -> Result<(), ShotError> {
        let app = self.app()?;
        if self.route_now()? != Screen::Send {
            app.global::<rl_gui::Home>().invoke_send_requested();
            self.pump("send route", 10, |v| v.route() == Screen::Send)?;
        }
        let f = app.global::<rl_gui::SendForm>();
        f.set_address_value(String::new().into());
        f.set_amount_value(String::new().into());
        f.set_label_value(String::new().into());
        f.invoke_address_edited("".into());
        f.invoke_amount_edited("".into());
        f.invoke_label_edited("".into());
        let amt = format!("{rtm}");
        f.set_address_value(to.into());
        f.set_amount_value(amt.clone().into());
        f.set_label_value(label.into());
        f.invoke_address_edited(to.into());
        f.invoke_amount_edited(amt.into());
        f.invoke_label_edited(label.into());
        f.invoke_preset_changed(preset as i32);
        // P6-X90: a state wait on `next_enabled`, not a sleep — the bound is
        // only the guard against a genuinely stuck VM. The shot world's fresh
        // wallet runs its first scan (P6-X77's fail-closed send gate) while
        // these fills happen, and the flush that pushes the form's state can
        // trail them on a slow machine; 60 s was too tight (the P6-X76b-d1
        // builder's run SCENE-FAILed here) — 180 s stands.
        self.pump("send form ready", 180, |_| f.get_next_enabled())
    }

    /// P6-V05: turns the form's Send all switch on or off through the
    /// product's own callback (the switch's two-way value + `max-toggled`,
    /// which fires the Send-all preview draft — nothing is broadcast). On,
    /// it waits for the preview to land (the read-only box shows the
    /// after-fee amount).
    fn rt_send_all(&mut self, on: bool) -> Result<(), ShotError> {
        let app = self.app()?;
        let f = app.global::<rl_gui::SendForm>();
        f.set_max(on);
        f.invoke_max_toggled(on);
        if on {
            self.pump("send-all preview", 60, |_| !f.get_amount_value().is_empty())
        } else {
            self.pump_ticks(5);
            Ok(())
        }
    }

    /// Closes an open send sheet through the product's cancel button.
    fn rt_sheet_cancel(&mut self) -> Result<(), ShotError> {
        let app = self.app()?;
        let s = app.global::<rl_gui::SendReview>();
        if !s.get_sheet_open() {
            return Ok(());
        }
        s.invoke_cancel_pressed();
        self.pump("sheet closed", 30, |_| !s.get_sheet_open())
    }

    /// Confirms an open plain-send sheet (vault password → confirm) and waits for the
    /// broadcasted txid; returns it (display form — the same format the harness RPCs
    /// take).
    fn rt_sheet_confirm(&mut self) -> Result<String, ShotError> {
        let app = self.app()?;
        let s = app.global::<rl_gui::SendReview>();
        self.pump("confirm ready", 60, |_| s.get_confirm_enabled())?;
        s.set_password(VAULT_PASSWORD.into());
        s.invoke_confirm_pressed();
        // While waiting for the txid, sample the sheet's own confirm-error line
        // and the toast and log each change with an elapsed timestamp; the
        // timeout error carries the last seen state, so a rejected send (e.g.
        // the node's "tx-txlock-conflict") shows up in the shot log instead of
        // a blank 90 s (P6-FSHOTS-F2).
        let started = Instant::now();
        let mut last_err = String::new();
        let mut last_toast = String::new();
        let deadline = started + Duration::from_secs(90);
        loop {
            self.tick_once();
            let t = s.get_txid();
            if !t.is_empty() {
                println!(
                    "ui-shots: confirm txid reached after {} s",
                    started.elapsed().as_secs()
                );
                return Ok(t.to_string());
            }
            let e = s.get_confirm_error().to_string();
            if e != last_err {
                last_err = e.clone();
                println!(
                    "ui-shots: confirm sheet error at +{} s: {last_err}",
                    started.elapsed().as_secs()
                );
            }
            let to = app.get_toast_message().to_string();
            if to != last_toast && !to.is_empty() {
                last_toast = to.clone();
                println!(
                    "ui-shots: confirm toast at +{} s: {last_toast}",
                    started.elapsed().as_secs()
                );
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "broadcast txid: state not reached within 90s (sheet confirm-error: {last_err}, last toast: {last_toast})"
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Converts the open plain draft into a future draft (`blocks` lock) and waits
    /// for the future fields to be ready (the sheet stays open).
    fn rt_future_build(&mut self, blocks: u64) -> Result<(), ShotError> {
        let app = self.app()?;
        let s = app.global::<rl_gui::SendReview>();
        if s.get_has_future() {
            return Ok(());
        }
        s.invoke_future_toggled(true);
        self.pump("future fields open", 30, |_| s.get_future_open())?;
        // Both ways, like `rt_fill_form` (P6-X55): the field's two-way value AND
        // the edit callback. Since P6-V01 the VM no longer echoes a typed text
        // back into the global, and Build pulls the field texts from the global
        // (the belt in `on_build_future_pressed`): a callback alone left the
        // blocks box empty there, so Build found the terms not ready and did
        // nothing (no draft, no error line, no toast).
        s.set_blocks_text(blocks.to_string().into());
        s.invoke_blocks_edited(blocks.to_string().into());
        self.pump("future ready", 30, |_| s.get_future_ready())?;
        s.invoke_build_future_pressed();
        // P6-X55: a refused rebuild shows only on the sheet's error line (or a
        // toast): carry both in the timeout so the shot log says why.
        let probe = app.global::<rl_gui::SendReview>();
        self.pump("future draft built", 60, |_| s.get_has_future())
            .map_err(|e| -> ShotError {
                format!(
                    "{e} (future-error: {:?}, toast: {:?})",
                    probe.get_future_error().as_str(),
                    app.get_toast_message().as_str()
                )
                .into()
            })?;
        Ok(())
    }

    /// Issues a plain asset through the harness (create + mint + send to our receive
    /// address) and waits for the Assets screen to show the row. The asset resolves
    /// as Verified from its on-chain NewAsset payload, so the product allows sending
    /// it.
    fn rt_assets(&mut self) -> Result<(), ShotError> {
        // This run's SHOTS asset (the per-run suffix keeps a reused env from
        // colliding with an earlier run's fixed-name asset). Idempotent per
        // scene re-render: skip the issuance when the row is already present.
        let name = self.asset_name("SHOTS");
        if self.asset_row_present(&name) {
            return self.rail(Screen::Assets);
        }
        self.rt_asset_issue(&name, "10")
    }

    /// The harness issuance steps shared by the plain and NFT asset scenes:
    /// create (with `--nft` when `nft`), mint, send `amount` to our receive
    /// address — RESUMABLE across this run's scene re-renders (see
    /// `issued_assets`): each completed step is recorded by name, so a later
    /// render of the same scene skips what the earlier one finished instead of
    /// re-running it (re-creating collides on the asset name and re-minting an
    /// NFT is refused by the node). Returns the asset id (the create txid).
    fn rt_asset_steps(&mut self, name: &str, amount: &str, nft: bool) -> Result<String, ShotError> {
        let addr = self.self_address.clone();
        if addr.is_empty() {
            return Err("no receive address yet (rt_receive_address first)"
                .to_string()
                .into());
        }
        let mut step = self.issued_entry(name).map(|e| e.0).unwrap_or(0);
        let mut id = self
            .issued_entry(name)
            .map(|e| e.1.to_string())
            .unwrap_or_default();
        if step < 1 {
            let mut args: Vec<&str> = vec!["create-asset", name];
            if nft {
                args.push("--nft");
            }
            let out = self.harness(&args)?;
            id = parse_hex_after(&out, "txid=")?;
            step = 1;
            self.set_issued(name, step, &id);
        }
        if step < 2 {
            self.harness(&["mint-asset", &id])?;
            step = 2;
            self.set_issued(name, step, &id);
        }
        if step < 3 {
            if !self.electrum.is_empty() {
                self.rt_wait_synced_to_node_tip("synced past the asset's block")?;
            }
            self.harness(&["send-asset", &id, amount, &addr])?;
            step = 3;
            self.set_issued(name, step, &id);
        }
        Ok(id)
    }

    /// P6-X85: waits until the product's synced height (the Home pill's
    /// `SyncProgress`, emitted after each header pass) reaches node0's tip. With
    /// Electrum on, the asset scenes call it before the asset reaches the wallet:
    /// the product resolves a newly held asset the moment it appears, and its
    /// Verified rung proves the NewAsset tx against a HELD header — a resolve
    /// that runs while the header pass still trails the create block fails, and
    /// the product retries an asset only every `ASSET_RESOLVE_RETRY_SECS` (10
    /// minutes), far past the scene's wait.
    fn rt_wait_synced_to_node_tip(&self, what: &str) -> Result<(), ShotError> {
        let out = self.harness(&["rpc", "0", "getblockcount"])?;
        let tip: u32 = out
            .trim()
            .parse()
            .map_err(|e| format!("{what}: node0 getblockcount {:?}: {e}", out.trim()))?;
        self.pump(what, asset_row_wait_secs(), move |v| {
            v.home().sync().is_some_and(|s| s.height >= tip)
        })
    }

    /// The harness asset sequence behind [`Self::rt_assets`]: create a plain asset
    /// with `name`, mint `amount` of it, send that amount to the world's receive
    /// address, then wait for the Assets screen to show the row. Reusable by
    /// `assets-long` (a SECOND issuance with a long uppercase root-asset name — the
    /// row's clipping check; the row's symbol is the name verbatim, the display
    /// shows `name/NAME`).
    fn rt_asset_issue(&mut self, name: &str, amount: &str) -> Result<(), ShotError> {
        let id = self.rt_asset_steps(name, amount, false)?;
        self.rail(Screen::Assets)?;
        // Wait for THIS issuance's row by name (or asset id when the metadata
        // has not resolved to one yet) — not a row-count delta, which a reused
        // env's earlier-run rows would satisfy without our asset. The harness
        // side already waited for maturity (the create tx mined AND in the
        // node's metadata index); here the wallet's scan must catch up. The
        // slint global wrapper is not Clone, so each handle is re-fetched from
        // the app (same underlying state).
        let app = self.app()?;
        let probe = app.global::<rl_gui::Assets>();
        let diag = app.global::<rl_gui::Assets>();
        let target_id = id.clone();
        let target_name = name.to_string();
        // P6-X85: with the harness's Electrum server the row must carry the
        // real, verified name (the ladder's Verified rung), not the asset id.
        let verified_only = !self.electrum.is_empty();
        let res = self.pump("asset row", asset_row_wait_secs(), move |_| {
            (0..probe.get_rows().row_count()).any(|i| {
                probe.get_rows().row_data(i).is_some_and(|r| {
                    if verified_only {
                        r.name == target_name && !r.unverified
                    } else {
                        r.asset_id == target_id || r.name == target_name
                    }
                })
            })
        });
        if let Err(e) = res {
            // The timeout message carries the rows the screen actually held —
            // a missing row with the wallet still scanning says something very
            // different from a row in the wrong status.
            let rows: Vec<String> = (0..diag.get_rows().row_count())
                .filter_map(|i| diag.get_rows().row_data(i))
                .map(|r| {
                    format!(
                        "{}/{}/amt={}/verified={}",
                        r.name, r.asset_id, r.amount, !r.unverified
                    )
                })
                .collect();
            return Err(format!("{e} (rows now: [{}])", rows.join(" | ")).into());
        }
        Ok(())
    }

    /// Selects the plain asset row (the detail form opens) and waits for it. A
    /// no-op only when the detail is ON SCREEN (route AND state): an unrelated
    /// send's confirm resets the router to Home (P5-FX-010 `send_confirmed`),
    /// which leaves `has-asset` stale while the screen behind it is gone — a
    /// select that trusted the flag alone re-renders the Home screen instead
    /// (this run's asset-detail variants 2–4).
    fn rt_asset_select(&mut self) -> Result<(), ShotError> {
        let on_detail = matches!(self.route_now()?, Screen::AssetDetail);
        if on_detail && self.app()?.global::<rl_gui::AssetDetail>().get_has_asset() {
            return Ok(());
        }
        // Re-railing (the route moved off the detail): the click works from
        // any route — it navigates, it does not navigate RELATIVE to one.
        let app = self.app()?;
        let a = app.global::<rl_gui::Assets>();
        // Prefer THIS run's SHOTS row: a reused env can hold earlier runs'
        // assets, which may sort above ours — clicking row 0 unconditionally
        // would open the wrong asset's detail. Fall back to row 0 only when
        // ours is absent (a plain env where it is row 0).
        let rows = a.get_rows();
        let want = self.asset_name("SHOTS");
        let idx = (0..rows.row_count()).find(|i| {
            rows.row_data(*i)
                .is_some_and(|r| r.name == want || r.asset_id == want)
        });
        let row = match idx {
            Some(i) => rows.row_data(i),
            None => rows.row_data(0),
        };
        let row = row.ok_or("no asset row after issuance")?;
        let id = row.asset_id.clone();
        a.invoke_row_clicked(id);
        // Wait for the ROUTE, not just the state: on a re-rail `has-asset` is
        // already stale-true, so the flag alone would pass before the
        // navigation lands.
        self.pump("asset detail", 60, move |g| {
            matches!(g.route(), Screen::AssetDetail)
                && app.global::<rl_gui::AssetDetail>().get_has_asset()
        })
    }

    /// Drives the product to the fungible-asset review sheet: the plain asset
    /// selected (row click), its send form filled through the detail screen's own
    /// callbacks (faucet + amount), and the send fired (the asset sheet opens).
    /// A no-op only when the sheet is ON SCREEN (route AND globals). P6-X85-F1:
    /// on every render after the first, `use_regtest` has sent the world Home
    /// with the draft still held, so `sheet-open` is stale-true behind another
    /// route; the draft is closed through the product's own cancel and the
    /// sheet re-driven (as send_review.rs does). Trusting the global drew the
    /// asset detail on variants 2–4.
    ///
    /// P6-X85: with the harness's regtest Electrum server (the runner's
    /// default) the metadata verifies — the Electrum rung is the ladder's only
    /// `Verified` writer — so the Send button's verified-only gate
    /// (`send-enabled`) opens: the scene waits for it and fails if it never
    /// opens, then fires the send and the real sheet opens.
    ///
    /// PLAN §6.8 degradation (the owner, 11-21, option B), kept for a world
    /// without Electrum: there the gate can never open, so when the product
    /// shows the selected asset with sending disabled, the scene does NOT stall
    /// the 60 s ready pump: it leaves the asset detail on screen with the form
    /// filled, prints the reason and renders that (the way
    /// `rt_asset_unique_sheet` degrades).
    fn rt_asset_sheet(&mut self) -> Result<(), ShotError> {
        if self.rt_asset_sheet_shown(false)? {
            return Ok(());
        }
        // A held draft off screen (this scene's last render, or the previous
        // scene's sheet): close it first, so the global cannot stay stale-true.
        self.rt_sheet_cancel()?;
        let selected = {
            let app = self.app()?;
            // The detail must be ON SCREEN, not merely remembered: an
            // unrelated send's confirm resets the router to Home (P5-FX-010),
            // which would fill the form into a screen that is not rendered.
            matches!(self.route_now()?, Screen::AssetDetail)
                && app.global::<rl_gui::AssetDetail>().get_has_asset()
        };
        if !selected {
            self.rt_asset_select()?;
        }
        let faucet = self.rt_faucet_address()?;
        {
            let app = self.app()?;
            let d = app.global::<rl_gui::AssetDetail>();
            // A keystroke sets the field's value AND fires its callback — do
            // both (the VM owns all validation; the value is what the field
            // shows on the degraded render).
            d.set_address_value(faucet.clone().into());
            d.set_amount_value("2".into());
            d.invoke_address_edited(faucet.into());
            d.invoke_amount_edited("2".into());
        }
        // Let the fill sync to the globals (a few ticks), then read the
        // product's own gate: `has-asset` with `send-enabled` false is the
        // unverified state the detail screen shows ("Metadata unverified —
        // sending disabled").
        self.pump_ticks(5);
        if !self.electrum.is_empty() {
            // P6-X85: Electrum is on — the asset must verify; a gate that never
            // opens is a scene failure, not the degraded render.
            self.pump("asset metadata verified", asset_row_wait_secs(), |_| {
                self.app()
                    .is_ok_and(|app| app.global::<rl_gui::AssetDetail>().get_send_enabled())
            })?;
        }
        let unverified = {
            let app = self.app()?;
            let d = app.global::<rl_gui::AssetDetail>();
            d.get_has_asset() && !d.get_send_enabled()
        };
        if unverified {
            println!(
                "asset-review-sheet: rendered the asset detail instead \
                 (metadata unverified, sending disabled)"
            );
            return Ok(());
        }
        self.pump("asset send ready", 60, |_| {
            self.app()
                .is_ok_and(|app| app.global::<rl_gui::AssetDetail>().get_send_ready())
        })?;
        self.app()?
            .global::<rl_gui::AssetDetail>()
            .invoke_send_requested();
        self.pump("asset sheet open", 60, |g| {
            self.app().is_ok_and(|app| {
                let s = app.global::<rl_gui::SendReview>();
                asset_sheet_on_screen(g.route(), s.get_sheet_open(), s.get_is_asset())
            })
        })
    }

    /// Drives the product to the unique (NFT) review sheet: the NFT issued through
    /// the harness, selected, its unique id filled, and the send fired. Returns
    /// `true` when the unique sheet is open (render it) and `false` when the
    /// product/harness could not reach that state (the Assets list is left on
    /// screen instead, with the reason printed). A no-op only when the unique
    /// sheet is ON SCREEN (P6-X85-F1, see [`World::rt_asset_sheet`]): a draft
    /// held behind Home after `use_regtest` is cancelled and re-driven.
    fn rt_asset_unique_sheet(&mut self) -> Result<bool, ShotError> {
        if self.rt_asset_sheet_shown(true)? {
            return Ok(true);
        }
        self.rt_sheet_cancel()?;
        let uid = self.rt_asset_nft()?;
        match uid {
            Some(_) => {
                self.app()?
                    .global::<rl_gui::AssetDetail>()
                    .invoke_send_requested();
                self.pump("unique sheet open", 60, |g| {
                    self.app().is_ok_and(|app| {
                        let s = app.global::<rl_gui::SendReview>();
                        asset_sheet_on_screen(g.route(), s.get_sheet_open(), s.get_is_asset())
                    })
                })?;
                Ok(true)
            }
            None => {
                self.rail(Screen::Assets)?;
                Ok(false)
            }
        }
    }

    /// True when the asset review sheet is on screen now: route AND globals
    /// (see [`asset_sheet_on_screen`]); `unique` also asks for the NFT variant.
    fn rt_asset_sheet_shown(&self, unique: bool) -> Result<bool, ShotError> {
        let route = self.route_now()?;
        let app = self.app()?;
        let s = app.global::<rl_gui::SendReview>();
        let on = asset_sheet_on_screen(route, s.get_sheet_open(), s.get_is_asset());
        Ok(on && (!unique || app.global::<rl_gui::AssetDetail>().get_is_unique()))
    }

    /// P6-X85-F1: the asset scenes' last check before the draw. With the
    /// harness's Electrum server on, both sheets are reachable, so a draw that
    /// would show another route fails the scene with that route printed
    /// (variants 2–4 used to draw Home or the asset detail silently). A late
    /// queued result can still move the route during the settle ticks, so the
    /// sheet is re-driven once first (as send_review.rs rechecks). Without
    /// Electrum the degraded draws (the detail with the form filled, the
    /// Assets list) are the expected ones: nothing to check.
    fn rt_asset_sheet_recheck(&mut self, unique: bool) -> Result<(), ShotError> {
        if self.electrum.is_empty() || self.rt_asset_sheet_shown(unique)? {
            return Ok(());
        }
        let scene = if unique {
            "asset-review-sheet-unique"
        } else {
            "asset-review-sheet"
        };
        println!(
            "{scene}: recheck route={:?}: the sheet is not on screen, re-driving once",
            self.route_now()?
        );
        if unique {
            self.rt_asset_unique_sheet()?;
        } else {
            self.rt_asset_sheet()?;
        }
        self.pump_ticks(10);
        if self.rt_asset_sheet_shown(unique)? {
            return Ok(());
        }
        Err(format!(
            "{scene}: Electrum is on but the review sheet is not on screen before the draw \
             (route={:?})",
            self.route_now()?
        )
        .into())
    }

    /// Issues an NFT through the harness and selects it; when the product can hold
    /// and select the unique unit, fills the detail's unique-id field and waits for
    /// send-ready (returns the filled id). When it can't, returns `Ok(None)` with a
    /// reason on stdout (the card allows the empty asset state with an explanation).
    fn rt_asset_nft(&mut self) -> Result<Option<String>, ShotError> {
        let nft_name = self.asset_name("SHOTNFT");
        let id = match self.rt_asset_steps(&nft_name, "1", true) {
            Ok(id) => id,
            // Only a SEND the harness cannot make leaves the empty asset state
            // (the scene still renders the list); create/mint failures stay
            // hard errors. The resumable steps mean a re-render after such a
            // failure retries the send without re-creating or re-minting.
            Err(e) if e.to_string().contains("send-asset") => {
                println!(
                    "asset-review-sheet-unique: the harness cannot send the NFT unit ({e}); \
                     the scene keeps the empty asset state"
                );
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        // Rail to Assets before waiting for the row (mirrors rt_asset_issue):
        // the booking flush only refetches the asset rows while an Assets
        // screen is shown (P6-FSHOTS-F1a) — from the scene's entry route the
        // NFT row would never appear and this pump would stall a full
        // ASSET_ROW_WAIT_SECS before degrading.
        self.rail(Screen::Assets)?;
        let app = self.app()?;
        let a = app.global::<rl_gui::Assets>();
        // Wait for THIS issuance's row by name (a reused env's earlier-run rows
        // make a count threshold meaningless), then select it by identity. The
        // slint global wrapper is not Clone — re-fetch it for the probe.
        let probe = app.global::<rl_gui::Assets>();
        let target_id = id.clone();
        let target_name = nft_name.clone();
        if self
            .pump("nft row", asset_row_wait_secs(), move |_| {
                (0..probe.get_rows().row_count()).any(|i| {
                    probe
                        .get_rows()
                        .row_data(i)
                        .is_some_and(|r| r.asset_id == target_id || r.name == target_name)
                })
            })
            .is_err()
        {
            println!(
                "asset-review-sheet-unique: the NFT row never appeared; the scene keeps \
                 the empty asset state"
            );
            return Ok(None);
        }
        let row = (0..a.get_rows().row_count())
            .filter_map(|i| a.get_rows().row_data(i))
            .find(|r| r.asset_id == id)
            .ok_or_else(|| Box::<dyn std::error::Error>::from("no asset row for the NFT"))?;
        let nid = row.asset_id.clone();
        a.invoke_row_clicked(nid);
        let d = app.global::<rl_gui::AssetDetail>();
        if self
            .pump("nft detail unique", 60, |_| {
                d.get_has_asset() && d.get_is_unique()
            })
            .is_err()
        {
            println!(
                "asset-review-sheet-unique: the product did not resolve the NFT as unique; \
                 the scene keeps the sheet closed"
            );
            return Ok(None);
        }
        let ranges = d.get_ranges().to_string();
        let uid = ranges
            .trim()
            .strip_prefix('#')
            .and_then(|s| s.split(['–', '-', ' ']).next())
            .unwrap_or("")
            .to_string();
        if uid.is_empty() {
            println!(
                "asset-review-sheet-unique: could not parse the held unique id from \
                 ranges={ranges:?}; the scene keeps the sheet closed"
            );
            return Ok(None);
        }
        d.invoke_unique_edited(uid.clone().into());
        self.pump("nft send ready", 60, |_| d.get_send_ready())?;
        Ok(Some(uid))
    }

    /// Adds up to `n` address-book entries through the product's own add-contact flow (one
    /// is a long 64-char contact name — the product's name limit — to exercise
    /// clipping). P6-W6b-F1: adds ONLY the contacts whose label is missing. The
    /// activity scene's send auto-saves its "shots" recipient to the book mid-run, so
    /// the old count guards (the early `row_count >= n` return, the per-entry
    /// `row_count >= i+1` pump) let that foreign row stand in for a contact still in
    /// flight — one variant drew 3 rows while the others drew 4. Label waits are immune:
    /// a foreign row can never satisfy "watcher-a saved".
    fn rt_contacts(&mut self, n: usize, faucet: &str) -> Result<(), ShotError> {
        let app = self.app()?;
        let b = app.global::<rl_gui::AddressBook>();
        let long_name = long_contact_name();
        assert_eq!(
            long_name.len(),
            64,
            "the long contact name is exactly 64 chars — the product's name limit"
        );
        let entries: [(&str, &str); 3] = [
            ("shots-faucet", faucet),
            ("watcher-a", "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe"),
            (&long_name, "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns"),
        ];
        for &(name, addr) in entries.iter().take(n) {
            if book_has_label(&b, name) {
                continue; // already in the book (an earlier render of this scene)
            }
            b.invoke_add_requested();
            self.pump("entry form open", 30, |_| b.get_form_open())?;
            b.set_form_name(name.to_string().into());
            b.set_form_address(addr.to_string().into());
            b.invoke_name_edited(name.to_string().into());
            b.invoke_address_edited(addr.to_string().into());
            b.invoke_save_clicked();
            self.pump(&format!("entry {name} saved"), 60, |_| {
                book_has_label(&b, name)
            })?;
        }
        Ok(())
    }

    /// Opens a tx detail through the product's own row click: Activity → first row →
    /// its txid → the detail screen (waits for the detail to load). A no-op when the
    /// detail is already open.
    fn rt_open_tx_detail(&mut self) -> Result<(), ShotError> {
        let app = self.app()?;
        if self.route_now()? == Screen::TxDetail {
            return self.pump("tx detail loaded", 180, |_| {
                app.global::<rl_gui::TxDetail>().get_found()
            });
        }
        self.rail(Screen::Activity)?;
        let a = app.global::<rl_gui::Activity>();
        // P6-X90: state wait on the first page landing — the read behind it is
        // a Core door call that on a slow machine (the P6-X76b-d1 builder's
        // run SCENE-FAILed here) can outlast 120 s. The wait stays a state
        // wait; only the guard widens (300 s).
        self.pump("activity row", 300, |_| a.get_rows().row_count() >= 1)?;
        let row = a.get_rows().row_data(0).ok_or_else(|| {
            Box::<dyn std::error::Error>::from("no activity row 0 for the detail")
        })?;
        let txid = row.txid.as_str().to_string();
        a.invoke_row_clicked(txid.into());
        let d = app.global::<rl_gui::TxDetail>();
        self.pump("tx detail loaded", 180, |_| d.get_found())
    }

    /// A never-opened wallet: one bootstrap (first route: the welcome screen).
    /// Forward-idempotent: onboarding is one-way (welcome → create → restore →
    /// import → services), so a re-entry after the flow already moved past the
    /// welcome counts as satisfied — the welcome scene itself runs before any
    /// forward move, when the route is genuinely the welcome screen.
    fn stage_welcome(&mut self) -> Result<(), ShotError> {
        self.boot()?;
        match self.route_now()? {
            Screen::OnboardingWelcome
            | Screen::OnboardingCreate
            | Screen::OnboardingRestore
            | Screen::OnboardingImport
            | Screen::OnboardingServices => Ok(()),
            _ => self.pump("boot to welcome", 20, |v| {
                v.route() == Screen::OnboardingWelcome
            }),
        }
    }

    /// The create screen (the welcome's "Create" choice).
    fn stage_create(&mut self) -> Result<(), ShotError> {
        self.stage_welcome()?;
        if self.route_now()? != Screen::OnboardingCreate {
            let app = self.app()?;
            app.global::<rl_gui::OnboardingWelcome>()
                .invoke_create_selected();
        }
        self.pump("create screen", 10, |v| {
            v.route() == Screen::OnboardingCreate
        })
    }

    /// The restore screen (the welcome's "Restore" choice, reached through create —
    /// onboarding is one-way forward).
    fn stage_restore(&mut self) -> Result<(), ShotError> {
        self.stage_create()?;
        if self.route_now()? != Screen::OnboardingRestore {
            let app = self.app()?;
            app.global::<rl_gui::OnboardingWelcome>()
                .invoke_restore_selected();
        }
        self.pump("restore screen", 10, |v| {
            v.route() == Screen::OnboardingRestore
        })
    }

    /// The import screen (P6-X165: welcome's "Import a Key or Wallet"
    /// opens the chooser; its dump-file row opens the form on source 0).
    fn stage_import(&mut self) -> Result<(), ShotError> {
        self.stage_restore()?;
        if self.route_now()? != Screen::OnboardingImportChoose {
            let app = self.app()?;
            app.global::<rl_gui::OnboardingWelcome>()
                .invoke_import_choose_selected();
        }
        self.pump("import chooser", 10, |v| {
            v.route() == Screen::OnboardingImportChoose
        })?;
        if self.route_now()? != Screen::OnboardingImport {
            let app = self.app()?;
            app.global::<rl_gui::OnboardingImportChoose>()
                .invoke_source_selected(0);
        }
        self.pump("import screen", 10, |v| {
            v.route() == Screen::OnboardingImport
        })
    }

    /// The outbound-services screen: the whole create flow through the product's own
    /// callbacks (back to create → name + password → the words → verify three → the
    /// services screen, loaded). Idempotent once the wallet exists. The fiat price
    /// toggle is switched OFF here (both worlds) so no shot settles a live price.
    fn stage_services(&mut self) -> Result<(), ShotError> {
        if self.created && self.app.is_some() {
            // Already onboarded in this app: make sure we are on the services screen.
            if self.route_now()? == Screen::OnboardingServices {
                return self.pump("services load", 30, |v| {
                    v.onboarding_services().load_state() == LoadState::Loaded
                });
            }
        }
        if self.app.is_none() {
            self.boot()?;
        }
        if !self.created {
            self.back_to_create()?;
            let app = self.app()?;
            let o = app.global::<rl_gui::Onboarding>();
            o.set_name(WALLET_NAME.into());
            o.set_password(VAULT_PASSWORD.into());
            o.set_confirm_password(VAULT_PASSWORD.into());
            app.global::<rl_gui::Onboarding>().invoke_create_requested();
            self.pump("create wallet", 30, |v| {
                v.onboarding_create().step() == Step::Words && v.onboarding_create().created()
            })?;
            app.global::<rl_gui::Onboarding>().invoke_wrote_down();
            self.pump("words step", 10, |v| {
                v.onboarding_create().step() == Step::Verify
            })?;
            // The created words live only in memory; submit the three the screen asks
            // for (by position) through the verify callback — never logged.
            let (word0, word1, word2) = {
                let handle = self.vm()?;
                let g = handle.lock().unwrap_or_else(|p| p.into_inner());
                let oc = g.onboarding_create();
                let words = oc.words();
                let [p0, p1, p2] = oc.verify_positions();
                (words[p0].clone(), words[p1].clone(), words[p2].clone())
            };
            let app = self.app()?;
            app.global::<rl_gui::Onboarding>().invoke_verify_submitted(
                word0.into(),
                word1.into(),
                word2.into(),
            );
            self.pump("verify → services", 30, |v| {
                v.route() == Screen::OnboardingServices
            })?;
            self.created = true;
        }
        self.pump("services load", 30, |v| {
            v.onboarding_services().load_state() == LoadState::Loaded
        })?;
        self.set_fiat_off()
    }

    /// The unlocked home: finish the services screen (Done → the wallet's settings
    /// save, local) and land on Home. Idempotent once unlocked.
    fn stage_home(&mut self) -> Result<(), ShotError> {
        if !self.unlocked {
            self.stage_services()?;
            let app = self.app()?;
            app.global::<rl_gui::OnboardingServices>()
                .invoke_done_requested();
            // Wait for the save to LAND, not just for the route to reach Home: an
            // earlier scene may have left the route on Home already, and a late
            // SettingsSave resets the route (the VM's `finish_services`) — so the
            // route alone cannot prove Done's set_settings completed. Waiting on
            // `saved()` also keeps the fiat-off toggle persisted before this scene
            // queues its first wallet work (a receive address behind a still-open
            // fiat fetch would stall the single command thread).
            self.pump("services done → home", 30, |v| {
                v.onboarding_services().saved() && v.route() == Screen::Home
            })?;
            self.unlocked = true;
        }
        if self.route_now()? != Screen::Home {
            let app = self.app()?;
            app.global::<rl_gui::Nav>().invoke_item_selected(5); // Home
            self.pump("home", 10, |v| v.route() == Screen::Home)?;
        }
        Ok(())
    }

    /// A rail pick by screen (the nav rail's `item-selected` callback — the product
    /// path for Home/Activity/Futures/Assets/AddressBook/Settings). The route lands
    /// synchronously in the callback; the pump is the settle wait for the entry hooks.
    fn rail(&self, screen: Screen) -> Result<(), ShotError> {
        // Settle first: drain whatever door results the previous scene left
        // in flight (a late `Unlock` result would `go_back` straight over a
        // freshly pushed rail screen — the live suites' settle waits exist
        // for exactly this race). One full tick drains the results channel
        // completely; a few more cover the settle's own rescan flushes.
        self.pump_ticks(10);
        let app = self.app()?;
        app.global::<rl_gui::Nav>()
            .invoke_item_selected(screen.discriminant());
        match self.pump("rail pick", 10, |v| v.route() == screen) {
            Ok(()) => Ok(()),
            Err(e) => {
                // A timed-out pick is load- or state-sensitive: carry the observed
                // route and toast so the next run's log says which way it went.
                let last = self.route_now().unwrap_or(Screen::Lock);
                let toast = self
                    .app()
                    .ok()
                    .map(|a| a.get_toast_message().to_string())
                    .unwrap_or_default();
                Err(format!("{e} (last route {last:?}, toast {toast:?})").into())
            }
        }
    }

    /// The relaunch on a dir that already holds a wallet (first route: the lock
    /// screen). Creates the wallet through the product's onboarding first if needed
    /// (a `--screen lock` run still gets a real wallet, not a hand-made one).
    fn stage_locked(&mut self) -> Result<(), ShotError> {
        if !self.created {
            self.stage_home()?;
        }
        self.stop();
        self.boot()?;
        self.pump("boot to lock", 20, |v| v.route() == Screen::Lock)
    }
}

/// The workspace root (walk up from CWD for `crates/rl-core/Cargo.toml`) — the
/// harness verbs run from there.
fn workspace_root() -> Result<PathBuf, ShotError> {
    let mut dir = std::env::current_dir().map_err(|e| format!("current dir: {e}"))?;
    loop {
        if dir.join("crates/rl-core/Cargo.toml").is_file() {
            return Ok(dir);
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => break,
        }
    }
    Err("no workspace root above the current dir (crates/rl-core/Cargo.toml)".into())
}

/// The first hex token after `marker` in a harness output (`fund ok txid=…`).
fn parse_hex_after(out: &str, marker: &str) -> Result<String, ShotError> {
    for line in out.lines() {
        if let Some(i) = line.find(marker) {
            let hex = &line[i + marker.len()..];
            let len = hex.chars().take_while(|c| c.is_ascii_hexdigit()).count();
            if len > 0 {
                return Ok(hex[..len].to_string());
            }
        }
    }
    Err(format!("no {marker} in the harness output:\n{out}").into())
}

/// The colour scheme this run renders (P6-THEMES): `RL_SHOTS_SCHEME=classic|blue|ink`,
/// default Raptoreum Classic (the shot baseline; the app itself starts on Blue since P6-X40).
/// A run in another scheme writes to `ui-shots-<scheme>/` so
/// the Classic baseline stays as it was. An unknown name is refused by the binary at start.
pub fn scheme() -> rl_gui::config::Scheme {
    std::env::var("RL_SHOTS_SCHEME")
        .ok()
        .and_then(|v| rl_gui::config::Scheme::from_name(v.trim()))
        .unwrap_or(rl_gui::config::Scheme::Classic)
}

/// The language this run renders (P6-L8): `RL_SHOTS_LANG=<code>`, default English. A run in
/// another language writes to `ui-shots-<code>/`. An unknown code is refused by the binary.
pub fn language() -> rl_gui::config::Language {
    std::env::var("RL_SHOTS_LANG")
        .ok()
        .and_then(|v| rl_gui::config::Language::from_name(v.trim()))
        .unwrap_or(rl_gui::config::Language::English)
}

/// The asset-row wait: `RL_SHOTS_ASSET_WAIT_SECS` when it holds a number, else
/// [`ASSET_ROW_WAIT_SECS`] (P6-WALK0, Claude 11-20). A run that does not need the
/// asset rows (a card that touches no asset screen) sets a short wait, so the
/// asset scenes fail fast instead of pumping the whole budget.
fn asset_row_wait_secs() -> u64 {
    asset_wait_from(std::env::var("RL_SHOTS_ASSET_WAIT_SECS").ok().as_deref())
}

fn asset_wait_from(v: Option<&str>) -> u64 {
    v.and_then(|s| s.trim().parse().ok())
        .unwrap_or(ASSET_ROW_WAIT_SECS)
}

#[cfg(test)]
mod asset_wait_tests {
    use super::{ASSET_ROW_WAIT_SECS, asset_wait_from};

    #[test]
    fn the_asset_wait_override_takes_a_number_and_falls_back_otherwise() {
        assert_eq!(asset_wait_from(None), ASSET_ROW_WAIT_SECS);
        assert_eq!(asset_wait_from(Some("30")), 30);
        assert_eq!(asset_wait_from(Some(" 45 ")), 45);
        assert_eq!(asset_wait_from(Some("soon")), ASSET_ROW_WAIT_SECS);
        assert_eq!(asset_wait_from(Some("")), ASSET_ROW_WAIT_SECS);
    }
}

#[cfg(test)]
mod auto_lock_world_tests {
    use super::{World, WorldKind};
    use rl_gui::config::AUTO_LOCK_MINUTES;

    /// P6-X30: the worlds that render the Security page (`settings-security`
    /// on the offline world, `settings-security-words` on the restore world)
    /// run a value the product can hold. A 0 put "0" and the range error
    /// "Enter between 1 and 60 minutes" in the shot's Idle minutes box.
    #[test]
    fn security_page_worlds_run_a_real_auto_lock_value() {
        let dir = std::env::temp_dir().join("rl-ui-shots-x30-unit");
        let offline = World::new(WorldKind::MainnetDead, dir.clone());
        assert_eq!(offline.cfg().auto_lock_minutes, 10, "the product default");
        let restore = World::new(
            WorldKind::Regtest(vec![("127.0.0.1".to_string(), 1)]),
            dir.clone(),
        );
        assert!(AUTO_LOCK_MINUTES.contains(&restore.cfg().auto_lock_minutes));
        // The live regtest world (issuance scenes) keeps it off (P6-FSHOTS).
        let mut live = World::new(WorldKind::Regtest(vec![("127.0.0.1".to_string(), 1)]), dir);
        live.auto_lock_off = true;
        assert_eq!(live.cfg().auto_lock_minutes, 0);
    }
}

#[cfg(test)]
mod electrum_world_tests {
    use super::{World, WorldKind, parse_electrum_list};

    /// P6-X85: the runner's `RL_SHOTS_REGTEST_ELECTRUM` list turns Electrum on
    /// in the live regtest world with exactly those servers; without it every
    /// world keeps the product default (off).
    #[test]
    fn the_regtest_electrum_list_turns_electrum_on_in_the_live_world_only() {
        assert_eq!(
            parse_electrum_list(" 127.0.0.1:40001, 127.0.0.1:40002 ,"),
            vec!["127.0.0.1:40001".to_string(), "127.0.0.1:40002".to_string()]
        );
        assert!(parse_electrum_list("").is_empty());
        let dir = std::env::temp_dir().join("rl-ui-shots-x85-unit");
        let port = vec![("127.0.0.1".to_string(), 1)];
        let plain = World::new(WorldKind::Regtest(port.clone()), dir.clone());
        assert!(!plain.cfg().electrum_enabled, "the product default is off");
        let mut live = World::new(WorldKind::Regtest(port), dir);
        live.electrum = parse_electrum_list("127.0.0.1:40001,127.0.0.1:40002");
        let cfg = live.cfg();
        assert!(cfg.electrum_enabled);
        assert_eq!(cfg.electrum_servers, live.electrum);
    }

    /// P6-X85-F1: the asset review sheet counts as open only while the router
    /// shows it. A held draft behind Home or the asset detail (a re-render
    /// after `use_regtest` sent the world Home) is NOT on screen, so the scene
    /// must cancel and re-drive instead of drawing the wrong route.
    #[test]
    fn the_asset_sheet_counts_as_open_only_on_the_send_review_route() {
        use super::{Screen, asset_sheet_on_screen};
        assert!(asset_sheet_on_screen(Screen::SendReview, true, true));
        assert!(
            !asset_sheet_on_screen(Screen::Home, true, true),
            "held draft behind Home"
        );
        assert!(
            !asset_sheet_on_screen(Screen::AssetDetail, true, true),
            "held draft behind the asset detail"
        );
        assert!(!asset_sheet_on_screen(Screen::SendReview, false, true));
        assert!(
            !asset_sheet_on_screen(Screen::SendReview, true, false),
            "a plain (non-asset) sheet"
        );
    }
}
