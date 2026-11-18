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
//! render.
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
pub mod address_book;
pub mod app;
pub mod asset_detail;
pub mod asset_review_sheet;
pub mod assets;
pub mod futures;
pub mod home;
pub mod kit_1;
pub mod kit_2;
pub mod lock;
pub mod onboarding_create;
pub mod onboarding_import;
pub mod onboarding_restore;
pub mod onboarding_services;
pub mod onboarding_welcome; // P5-FX-002a
pub mod receive;
pub mod send;
pub mod send_review;
pub mod send_review_future;
pub mod settings;
pub mod settings_network;
pub mod settings_security;
pub mod tx_detail;

use rl_core::Chain;
use rl_core::api::SyncPhase;
use rl_gui::bootstrap::{RunningApp, bootstrap};
use rl_gui::config::GuiConfig;
use rl_gui::vm::AppVm;
use rl_gui::vm::onboarding_create::Step;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, Model, PhysicalSize};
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
        name: "onboarding-import",
        phase: Phase::Onboarding,
        world: ShotWorld::Mainnet,
        render: onboarding_import::render,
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
        name: "lock",
        phase: Phase::Locked,
        world: ShotWorld::Mainnet,
        render: lock::render,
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
    Shot {
        name: "activity",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: activity::render,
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
        name: "send-review",
        phase: Phase::Unlocked,
        world: ShotWorld::Regtest,
        render: send_review::render,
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
];

/// The wallet name the scripted onboarding creates (never printed or stored anywhere
/// else; it only names `<dir>/shots.sqlite`).
const WALLET_NAME: &str = "shots";
/// The vault password for the scripted onboarding (a shot constant, 16+ chars = Strong;
/// it never leaves the process and is never written to a file by the shots).
const VAULT_PASSWORD: &str = "raptor-lite-shots-2026";

/// The scripted dead endpoint: the mainnet P2P port on loopback, where nothing on
/// this machine listens. Mainnet requires EVERY supplied endpoint to sit on port
/// 10226 (rl-spv's `Live::new` rejects anything else as `BadEndpoint`), so that is
/// the only shape a dead entry can take: the Core dials it, reaches nothing, and
/// reports exactly what an offline wallet sees (no peers, no prices, no history;
/// local vault work still succeeds).
const DEAD_ENDPOINT: (&str, u16) = ("127.0.0.1", 10226);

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
                Some(World::new(WorldKind::Regtest(ports), dir))
            }
            _ => None,
        };
        Ok(Self {
            mainnet,
            regtest,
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
        if self.active == ShotWorld::Regtest {
            if let Some(rt) = self.regtest.as_mut() {
                rt.stop();
            }
            self.active = ShotWorld::Mainnet;
        }
        if self.mainnet.app.is_none() {
            self.mainnet.boot()?;
        }
        Ok(())
    }

    /// Targets the live regtest world. An error when the runner passed no ports.
    /// Runs the full two-phase lifecycle when the wallet does not exist yet (see
    /// [`World::stage_rt_unlocked_home`]); on a later switch it reboots the stopped
    /// world and unlocks it.
    pub fn use_regtest(&mut self) -> Result<(), ShotError> {
        let rt = self.regtest.as_mut().ok_or_else(|| {
            Box::<dyn std::error::Error>::from("no regtest world (RL_SHOTS_REGTEST_PORTS unset)")
        })?;
        if self.active == ShotWorld::Mainnet {
            self.mainnet.stop();
            self.active = ShotWorld::Regtest;
        }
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

    /// Funds the regtest world's receive address with `rtm` RTM through the harness
    /// (fund → mine-tx → settle) and waits for the confirmed balance to show it in
    /// the product.
    pub fn rt_fund(&mut self, rtm: f64) -> Result<(), ShotError> {
        self.require_regtest()?.rt_fund(rtm)
    }

    /// A real plain send through the product's send form (address + amount +
    /// label → Next → the draft sheet opens). Leaves the sheet open.
    pub fn rt_plain_send(&mut self, to: &str, rtm: f64) -> Result<(), ShotError> {
        self.require_regtest()?.rt_plain_send(to, rtm)
    }

    /// Fills the send form through the product's own callbacks (clearing first —
    /// the VM keeps values across screen visits) and waits for Next to enable.
    pub fn rt_fill_form(&mut self, to: &str, rtm: f64) -> Result<(), ShotError> {
        self.require_regtest()?.rt_fill_form(to, rtm)
    }

    /// Closes an open send sheet through the product's cancel button.
    pub fn rt_sheet_cancel(&mut self) -> Result<(), ShotError> {
        self.require_regtest()?.rt_sheet_cancel()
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
        }
    }

    /// The active world (mutable).
    fn active_world_mut(&mut self) -> &mut World {
        match self.active {
            ShotWorld::Mainnet => &mut self.mainnet,
            ShotWorld::Regtest => self.regtest.as_mut().unwrap_or(&mut self.mainnet),
        }
    }
}

impl Drop for ShotCtx {
    fn drop(&mut self) {
        self.mainnet.stop();
        if let Some(rt) = self.regtest.as_mut() {
            rt.stop();
        }
        let _ = std::fs::remove_dir_all(&self.mainnet.dir);
        if let Some(rt) = &self.regtest {
            let _ = std::fs::remove_dir_all(&rt.dir);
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

impl World {
    fn new(kind: WorldKind, dir: PathBuf) -> Self {
        Self {
            dir,
            kind,
            app: None,
            created: false,
            unlocked: false,
            self_address: String::new(),
        }
    }

    /// The Core config for this world: the product defaults on our temp dir, with the
    /// network and connect list set per world kind (the offline world keeps the
    /// mainnet default + one dead endpoint; the regtest world dials the harness).
    fn cfg(&self) -> GuiConfig {
        let mut cfg = GuiConfig::defaults(self.dir.clone());
        match &self.kind {
            WorldKind::MainnetDead => {
                cfg.connect = vec![(DEAD_ENDPOINT.0.to_string(), DEAD_ENDPOINT.1)];
            }
            WorldKind::Regtest(ports) => {
                cfg.network = Chain::Regtest;
                cfg.connect = ports.clone();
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
        self.wait_steady("regtest steady after unlock")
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
            let tail = String::from_utf8_lossy(&out.stderr)
                .lines()
                .take(8)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "regtest {label} failed (exit {:?}):\n{tail}",
                out.status.code()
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
        let need = (rtm * 100_000_000.0) as u64;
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

    /// Mines a broadcasted tx (`mine-tx`) and lets the chain settle (`settle`) —
    /// the product then sees it confirmed on its next sync tick.
    fn rt_mine_settle(&self, txid: &str) -> Result<(), ShotError> {
        self.harness(&["mine-tx", txid])?;
        self.harness(&["settle"]).map(|_out| ())
    }

    /// A real plain send through the product's send form (address + amount +
    /// label → Next → the draft sheet opens). Leaves the sheet open. A no-op when
    /// a sheet is already open (a re-render of the same scene).
    fn rt_plain_send(&mut self, to: &str, rtm: f64) -> Result<(), ShotError> {
        if self.app()?.global::<rl_gui::SendReview>().get_sheet_open() {
            return Ok(());
        }
        self.rt_fill_form(to, rtm)?;
        let app = self.app()?;
        app.global::<rl_gui::SendForm>().invoke_next_pressed();
        let s = app.global::<rl_gui::SendReview>();
        // A failed draft surfaces as a toast (the sheet never opens): sample the
        // toast line while waiting so the timeout carries the Core error text.
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut last_toast = String::new();
        loop {
            self.tick_once();
            if s.get_sheet_open() {
                return Ok(());
            }
            let t = app.get_toast_message().to_string();
            if !t.is_empty() {
                last_toast = t;
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "draft sheet open: state not reached within 90s (last toast: {last_toast:?})"
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Fills the send form through the product's own callbacks (clearing first —
    /// the VM keeps values across screen visits) and waits for Next to enable.
    fn rt_fill_form(&mut self, to: &str, rtm: f64) -> Result<(), ShotError> {
        let app = self.app()?;
        if self.route_now()? != Screen::Send {
            app.global::<rl_gui::Home>().invoke_send_requested();
            self.pump("send route", 10, |v| v.route() == Screen::Send)?;
        }
        let f = app.global::<rl_gui::SendForm>();
        f.invoke_address_edited("".into());
        f.invoke_amount_edited("".into());
        f.invoke_label_edited("".into());
        f.invoke_address_edited(to.into());
        f.invoke_amount_edited(format!("{rtm}").into());
        f.invoke_label_edited("shots".into());
        self.pump("send form ready", 60, |_| f.get_next_enabled())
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
        self.pump("broadcast txid", 90, |_| !s.get_txid().is_empty())?;
        Ok(s.get_txid().to_string())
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
        s.invoke_blocks_edited(blocks.to_string().into());
        self.pump("future ready", 30, |_| s.get_future_ready())?;
        s.invoke_build_future_pressed();
        self.pump("future draft built", 60, |_| s.get_has_future())?;
        Ok(())
    }

    /// Issues a plain asset through the harness (create + mint + send to our receive
    /// address) and waits for the Assets screen to show the row. The asset resolves
    /// as Verified from its on-chain NewAsset payload, so the product allows sending
    /// it.
    fn rt_assets(&mut self) -> Result<(), ShotError> {
        if self
            .app()?
            .global::<rl_gui::Assets>()
            .get_rows()
            .row_count()
            >= 1
        {
            return self.rail(Screen::Assets);
        }
        let addr = self.self_address.clone();
        if addr.is_empty() {
            return Err("no receive address yet (rt_receive_address first)"
                .to_string()
                .into());
        }
        let out = self.harness(&["create-asset", "SHOTS"])?;
        let id = parse_hex_after(&out, "txid=")?;
        self.harness(&["mint-asset", &id])?;
        self.harness(&["send-asset", &id, "10", &addr])?;
        self.rail(Screen::Assets)?;
        let a = self.app()?.global::<rl_gui::Assets>();
        self.pump("asset row", 180, |_| a.get_rows().row_count() >= 1)
    }

    /// Selects the plain asset row (the detail form opens) and waits for it. A
    /// no-op when a detail is already open.
    fn rt_asset_select(&mut self) -> Result<(), ShotError> {
        if self.app()?.global::<rl_gui::AssetDetail>().get_has_asset() {
            return Ok(());
        }
        let app = self.app()?;
        let a = app.global::<rl_gui::Assets>();
        let row = a
            .get_rows()
            .row_data(0)
            .ok_or_else(|| Box::<dyn std::error::Error>::from("no asset row 0 after issuance"))?;
        let id = row.asset_id.clone();
        a.invoke_row_clicked(id);
        self.pump("asset detail", 60, |_| {
            app.global::<rl_gui::AssetDetail>().get_has_asset()
        })
    }

    /// Drives the product to the fungible-asset review sheet: the plain asset
    /// selected (row click), its send form filled through the detail screen's own
    /// callbacks (faucet + amount), and the send fired (the asset sheet opens).
    /// Idempotent: a re-render with the sheet already open does nothing.
    fn rt_asset_sheet(&mut self) -> Result<(), ShotError> {
        let selected = {
            let app = self.app()?;
            app.global::<rl_gui::AssetDetail>().get_has_asset()
        };
        if !selected {
            self.rt_asset_select()?;
        }
        let open = {
            let app = self.app()?;
            let s = app.global::<rl_gui::SendReview>();
            s.get_sheet_open() && s.get_is_asset()
        };
        if open {
            return Ok(());
        }
        let faucet = self.rt_faucet_address()?;
        {
            let app = self.app()?;
            let d = app.global::<rl_gui::AssetDetail>();
            d.invoke_address_edited(faucet.into());
            d.invoke_amount_edited("2".into());
        }
        self.pump("asset send ready", 60, |_| {
            self.app()
                .is_ok_and(|app| app.global::<rl_gui::AssetDetail>().get_send_ready())
        })?;
        self.app()?
            .global::<rl_gui::AssetDetail>()
            .invoke_send_requested();
        self.pump("asset sheet open", 60, |_| {
            self.app().is_ok_and(|app| {
                let s = app.global::<rl_gui::SendReview>();
                s.get_sheet_open() && s.get_is_asset()
            })
        })
    }

    /// Drives the product to the unique (NFT) review sheet: the NFT issued through
    /// the harness, selected, its unique id filled, and the send fired. Returns
    /// `true` when the unique sheet is open (render it) and `false` when the
    /// product/harness could not reach that state (the Assets list is left on
    /// screen instead, with the reason printed).
    fn rt_asset_unique_sheet(&mut self) -> Result<bool, ShotError> {
        {
            let app = self.app()?;
            let s = app.global::<rl_gui::SendReview>();
            let d = app.global::<rl_gui::AssetDetail>();
            if s.get_sheet_open() && s.get_is_asset() && d.get_is_unique() {
                return Ok(true);
            }
            if s.get_sheet_open() {
                s.invoke_cancel_pressed();
                self.pump("sheet closed", 30, |_| !s.get_sheet_open())?;
            }
        }
        let uid = self.rt_asset_nft()?;
        match uid {
            Some(_) => {
                self.app()?
                    .global::<rl_gui::AssetDetail>()
                    .invoke_send_requested();
                self.pump("unique sheet open", 60, |_| {
                    self.app().is_ok_and(|app| {
                        let s = app.global::<rl_gui::SendReview>();
                        s.get_sheet_open() && s.get_is_asset()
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

    /// Issues an NFT through the harness and selects it; when the product can hold
    /// and select the unique unit, fills the detail's unique-id field and waits for
    /// send-ready (returns the filled id). When it can't, returns `Ok(None)` with a
    /// reason on stdout (the card allows the empty asset state with an explanation).
    fn rt_asset_nft(&mut self) -> Result<Option<String>, ShotError> {
        let addr = self.self_address.clone();
        if addr.is_empty() {
            return Err("no receive address yet (rt_receive_address first)"
                .to_string()
                .into());
        }
        let out = self.harness(&["create-asset", "SHOTNFT", "--nft"])?;
        let id = parse_hex_after(&out, "txid=")?;
        self.harness(&["mint-asset", &id])?;
        if let Err(e) = self.harness(&["send-asset", &id, "1", &addr]) {
            println!(
                "asset-review-sheet-unique: the harness cannot send the NFT unit ({e}); \
                 the scene keeps the empty asset state"
            );
            return Ok(None);
        }
        let app = self.app()?;
        let a = app.global::<rl_gui::Assets>();
        if self
            .pump("nft row", 180, |_| a.get_rows().row_count() >= 2)
            .is_err()
        {
            println!(
                "asset-review-sheet-unique: the NFT row never appeared; the scene keeps \
                 the empty asset state"
            );
            return Ok(None);
        }
        let row = a
            .get_rows()
            .row_data(1)
            .ok_or_else(|| Box::<dyn std::error::Error>::from("no asset row 1 for the NFT"))?;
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

    /// Adds `n` address-book entries through the product's own add-contact flow (one
    /// is a long 64-char contact name — the product's name limit — to exercise
    /// clipping).
    fn rt_contacts(&mut self, n: usize, faucet: &str) -> Result<(), ShotError> {
        let app = self.app()?;
        let b = app.global::<rl_gui::AddressBook>();
        if b.get_rows().row_count() >= n {
            return Ok(());
        }
        let long_name = "Clipping-Check-Contact-".to_string()
            + &"x".repeat(64 - "Clipping-Check-Contact-".len());
        assert_eq!(
            long_name.len(),
            64,
            "the long contact name is exactly 64 chars — the product's name limit"
        );
        let entries: [(usize, &str, &str); 3] = [
            (0, "shots-faucet", faucet),
            (1, "watcher-a", "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe"),
            (2, &long_name, "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns"),
        ];
        for &(i, name, addr) in entries.iter().take(n) {
            b.invoke_add_requested();
            self.pump("entry form open", 30, |_| b.get_form_open())?;
            b.set_form_name(name.to_string().into());
            b.set_form_address(addr.to_string().into());
            b.invoke_name_edited(name.to_string().into());
            b.invoke_address_edited(addr.to_string().into());
            b.invoke_save_clicked();
            let want = i + 1;
            self.pump(&format!("entry {name} saved"), 60, |_| {
                b.get_rows().row_count() >= want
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
            return self.pump("tx detail loaded", 90, |_| {
                app.global::<rl_gui::TxDetail>().get_found()
            });
        }
        self.rail(Screen::Activity)?;
        let a = app.global::<rl_gui::Activity>();
        self.pump("activity row", 120, |_| a.get_rows().row_count() >= 1)?;
        let row = a.get_rows().row_data(0).ok_or_else(|| {
            Box::<dyn std::error::Error>::from("no activity row 0 for the detail")
        })?;
        let txid = row.txid.as_str().to_string();
        a.invoke_row_clicked(txid.into());
        let d = app.global::<rl_gui::TxDetail>();
        self.pump("tx detail loaded", 90, |_| d.get_found())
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

    /// The import screen (the welcome's "Import" choice, reached through create and
    /// restore — onboarding is one-way forward).
    fn stage_import(&mut self) -> Result<(), ShotError> {
        self.stage_restore()?;
        if self.route_now()? != Screen::OnboardingImport {
            let app = self.app()?;
            app.global::<rl_gui::OnboardingWelcome>()
                .invoke_import_selected();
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
