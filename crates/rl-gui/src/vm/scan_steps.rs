//! The first-scan screens' step list and total bar (P6-X63b, the owner
//! 11-27): the restore-from-words and import screens show, under the
//! phase title, every step of the first sync with its state (done / now /
//! next), the current step's own bar (the existing bar and its "X of Y"
//! line) and a TOTAL bar underneath, weighted by each step's expected
//! work, that never moves backwards.
//!
//! Pure state: the VMs feed it each `Sync` (with rl-core's process slots,
//! [`ScanContext`]) and read the rows and the total back. Fast lists the
//! Electrum step; when the servers cannot be reached (or the exchange
//! fails) the P2P scan runs instead, the list becomes the Private one and
//! — for the unreachable case — the screen shows [`FALLBACK_LINE`].

use super::onboarding_restore::{ScanContext, scan_settled};
use rl_core::api::{SyncPhase, SyncProgress};
use rl_core::spv::FastRestoreStatus;

/// The line a Fast restore or import shows when no Electrum server
/// connected in time and the P2P scan runs instead (no error screen, no
/// question — P6-X63b).
pub const FALLBACK_LINE: &str = "Couldn't reach the Electrum servers. Using the peer-to-peer network instead (slower, more private).";

/// P6-X113: the toast of a fast restore that ran out of time (a server
/// answered, but too slowly): the P2P scan runs instead.
pub const SLOW_LINE: &str = "The Electrum servers were too slow. Using the peer-to-peer network instead (slower, more private).";

/// One step of the first sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    /// Waiting for peers (the `Idle` phase).
    Connect,
    /// The header download (and a header extension below the store).
    Headers,
    /// Fast only: the verified Electrum exchange.
    Electrum,
    /// The block scan for the wallet's addresses.
    Scan,
    /// The checks after the scan (a step text, the steady marker).
    Finish,
}

impl StepKind {
    /// The step's name on the screen.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Connect => "Connect to the network",
            Self::Headers => "Download block headers",
            Self::Electrum => "Ask the Electrum servers",
            Self::Scan => "Scan blocks for this wallet",
            Self::Finish => "Finish up",
        }
    }
}

/// A step's state in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    /// Finished (or passed).
    Done = 0,
    /// Running now.
    Now = 1,
    /// Still to come.
    Next = 2,
}

/// One row of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepRow {
    pub kind: StepKind,
    pub state: StepState,
}

/// Fast: headers, then the Electrum exchange carries the history, then a
/// short scan of the blocks above what the servers proved.
const FAST_PLAN: [(StepKind, f64); 5] = [
    (StepKind::Connect, 0.05),
    (StepKind::Headers, 0.30),
    (StepKind::Electrum, 0.35),
    (StepKind::Scan, 0.25),
    (StepKind::Finish, 0.05),
];

/// Private (and a Fast that fell back): the block scan is the work.
const PRIVATE_PLAN: [(StepKind, f64); 4] = [
    (StepKind::Connect, 0.05),
    (StepKind::Headers, 0.20),
    (StepKind::Scan, 0.70),
    (StepKind::Finish, 0.05),
];

/// The step list's state for one restore or import.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanSteps {
    /// The user picked Fast.
    fast: bool,
    /// Fast fell back to the P2P scan (the Private list from then on).
    fell_back: bool,
    /// The fallback was "no server reachable" (the plain line shows).
    unreachable: bool,
    /// The current step, as an index into the active plan; never goes
    /// back (a new block's header round mid-scan is still the scan).
    current: usize,
    /// The first scan height seen (the scan bar runs from there).
    scan_from: Option<u64>,
    /// The total bar, 0..=1; never decreases.
    total: f64,
}

impl ScanSteps {
    /// A fresh list at the first step.
    #[must_use]
    pub const fn new(fast: bool) -> Self {
        Self {
            fast,
            fell_back: false,
            unreachable: false,
            current: 0,
            scan_from: None,
            total: 0.0,
        }
    }

    fn plan(&self) -> &'static [(StepKind, f64)] {
        if self.fast && !self.fell_back {
            &FAST_PLAN
        } else {
            &PRIVATE_PLAN
        }
    }

    fn index_of(&self, kind: StepKind) -> usize {
        let plan = self.plan();
        plan.iter()
            .position(|(k, _)| *k == kind)
            // Electrum is not in the Private plan: its place is the scan.
            .or_else(|| plan.iter().position(|(k, _)| *k == StepKind::Scan))
            .unwrap_or(0)
    }

    /// The step running now.
    #[must_use]
    pub fn current(&self) -> StepKind {
        self.plan()[self.current].0
    }

    /// The rows, in order, with their states.
    #[must_use]
    pub fn rows(&self) -> Vec<StepRow> {
        self.plan()
            .iter()
            .enumerate()
            .map(|(i, (kind, _))| StepRow {
                kind: *kind,
                state: match i.cmp(&self.current) {
                    std::cmp::Ordering::Less => StepState::Done,
                    std::cmp::Ordering::Equal => StepState::Now,
                    std::cmp::Ordering::Greater => StepState::Next,
                },
            })
            .collect()
    }

    /// The total bar's fill, 0..=1.
    #[must_use]
    pub const fn total(&self) -> f64 {
        self.total
    }

    /// Fast fell back to the P2P scan because no server could be reached:
    /// the screen shows [`FALLBACK_LINE`].
    #[must_use]
    pub const fn unreachable(&self) -> bool {
        self.unreachable
    }

    /// The fallback line ("" when there is none).
    #[must_use]
    pub const fn note_line(&self) -> &'static str {
        if self.unreachable { FALLBACK_LINE } else { "" }
    }

    /// One `Sync` (and what Core does beside the numbers): move the step,
    /// the step's fraction and the total.
    pub fn update(&mut self, p: &SyncProgress, ctx: &ScanContext) {
        if self.fast && !self.fell_back {
            match ctx.fast {
                Some(FastRestoreStatus::Unreachable) => self.fall_back(true),
                Some(FastRestoreStatus::Failed) => self.fall_back(false),
                _ => {}
            }
        }
        let kind = self.kind_of(p, ctx);
        self.current = self.current.max(self.index_of(kind));
        let now = self.current();
        let frac = self.fraction(now, p, ctx).clamp(0.0, 1.0);
        let plan = self.plan();
        let before: f64 = plan[..self.current].iter().map(|(_, w)| w).sum();
        let total = (before + plan[self.current].1 * frac).min(1.0);
        if total > self.total {
            self.total = total;
        }
    }

    /// Switch to the Private list, keeping the step (its place in the new
    /// list); the total never drops (it stays put until the scan passes it).
    fn fall_back(&mut self, unreachable: bool) {
        let kind = self.current();
        self.fell_back = true;
        self.unreachable = unreachable;
        self.current = self.index_of(kind);
    }

    fn kind_of(&self, p: &SyncProgress, ctx: &ScanContext) -> StepKind {
        if self.fast && !self.fell_back && ctx.fast == Some(FastRestoreStatus::Asking) {
            return StepKind::Electrum;
        }
        if ctx.extension.is_some_and(|(_, total)| total > 0) {
            return StepKind::Headers;
        }
        match p.phase {
            SyncPhase::Idle => StepKind::Connect,
            SyncPhase::Headers => StepKind::Headers,
            SyncPhase::Scanning => {
                let busy_after =
                    ctx.step.as_deref().is_some_and(|s| !s.is_empty()) && ctx.pass.is_none();
                if p.target_height > 0 && scan_settled(p) && busy_after {
                    StepKind::Finish
                } else {
                    StepKind::Scan
                }
            }
            SyncPhase::SteadyState => StepKind::Finish,
        }
    }

    fn fraction(&mut self, kind: StepKind, p: &SyncProgress, ctx: &ScanContext) -> f64 {
        let height = u64::from(p.height);
        let target = u64::from(p.target_height);
        match kind {
            StepKind::Connect | StepKind::Finish => 0.0,
            // P6-X113: the payments proven of those listed.
            StepKind::Electrum => ctx.checking_fraction().unwrap_or(0.0),
            StepKind::Headers => match ctx.extension.filter(|&(_, t)| t > 0) {
                Some((done, total)) => done as f64 / total as f64,
                None if p.phase == SyncPhase::Headers && target > 0 => {
                    height as f64 / target as f64
                }
                None => 0.0,
            },
            StepKind::Scan => {
                if p.phase != SyncPhase::Scanning || target == 0 {
                    return 0.0;
                }
                let from = *self.scan_from.get_or_insert(height);
                if target <= from {
                    1.0
                } else {
                    height.saturating_sub(from) as f64 / (target - from) as f64
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(phase: SyncPhase, height: u32, target: u32) -> SyncProgress {
        SyncProgress {
            phase,
            height,
            target_height: target,
            peers: 3,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }
    }

    fn states(s: &ScanSteps) -> Vec<(&'static str, StepState)> {
        s.rows().iter().map(|r| (r.kind.name(), r.state)).collect()
    }

    fn quiet() -> ScanContext {
        ScanContext::default()
    }

    fn with_fast(status: FastRestoreStatus) -> ScanContext {
        ScanContext {
            fast: Some(status),
            ..ScanContext::default()
        }
    }

    /// Fast: connect → headers → Electrum → scan → finish, the total bar
    /// climbing and never dropping (a new block's header round mid-scan
    /// and a pass-2 scan restarting low included).
    #[test]
    fn fast_steps_follow_the_phases_and_the_total_never_drops() {
        let mut s = ScanSteps::new(true);
        let mut last = 0.0;
        let mut check = |s: &ScanSteps, now: &str| {
            assert!(
                s.total() >= last,
                "the total dropped: {} < {last}",
                s.total()
            );
            last = s.total();
            let row = s.rows().into_iter().find(|r| r.state == StepState::Now);
            assert_eq!(row.map(|r| r.kind.name()), Some(now), "{:?}", states(s));
        };
        assert_eq!(s.rows().len(), 5);
        check(&s, "Connect to the network");
        s.update(&sync(SyncPhase::Idle, 0, 0), &quiet());
        check(&s, "Connect to the network");
        s.update(&sync(SyncPhase::Headers, 500, 1000), &quiet());
        check(&s, "Download block headers");
        assert!(s.total() > 0.05 && s.total() < 0.35, "{}", s.total());
        s.update(
            &sync(SyncPhase::Scanning, 1, 1000),
            &with_fast(FastRestoreStatus::Asking),
        );
        check(&s, "Ask the Electrum servers");
        assert_eq!(
            states(&s)[..2],
            [
                ("Connect to the network", StepState::Done),
                ("Download block headers", StepState::Done)
            ]
        );
        s.update(
            &sync(SyncPhase::Scanning, 900, 1000),
            &with_fast(FastRestoreStatus::Done),
        );
        check(&s, "Scan blocks for this wallet");
        s.update(
            &sync(SyncPhase::Headers, 1000, 1001),
            &with_fast(FastRestoreStatus::Done),
        );
        check(&s, "Scan blocks for this wallet");
        s.update(
            &sync(SyncPhase::Scanning, 950, 1001),
            &with_fast(FastRestoreStatus::Done),
        );
        check(&s, "Scan blocks for this wallet");
        let mut ctx = with_fast(FastRestoreStatus::Done);
        ctx.step = Some("reading 2,638 blocks for futures and assets".into());
        s.update(&sync(SyncPhase::Scanning, 1001, 1001), &ctx);
        check(&s, "Finish up");
        assert!(!s.unreachable());
        assert_eq!(s.note_line(), "");
    }

    /// Private: no Electrum step; the scan carries most of the bar.
    #[test]
    fn private_steps_have_no_electrum_and_the_scan_carries_the_bar() {
        let mut s = ScanSteps::new(false);
        let names: Vec<_> = s.rows().iter().map(|r| r.kind.name()).collect();
        assert_eq!(
            names,
            [
                "Connect to the network",
                "Download block headers",
                "Scan blocks for this wallet",
                "Finish up"
            ]
        );
        // A stray fast status (an earlier Fast startup's) changes nothing.
        s.update(
            &sync(SyncPhase::Scanning, 100, 1100),
            &with_fast(FastRestoreStatus::Unreachable),
        );
        assert_eq!(s.current(), StepKind::Scan);
        assert!(!s.unreachable());
        s.update(&sync(SyncPhase::Scanning, 600, 1100), &quiet());
        assert!(
            (s.total() - (0.25 + 0.70 * 0.5)).abs() < 1e-9,
            "{}",
            s.total()
        );
        // Pass 2 restarts the scan low: the total holds.
        let before = s.total();
        let pass2 = ScanContext {
            pass: Some(2),
            ..ScanContext::default()
        };
        s.update(&sync(SyncPhase::Scanning, 100, 1100), &pass2);
        assert!(s.total() >= before);
    }

    /// Fast, no server reachable: the list becomes the Private one, the
    /// fallback line shows, the step stays the scan, the total holds.
    #[test]
    fn fast_unreachable_falls_back_with_the_line_and_the_total_holds() {
        let mut s = ScanSteps::new(true);
        s.update(&sync(SyncPhase::Headers, 1000, 1000), &quiet());
        s.update(
            &sync(SyncPhase::Scanning, 1, 1000),
            &with_fast(FastRestoreStatus::Asking),
        );
        let before = s.total();
        s.update(
            &sync(SyncPhase::Scanning, 1, 1000),
            &with_fast(FastRestoreStatus::Unreachable),
        );
        assert!(s.unreachable());
        assert_eq!(s.note_line(), FALLBACK_LINE);
        assert_eq!(s.rows().len(), 4, "the Private list");
        assert_eq!(s.current(), StepKind::Scan);
        assert!(s.total() >= before);
        // A failed exchange (a server answered) falls back without the line.
        let mut f = ScanSteps::new(true);
        f.update(
            &sync(SyncPhase::Scanning, 1, 1000),
            &with_fast(FastRestoreStatus::Failed),
        );
        assert_eq!(f.rows().len(), 4);
        assert!(!f.unreachable());
        assert_eq!(f.note_line(), "");
    }

    /// P6-X113: the total bar moves inside the Electrum step's own share
    /// while the payments are counted, and reaches the share's end only
    /// when the exchange is done.
    #[test]
    fn x113_the_electrum_step_fills_its_share() {
        let mut s = ScanSteps::new(true);
        let counted = |done| ScanContext {
            payments: Some((done, 3_815)),
            ..with_fast(FastRestoreStatus::Asking)
        };
        let p = sync(SyncPhase::Scanning, 0, 1_475_836);
        s.update(&p, &with_fast(FastRestoreStatus::Asking));
        assert_eq!(s.current(), StepKind::Electrum);
        let start = s.total();
        assert!((start - 0.35).abs() < 1e-9, "{start}");
        s.update(&p, &counted(0));
        assert!((s.total() - start).abs() < 1e-9);
        s.update(&p, &counted(1_200));
        let mid = s.total();
        assert!(
            (mid - (0.35 + 0.35 * 1_200.0 / 3_815.0)).abs() < 1e-9,
            "{mid}"
        );
        s.update(&p, &counted(3_815));
        assert!(s.total() > mid && s.total() < 0.70, "{}", s.total());
        assert_eq!(s.current(), StepKind::Electrum);
        // A second server starts over: the total holds.
        let held = s.total();
        s.update(&p, &counted(10));
        assert!((s.total() - held).abs() < 1e-9);
        // Done: the scan step, past the Electrum share.
        s.update(
            &sync(SyncPhase::Scanning, 1_475_000, 1_475_836),
            &with_fast(FastRestoreStatus::Done),
        );
        assert_eq!(s.current(), StepKind::Scan);
        assert!(s.total() >= 0.70 - 1e-9, "{}", s.total());
    }
}
