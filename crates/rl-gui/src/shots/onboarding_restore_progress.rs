//! Restore "Restoring…" busy state (`onboarding-restore-progress` in the
//! P6-W6b registry) — the restore-vector world (P6-W6b).
//!
//! A third world whose wallet is RESTORED from the BIP39 vector mnemonic
//! (`VECTOR_12` — the published spec example, the same twelve words rl-core's
//! tests parse; public spec data, never a secret) rather than created. Each
//! render drives a fresh world through welcome → the restore screen → the
//! vector form (name + password + the twelve words) → `restore-requested` and
//! stops at the "Restoring…" step with its progress line — the busy state the
//! create flow never shows (create goes straight to the words step; restore is
//! the one with a scan in flight).
//!
//! The world is LEFT mid-restore after the draw: the restore finishes on its
//! own (the VM routes the services screen when the scan settles), and the next
//! scene (`settings-security-words`) completes it. A world left from a previous
//! variant is already at the services screen or at Home — the "Restoring…" step
//! is one-pass and cannot be re-entered — so each render starts from a fresh
//! world.
//!
//! Harness-gated like the data scenes: the world is regtest-kind (the restore
//! scan runs against the live regtest chain), so without harness ports the
//! runner prints `E2E-SKIP:` and the scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// The restore is a one-pass scan: on this mesh its `Restoring…` window lasts a
/// few milliseconds, so each attempt re-boots a fresh world (the stage does that
/// itself once the world is past its welcome screen) and draws ON the tick its
/// fast pump catches the step — a later tick could land past the window.
const ATTEMPTS: usize = 3;

/// Render the "Restoring…" state at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        match ctx.stage_restore_restoring() {
            Ok(()) => {
                // No further ticks: the caught state IS the frame (the step is
                // one-pass and the scan settles within milliseconds).
                return ctx.draw(window, dark, width, height);
            }
            Err(e) => {
                last = e.to_string();
                println!("onboarding-restore-progress: attempt {attempt} missed — {last}");
            }
        }
    }
    Err(super::ShotError::from(last))
}
