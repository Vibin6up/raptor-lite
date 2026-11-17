//! Headless PNG screenshot registry (P5-T2, PLAN §7.5 point 4) — every scene through
//! the bootstrap (P6-W6a, Fable P5 030).
//!
//! Before P6-W6a each scene file hand-seeded view-models and globals by hand: a screen
//! could show anything its author typed in, states the product can never produce (a fiat
//! line with no price source, "4/8 peers" with no connected peer, an outgoing lock before
//! the feature landed, two networks' addresses in one wallet). Now EVERY app scene boots
//! the real product — [`rl_gui::bootstrap`] on a temp data dir with a scripted fake Core
//! (one dead `connect` entry: `Core` dials it, reaches nothing, and reports exactly what
//! it observed), then drives the app the way a user would (the welcome screen's buttons,
//! the create flow's callbacks, the nav rail, the settings pages) before drawing. A scene
//! therefore shows only what the product can show, for one network's worth of that one
//! wallet (mainnet, the config default). The kit galleries are component previews and
//! stay standalone (they are not screens of the running app).
//!
//! The render functions are driven by a shared [`ShotCtx`] (the bootstrapped app's
//! lifecycle + the product-path stage helpers); they return typed errors and never
//! install a platform. The single `set_platform` call lives in `src/bin/ui_shots.rs`, so
//! this tool and any `i-slint-backend-testing` test binary (a different process) share
//! nothing — one process installs one platform (Fable 047).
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

use rl_gui::bootstrap::{RunningApp, bootstrap};
use rl_gui::config::GuiConfig;
use rl_gui::vm::AppVm;
use rl_gui::vm::onboarding_create::Step;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, PhysicalSize};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The error a render can fail with: a Slint platform error, a bootstrap failure, or a
/// no-repaint result.
pub type ShotError = Box<dyn std::error::Error>;

/// Renders one screen at a window size. `ctx` is the shared shot world (the
/// bootstrapped app + its data dir; the stage helpers the scenes call); `dark` picks
/// the theme; `(width, height)` is the window size in physical pixels. Returns the RGBA
/// pixel buffer, row-major (w*h entries).
pub type RenderFn = fn(
    &mut ShotCtx,
    &Rc<MinimalSoftwareWindow>,
    bool,
    u32,
    u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError>;

/// Which stage of the product's life a scene shows. The phases order the runs: the kits
/// render with no app, then one bootstrapped app walks onboarding → services → the
/// unlocked app, then a second bootstrap on the SAME dir (the wallet now exists) opens on
/// the lock screen.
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

/// One screen: its registry name, its lifecycle phase and its render function.
#[derive(Clone, Copy)]
pub struct Shot {
    /// Registry name — the `<name>` in the PNG file name and the `--screen <name>` value.
    pub name: &'static str,
    /// Which lifecycle phase renders this screen.
    pub phase: Phase,
    /// Renders this screen through the shared world.
    pub render: RenderFn,
}

/// Every screen the GUI ships, in a fixed order. `app` (the shell) is first; within a
/// phase the registry order IS the lifecycle order (the one-way onboarding flow, then
/// the unlocked app, then the relaunch).
pub const SCREENS: &[Shot] = &[
    Shot {
        name: "app",
        phase: Phase::Onboarding,
        render: app::render,
    },
    Shot {
        name: "kit-1",
        phase: Phase::Kit,
        render: kit_1::render,
    },
    Shot {
        name: "kit-2",
        phase: Phase::Kit,
        render: kit_2::render,
    },
    Shot {
        name: "onboarding-welcome", // P5-FX-002a
        phase: Phase::Onboarding,
        render: onboarding_welcome::render,
    },
    Shot {
        name: "onboarding-create",
        phase: Phase::Onboarding,
        render: onboarding_create::render,
    },
    Shot {
        name: "onboarding-restore",
        phase: Phase::Onboarding,
        render: onboarding_restore::render,
    },
    Shot {
        name: "onboarding-import",
        phase: Phase::Onboarding,
        render: onboarding_import::render,
    },
    Shot {
        name: "onboarding-services",
        phase: Phase::Services,
        render: onboarding_services::render,
    },
    Shot {
        name: "home",
        phase: Phase::Unlocked,
        render: home::render,
    },
    Shot {
        name: "activity",
        phase: Phase::Unlocked,
        render: activity::render,
    },
    Shot {
        name: "tx-detail",
        phase: Phase::Unlocked,
        render: tx_detail::render,
    },
    Shot {
        name: "futures",
        phase: Phase::Unlocked,
        render: futures::render,
    },
    Shot {
        name: "send",
        phase: Phase::Unlocked,
        render: send::render,
    },
    Shot {
        name: "send-review",
        phase: Phase::Unlocked,
        render: send_review::render,
    },
    Shot {
        name: "send-review-future",
        phase: Phase::Unlocked,
        render: send_review_future::render,
    },
    Shot {
        name: "assets",
        phase: Phase::Unlocked,
        render: assets::render,
    },
    Shot {
        name: "asset-detail",
        phase: Phase::Unlocked,
        render: asset_detail::render,
    },
    Shot {
        name: "asset-review-sheet",
        phase: Phase::Unlocked,
        render: asset_review_sheet::render,
    },
    Shot {
        name: "asset-review-sheet-unique",
        phase: Phase::Unlocked,
        render: asset_review_sheet::render_unique,
    },
    Shot {
        name: "receive",
        phase: Phase::Unlocked,
        render: receive::render,
    },
    Shot {
        name: "address-book",
        phase: Phase::Unlocked,
        render: address_book::render,
    },
    Shot {
        name: "settings",
        phase: Phase::Unlocked,
        render: settings::render,
    },
    Shot {
        name: "settings-network",
        phase: Phase::Unlocked,
        render: settings_network::render,
    },
    Shot {
        name: "settings-security",
        phase: Phase::Unlocked,
        render: settings_security::render,
    },
    Shot {
        name: "about",
        phase: Phase::Unlocked,
        render: about::render,
    },
    Shot {
        name: "lock",
        phase: Phase::Locked,
        render: lock::render,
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

/// The shared shot world: one temp data dir and whatever app is bootstrapped on it.
///
/// The lifecycle (`ui_shots` drives it phase by phase): the kits render with no app →
/// one bootstrap on a FRESH dir (first route: the welcome screen) walks onboarding
/// (create flow with the product's own callbacks) → services → the unlocked app → the
/// app stops → a second bootstrap on the SAME dir (the wallet exists now) opens on the
/// lock screen. All app scenes read from this one world, so every address in every shot
/// belongs to one mainnet wallet.
pub struct ShotCtx {
    /// The temp data dir (the wallet the product creates lives here).
    dir: PathBuf,
    /// The currently bootstrapped app (None = nothing running).
    app: Option<RunningApp>,
    /// A wallet exists on disk in `dir` (the product's onboarding created it).
    created: bool,
    /// The wallet is unlocked in the current app (post-onboarding).
    unlocked: bool,
}

impl ShotCtx {
    /// A fresh world: an empty temp dir (any leftover from an earlier run of this
    /// process is removed first).
    pub fn new() -> Result<Self, ShotError> {
        let dir = std::env::temp_dir().join(format!("rl-ui-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        Ok(Self {
            dir,
            app: None,
            created: false,
            unlocked: false,
        })
    }

    /// The scripted fake Core's config: the product defaults (mainnet, 8 peer slots)
    /// on our temp dir, plus ONE dead connect entry — nothing dials a live peer, so the
    /// Core reports exactly what an offline wallet sees.
    pub fn cfg(&self) -> GuiConfig {
        let mut cfg = GuiConfig::defaults(self.dir.clone());
        cfg.connect = vec![(DEAD_ENDPOINT.0.to_string(), DEAD_ENDPOINT.1)];
        cfg
    }

    /// Bootstrap the real product on `dir` (fresh dir → the welcome screen; a dir with
    /// a wallet → the lock screen — the first-route pick the bootstrap makes).
    ///
    /// The previous app's Core may still be draining past the product's 5 s shutdown
    /// bound (its stop thread runs on after the watchdog detaches — the live side
    /// keeps its dial to the dead endpoint going until the driver ends it). The Core
    /// slot is process-wide, so until that stop lands, a fresh start reports
    /// `core is already started`: retry with a 250 ms poll until the slot frees (the
    /// stop always finishes on its own — this is a bounded wait on a condition, not
    /// a fixed sleep).
    pub fn boot(&mut self) -> Result<(), ShotError> {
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
    pub fn stop(&mut self) {
        if let Some(app) = self.app.take() {
            app.stop();
            self.unlocked = false;
        }
    }

    /// The current app (an error while none is running).
    pub fn app(&self) -> Result<&Rc<rl_gui::App>, ShotError> {
        self.app
            .as_ref()
            .map(|a| &a.app)
            .ok_or_else(|| "no app is bootstrapped".into())
    }

    /// The current app's VM.
    pub fn vm(&self) -> Result<Rc<Mutex<AppVm>>, ShotError> {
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
    /// fires under a platform without an event loop), then two binding-evaluation
    /// passes so the globals the VM just wrote reach the items.
    pub fn tick_once(&self) {
        if let Some(app) = self.app.as_ref() {
            app.tick();
        }
        slint::platform::update_timers_and_animations();
        slint::platform::update_timers_and_animations();
    }

    /// A fixed number of ticks — for screens whose offline result is deterministic
    /// (a local call failing fast, an empty list settling).
    pub fn pump_ticks(&self, n: usize) {
        for _ in 0..n {
            self.tick_once();
        }
    }

    /// Pump until `pred` holds or `secs` elapse (tests wait for a condition, never a
    /// fixed duration; the sleep is the poll interval).
    pub fn pump(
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
            std::thread::sleep(Duration::from_millis(10));
        }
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

    /// Pop the router back to the create screen (onboarding is one-way FORWARD, so a
    /// later scene reaching create again goes BACK through Escape, the window-level
    /// binding the product uses).
    fn back_to_create(&mut self) -> Result<(), ShotError> {
        for _ in 0..8 {
            if self.route_now()? == Screen::OnboardingCreate {
                return Ok(());
            }
            let app = self.app()?;
            app.global::<rl_gui::Router>().invoke_escape();
            self.tick_once();
        }
        Err("could not get back to the create screen".into())
    }

    /// A never-opened wallet: one bootstrap (first route: the welcome screen).
    /// Forward-idempotent: onboarding is one-way (welcome → create → restore →
    /// import → services), so a re-entry after the flow already moved past the
    /// welcome counts as satisfied — the welcome scene itself runs before any
    /// forward move, when the route is genuinely the welcome screen.
    pub fn stage_welcome(&mut self) -> Result<(), ShotError> {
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
    pub fn stage_create(&mut self) -> Result<(), ShotError> {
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
    pub fn stage_restore(&mut self) -> Result<(), ShotError> {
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
    pub fn stage_import(&mut self) -> Result<(), ShotError> {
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
    /// services screen, loaded). Idempotent once the wallet exists.
    pub fn stage_services(&mut self) -> Result<(), ShotError> {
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
        })
    }

    /// The unlocked home: finish the services screen (Done → the wallet's settings
    /// save, local) and land on Home. Idempotent once unlocked.
    pub fn stage_home(&mut self) -> Result<(), ShotError> {
        if !self.unlocked {
            self.stage_services()?;
            let app = self.app()?;
            app.global::<rl_gui::OnboardingServices>()
                .invoke_done_requested();
            self.pump("services done → home", 30, |v| v.route() == Screen::Home)?;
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
    /// path for Home/Activity/Futures/Assets/AddressBook/Settings).
    pub fn rail(&mut self, screen: Screen) -> Result<(), ShotError> {
        let app = self.app()?;
        app.global::<rl_gui::Nav>()
            .invoke_item_selected(screen.discriminant());
        self.pump("rail pick", 10, |v| v.route() == screen)
    }

    /// The relaunch on a dir that already holds a wallet (first route: the lock
    /// screen). Creates the wallet through the product's onboarding first if needed
    /// (a `--screen lock` run still gets a real wallet, not a hand-made one).
    pub fn stage_locked(&mut self) -> Result<(), ShotError> {
        if !self.created {
            self.stage_home()?;
        }
        self.stop();
        self.boot()?;
        self.pump("boot to lock", 20, |v| v.route() == Screen::Lock)
    }
}

impl Drop for ShotCtx {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
