//! Headless PNG screenshot registry (P5-T2, PLAN §7.5 point 4).
//!
//! Every screen the GUI has — now and planned — is named here in a fixed order. Each screen
//! lives in its own `<name>.rs`; a screen card fills in only its file, so parallel lanes never
//! collide in this registry. Until a screen exists, its file renders the themed app shell as
//! a placeholder.
//!
//! These are plain render functions: they take the software window, return typed errors, and
//! never install a platform. The single `set_platform` call lives in `src/bin/ui_shots.rs`, so
//! this tool and any `i-slint-backend-testing` test binary (a different process) share nothing
//! — one process installs one platform (Fable 047).
//!
//! The crate stays free of raw-code blocks (PLAN §9.6; the xtask token scan keeps it that way).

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

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The error a render can fail with: a Slint platform error, or a no-repaint result.
pub type ShotError = Box<dyn std::error::Error>;

/// Renders one screen at a window size. `dark` picks the theme; `(width, height)` is the
/// window size in physical pixels. Returns the RGBA pixel buffer, row-major (w*h entries).
pub type RenderFn = fn(
    &Rc<MinimalSoftwareWindow>,
    bool,
    u32,
    u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError>;

/// One screen: its registry name and its render function.
#[derive(Clone, Copy)]
pub struct Shot {
    /// Registry name — the `<name>` in the PNG file name and the `--screen <name>` value.
    pub name: &'static str,
    /// Renders this screen (a placeholder app shell until the screen card fills it in).
    pub render: RenderFn,
}

/// Every screen the GUI ships, in a fixed order. `app` (the shell) is first.
pub const SCREENS: &[Shot] = &[
    Shot {
        name: "app",
        render: app::render,
    },
    Shot {
        name: "kit-1",
        render: kit_1::render,
    },
    Shot {
        name: "kit-2",
        render: kit_2::render,
    },
    Shot {
        name: "lock",
        render: lock::render,
    },
    Shot {
        name: "onboarding-welcome", // P5-FX-002a
        render: onboarding_welcome::render,
    },
    Shot {
        name: "onboarding-create",
        render: onboarding_create::render,
    },
    Shot {
        name: "onboarding-restore",
        render: onboarding_restore::render,
    },
    Shot {
        name: "onboarding-import",
        render: onboarding_import::render,
    },
    Shot {
        name: "onboarding-services",
        render: onboarding_services::render,
    },
    Shot {
        name: "home",
        render: home::render,
    },
    Shot {
        name: "activity",
        render: activity::render,
    },
    Shot {
        name: "tx-detail",
        render: tx_detail::render,
    },
    Shot {
        name: "futures",
        render: futures::render,
    },
    Shot {
        name: "send",
        render: send::render,
    },
    Shot {
        name: "send-review",
        render: send_review::render,
    },
    Shot {
        name: "send-review-future",
        render: send_review_future::render,
    },
    Shot {
        name: "assets",
        render: assets::render,
    },
    Shot {
        name: "asset-detail",
        render: asset_detail::render,
    },
    Shot {
        name: "asset-review-sheet",
        render: asset_review_sheet::render,
    },
    Shot {
        name: "asset-review-sheet-unique",
        render: asset_review_sheet::render_unique,
    },
    Shot {
        name: "receive",
        render: receive::render,
    },
    Shot {
        name: "address-book",
        render: address_book::render,
    },
    Shot {
        name: "settings",
        render: settings::render,
    },
    Shot {
        name: "settings-network",
        render: settings_network::render,
    },
    Shot {
        name: "settings-security",
        render: settings_security::render,
    },
    Shot {
        name: "about",
        render: about::render,
    },
];

/// Build the themed app shell at `(width, height)` in `dark` mode, force a repaint, and return
/// the pixel buffer. Every screen delegates here until its own card replaces the call with a
/// real screen component. The window is the tool's single software window; a fresh `App` is
/// built and dropped per call (the shell's `Theme` is per component instance, not per process).
pub fn render_shell(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    app.show()?;
    window.set_size(slint::PhysicalSize::new(width, height));
    app.window().request_redraw();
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
