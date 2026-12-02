//! The import's progress step in the older headers (`onboarding-import-progress`,
//! P6-X118): the steps up to the scan, one bar, the time left.
//!
//! No live import: on the regtest mesh the headers are over in milliseconds. The
//! OFFLINE mainnet world shows the import screen, and the scene gives its VM an
//! import whose wallet exists and the header lines of a minute. The form is fresh
//! again afterwards.

use rl_core::api::{SyncPhase, SyncProgress, WalletInfo};
use rl_gui::events::UiFlush;
use rl_gui::vm::onboarding_import::{OnboardingImportVm, Step};
use rl_gui::vm::onboarding_restore::ScanContext;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The header tip.
const TIP: u32 = 1_483_390;
/// The scene's clock starts here (2026-11-29 19:44:00 UTC, in milliseconds).
const T0: i64 = 1_795_981_440_000;

/// Render the import's header step at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_import()?;
    {
        let handle = ctx.active_world().vm()?;
        let mut v = handle.lock().unwrap_or_else(|p| p.into_inner());
        let import = v.onboarding_import_mut();
        import.mode_selected(1);
        import.source_selected(1);
        import
            .begin_import(
                "shots",
                super::VAULT_PASSWORD,
                super::VAULT_PASSWORD,
                "",
                "a key",
                "",
                "",
            )
            .ok_or("import: the form refused")?;
        let _ = import.apply_import(Ok(WalletInfo {
            name: "shots".to_owned(),
            created_at: 0,
            words: None,
            xpub: None,
            warnings: Vec::new(),
        }));
        // 31 lines, 2 s apart: 412,000 of the 1,090,000 older headers.
        for i in 0..=30_u32 {
            v.onboarding_import_mut()
                .set_time_ms(Some(T0 + i64::from(i) * 2_000));
            v.set_scan_context(Some(ScanContext {
                extension: Some((52_000 + u64::from(i) * 12_000, 1_090_000)),
                ..ScanContext::default()
            }));
            v.handle_flush(&UiFlush {
                sync: Some(SyncProgress {
                    phase: SyncPhase::Headers,
                    height: TIP,
                    target_height: TIP,
                    peers: 8,
                    eta_secs: None,
                    last_error: None,
                    next_retry_secs: None,
                    uncovered_below: None,
                }),
                ..Default::default()
            });
        }
        // A wrong frame is worse than a loud failure.
        let import = v.onboarding_import();
        let (step, time) = (import.step(), import.eta_line());
        if step != Step::Importing || time.is_empty() {
            return Err(format!("import progress: {step:?}, {time:?}").into());
        }
    }
    let frame = ctx.draw(window, dark, width, height);
    let handle = ctx.active_world().vm()?;
    let mut v = handle.lock().unwrap_or_else(|p| p.into_inner());
    v.set_scan_context(None);
    *v.onboarding_import_mut() = OnboardingImportVm::default();
    v.handle_flush(&UiFlush::default());
    frame
}
