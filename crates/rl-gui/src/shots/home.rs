//! Home screen (`home` in the P5-T2 registry).
//!
//! Renders the real home screen through the app shell: a fresh `App`, the
//! theme applied, the router global forced to `Screen::Home` (5 —
//! src/vm/router.rs) with the `Home` global populated (sample balances, a
//! synced pill, three activity rows — Claude 11-10: the shot must show THIS
//! screen, not the default route), then the same draw procedure as
//! [`super::lock::render`].
//!
//! P5-B1-F1 decision 5: the sample data is driven THROUGH `HomeVm` (the VM
//! sorts newest-first, caps and formats — the shot matches what the app
//! renders, including the "Confirmed n" badge label from finding 3).

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Populate the `Home` global through the view model (P5-B1-F1 decision 5):
/// one flush with the balances, the sync progress, the tip and three txs —
/// `sync_to_global` writes exactly what the app's sync path writes.
fn sample_home(app: &rl_gui::App) {
    use rl_core::api::{Balances, FiatPrice, SyncPhase, SyncProgress, TxStatus, TxSummary};
    use rl_core::{BlockHash, Txid};
    use rl_gui::events::{TipInfo, UiFlush};
    use rl_gui::vm::home::{HomeVm, sync_to_global};

    /// The pinned clock (the subtitles are deterministic against it).
    const NOW: i64 = 1_700_000_000;
    /// The pinned tip (the "Confirmed n" reference).
    const TIP: u32 = 1_458_817;

    let mut vm = HomeVm::default();
    vm.apply_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::SteadyState,
            height: TIP,
            target_height: TIP,
            peers: 3,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        balances: Some(Balances {
            confirmed_sats: 1_250_000_000,   // 12.5 RTM
            unconfirmed_sats: 50_000_000,    // 0.5 RTM
            future_locked_sats: 200_000_000, // 2 RTM
        }),
        tip: Some(TipInfo {
            height: TIP,
            hash: BlockHash::of(&[1]),
            chainlocked: true,
        }),
        peers: None,
        warnings: Vec::new(),
        txs: vec![
            // Oldest first in the flush — the VM sorts them newest-first.
            TxSummary {
                txid: Txid::of(&[3]),
                height: Some(TIP - 7),
                timestamp: NOW - 12_000, // "3 h ago"
                status: TxStatus::Confirmed,
                net_sats: -40_000_000, // -0.4 RTM
                label: None,
            },
            TxSummary {
                txid: Txid::of(&[2]),
                height: Some(TIP - 2),
                timestamp: NOW - 150, // "2 min ago"
                status: TxStatus::Final,
                net_sats: 150_000_000, // +1.5 RTM
                label: None,
            },
            TxSummary {
                txid: Txid::of(&[1]),
                height: None,        // unconfirmed
                timestamp: NOW - 30, // "just now"
                status: TxStatus::Unconfirmed,
                net_sats: 25_000_000, // +0.25 RTM
                label: None,
            },
        ],
    });
    vm.set_fiat(Some(FiatPrice {
        price: 0.96,
        currency: "usd".into(),
    }));
    sync_to_global(app, &vm, NOW);
}

/// Render `Home` at `(width, height)` in `dark` mode.
pub fn render(
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let app = rl_gui::App::new()?;
    app.global::<rl_gui::Theme>().set_dark(dark);
    // The router global (ui/app.slint): route = Screen::Home (5).
    app.global::<rl_gui::Router>()
        .set_route(rl_gui::vm::router::Screen::Home.discriminant());
    sample_home(&app);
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
