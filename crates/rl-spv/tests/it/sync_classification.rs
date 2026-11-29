//! Classification boundary tests per the operator note (2026-10-29 12:30):
//!
//! `SyncContext.tip_height` must be the best-known NETWORK height (the
//! §5.13 agreed tip, else the **lower quartile** of the per-peer announced
//! heights — the owner's 11-08 decision; n ≤ 4 keeps the lowest announced,
//! and the value never exceeds the run's quorum target) — never the local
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

// P4F-20 (the owner's 11-08 decision): the tip the driver derives without a
// consensus is the lower quartile of the per-peer announced heights (n ≤ 4
// keeps the lowest; the value never exceeds the run's quorum target). The
// cases below pin the window against the tips that rule derives in its two
// documented scenarios — a laggard no longer collapses it, and erring high
// still needs more than three quarters of the peers above the real tip.

#[test]
fn laggard_no_longer_collapses_the_window() {
    // 17 peers: one announces 0 (a laggard at genesis), sixteen announce
    // H. The quartile (index 4 of 17) is H, so the window sits at H − 720.
    // Headers far below the quartile tip classify Audit — under the old
    // lowest-announced rule the window sat at 0 and every downloaded
    // header went through the synchronous gate. (Heights at or below the
    // newest embedded checkpoint classify PreCheckpoint, so the cases
    // stay above it.)
    assert_eq!(classify(H - 719, H), HeaderClass::TipWindow);
    assert_eq!(classify(H - 720, H), HeaderClass::Audit);
    assert_eq!(classify(1_360_000, H), HeaderClass::Audit);
    assert_eq!(classify(1_390_000, H), HeaderClass::Audit);
}

#[test]
fn boundary_case_keeps_the_window_at_the_ahead_quartile() {
    // Documented boundary (P4F-20): 17 peers, four at H and thirteen at
    // H + 1000 — more than three quarters above the real tip. The quartile
    // is H + 1000 (the quorum target agrees, so nothing caps it): the
    // window sits at (H + 1000) − 720, and only that level of agreement
    // lets the real last 720 skip the synchronous gate.
    let tip = H + 1000;
    assert_eq!(classify(tip - 719, tip), HeaderClass::TipWindow);
    assert_eq!(classify(tip - 720, tip), HeaderClass::Audit);
}
