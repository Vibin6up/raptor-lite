//! Classification boundary tests per the operator note (2026-10-29 12:30):
//!
//! `SyncContext.tip_height` must be the best-known NETWORK height (the
//! §5.13 agreed tip, else the lowest announced height) — never the local
//! store tip. With `tip_height = H`:
//!
//! - a header at `H − 1000` classifies **Audit** (background pool);
//! - a header at `H − 10` classifies **TipWindow** (synchronous GhostRider,
//!   `TIP_WINDOW = 720`).
//!
//! The boundary is pinned exactly: classification is `height > tip − 720`,
//! so `H − 720` is still Audit and `H − 719` is TipWindow.
#![forbid(unsafe_code)]

use rl_spv::params::MAINNET;
use rl_spv::pow::HeaderMeta;
use rl_spv::pow::verify::{HeaderClass, PolicyEngine, SyncContext};

/// Announced height H. Above the newest embedded checkpoint height
/// (1_352_257), so no fixture header can take the PreCheckpoint path.
const H: u64 = 1_400_000;

/// Classify a header at `height` under a context whose tip is `tip`.
///
/// `prior` carries the header below (the driver's window shape); `bits` is
/// powLimit so the bad-diffbits gate cannot interfere with the class choice.
fn classify(height: u64, tip: u64) -> HeaderClass {
    let prior = [HeaderMeta {
        height: height - 1,
        time: 0,
        bits: 0x2000_ffff,
    }];
    let ctx = SyncContext {
        params: &MAINNET,
        prior: &prior,
        tip_height: tip,
    };
    PolicyEngine::new(false).classify(&ctx)
}

#[test]
fn header_at_minus_1000_classifies_audit() {
    assert_eq!(classify(H - 1000, H), HeaderClass::Audit);
}

#[test]
fn header_at_minus_10_classifies_tip_window() {
    assert_eq!(classify(H - 10, H), HeaderClass::TipWindow);
}

#[test]
fn tip_window_boundary_is_strict() {
    // height > tip − 720  ⇒  H − 720 is still outside the window.
    assert_eq!(classify(H - 720, H), HeaderClass::Audit);
    //  H − 719 is inside.
    assert_eq!(classify(H - 719, H), HeaderClass::TipWindow);
}

#[test]
fn headers_above_the_announced_tip_stay_in_the_window() {
    // A peer announcing ahead of us: those headers still get the full
    // synchronous PoW — erring low in `tip_height` must never skip the real
    // last 720.
    assert_eq!(classify(H + 1, H), HeaderClass::TipWindow);
}
