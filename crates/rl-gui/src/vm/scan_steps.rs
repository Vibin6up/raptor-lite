//! The first sync's steps (P6-X63b, the owner 11-27) and the first-scan
//! screens' progress on them (P6-X118, owner decision 11-29).
//!
//! [`ScanSteps`] is the whole sync: every step with its state (done / now /
//! next) and a total, weighted by each step's expected work, that never moves
//! backwards (Home's bar reads it).
//!
//! [`FirstSync`] is what the restore-from-words and import screens show of
//! it: the steps up to the block scan, one bar for the step that runs, and
//! the header download's time left. When the block scan begins the screens
//! are over ([`FirstSync::began`]) and the app goes to Home.
//!
//! Pure state: the VMs feed it each `Sync` (with rl-core's process slots,
//! [`ScanContext`]) and read the rows back. Fast lists the Electrum step;
//! when the servers cannot be reached (or the exchange fails) the P2P scan
//! runs instead, the list becomes the Private one and the screen says why
//! ([`FALLBACK_LINE`], or the line of Core's warning — P6-X151).

use super::format;
use super::onboarding_restore::{RestoreLines, ScanContext, scan_settled};
use super::sync_bar::{time_left_text, unix_now_ms};
use super::sync_eta::SyncEta;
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
    /// P6-X151: why else the servers were no use (Core's warning said so).
    reason: Option<&'static str>,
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
            reason: None,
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

    /// The total, 0..=1 (Home's bar).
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
        match self.reason {
            _ if self.unreachable => FALLBACK_LINE,
            Some(line) if self.fast => line,
            _ => "",
        }
    }

    /// Fast, and the Electrum servers carry (or will carry) the history.
    #[must_use]
    pub const fn asks_electrum(&self) -> bool {
        self.fast && !self.fell_back
    }

    /// A Fast exchange that came to nothing: the Private list from here on.
    fn check_fast(&mut self, ctx: &ScanContext) {
        if self.asks_electrum() {
            match ctx.fast {
                Some(FastRestoreStatus::Unreachable) => self.fall_back(true),
                Some(FastRestoreStatus::Failed) => self.fall_back(false),
                _ => {}
            }
        }
    }

    /// The step is at least `kind` (it never goes back).
    fn reach(&mut self, kind: StepKind) {
        self.current = self.current.max(self.index_of(kind));
    }

    /// One `Sync` (and what Core does beside the numbers): move the step,
    /// the step's fraction and the total.
    pub fn update(&mut self, p: &SyncProgress, ctx: &ScanContext) {
        self.check_fast(ctx);
        let kind = self.kind_of(p, ctx);
        self.reach(kind);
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
    /// P6-X118: the Electrum step goes back to the headers, not on to the
    /// scan: older headers may still be owed before the first block is scanned.
    fn fall_back(&mut self, unreachable: bool) {
        let kind = match self.current() {
            StepKind::Electrum => StepKind::Headers,
            kind => kind,
        };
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

/// How much of the header bar the plain round (from the store's checkpoint to
/// the tip, seconds) fills at most; the extension below it has the rest.
const PLAIN_HEADERS_SHARE: f64 = 0.1;

/// What the restore and import screens show of the first sync (P6-X118): the
/// steps before the block scan, one bar, and the header download's time left
/// (Home's estimator and words).
#[derive(Clone, Debug)]
pub struct FirstSync {
    steps: ScanSteps,
    /// The wallet exists in Core: from here on a scan line is this wallet's.
    live: bool,
    /// The block scan runs (latched): the screen is over.
    began: bool,
    /// Where the scan stood when nothing of it had run yet.
    scan_from: Option<u32>,
    /// The header bar, 0..=1: the plain round, then the extension. Never
    /// goes back.
    header: f64,
    /// The first height the plain round reported.
    header_from: Option<u32>,
    /// The header bar's fill when the extension began.
    extension_base: Option<f64>,
    /// The time left: of the plain round, then (started over) of the extension.
    eta: SyncEta,
    eta_extension: bool,
    eta_fraction: f64,
    /// Headers are coming in on the last line, with nothing in their way.
    timed: bool,
    /// The last line's Electrum exchange was running.
    asking: bool,
    time_ms: Option<i64>,
}

impl FirstSync {
    /// A fresh first sync (`fast`: the user picked Fast).
    #[must_use]
    pub fn new(fast: bool) -> Self {
        Self {
            steps: ScanSteps::new(fast),
            live: false,
            began: false,
            scan_from: None,
            header: 0.0,
            header_from: None,
            extension_base: None,
            eta: SyncEta::new(),
            eta_extension: false,
            eta_fraction: 0.0,
            timed: false,
            asking: false,
            time_ms: None,
        }
    }

    /// Test seam: a fixed clock in Unix milliseconds (`None` = the real one).
    pub fn set_time_ms(&mut self, ms: Option<i64>) {
        self.time_ms = ms;
    }

    fn now_ms(&self) -> i64 {
        self.time_ms.unwrap_or_else(unix_now_ms)
    }

    /// The wallet now exists in Core. A scan line before this was not its scan.
    pub fn wallet_exists(&mut self) {
        self.live = true;
    }

    /// The block scan has begun: the screen is over, Home goes on.
    #[must_use]
    pub const fn began(&self) -> bool {
        self.began
    }

    /// The screen's rows: the steps before the scan (the scan and the checks
    /// after it are Home's).
    #[must_use]
    pub fn rows(&self) -> Vec<StepRow> {
        let mut rows = self.steps.rows();
        rows.retain(|r| !matches!(r.kind, StepKind::Scan | StepKind::Finish));
        rows
    }

    /// The fallback line ("" when there is none).
    #[must_use]
    pub const fn note_line(&self) -> &'static str {
        self.steps.note_line()
    }

    /// Fast fell back because no server could be reached.
    #[must_use]
    pub const fn unreachable(&self) -> bool {
        self.steps.unreachable()
    }

    /// P6-X151: Core's warning said why the servers were no use (a Private
    /// first sync asks none and shows nothing).
    pub fn note_reason(&mut self, line: &'static str) {
        self.steps.reason = Some(line);
    }

    /// One `Sync` and what Core does beside its numbers.
    pub fn update(&mut self, p: &SyncProgress, ctx: &ScanContext) {
        self.steps.check_fast(ctx);
        self.asking = self.steps.asks_electrum() && ctx.fast == Some(FastRestoreStatus::Asking);
        let extension = ctx.extension.filter(|&(_, total)| total > 0);
        if self.live && !self.began {
            self.began = self.scan_runs(p, ctx, extension.is_some());
        }
        let scan_line = matches!(p.phase, SyncPhase::Scanning | SyncPhase::SteadyState)
            && extension.is_none()
            && !self.asking;
        if scan_line && !self.began {
            // Core says "Scanning" before it knows whether the headers reach
            // down to the wallet's start (and before it asks the servers).
            self.steps.reach(StepKind::Headers);
        } else {
            self.steps.update(p, ctx);
        }
        self.headers(p, extension);
    }

    /// Is the block scan really running? Core's scan lines begin before the
    /// coverage gate and before the Electrum exchange, so a line alone proves
    /// nothing. The proof is a scan height that moves; on the peer-to-peer
    /// path also a step or pass of the scan, or a scan height once the older
    /// headers are in. (In Fast only the first: the line after the exchange
    /// stands where the exchange began, until its payments are stored.)
    fn scan_runs(&mut self, p: &SyncProgress, ctx: &ScanContext, extending: bool) -> bool {
        if p.phase != SyncPhase::Scanning || p.uncovered_below.is_some() || extending {
            return false;
        }
        if self.asking {
            self.scan_from = Some(p.height);
            return false;
        }
        if self.scan_from.is_some_and(|from| p.height > from) {
            return true;
        }
        if !self.steps.asks_electrum() {
            let works = ctx.step.as_deref().is_some_and(|s| !s.is_empty()) || ctx.pass.is_some();
            if works || (self.extension_base.is_some() && p.height > 0) {
                return true;
            }
        }
        // "Scanning 0 of <tip>" comes before Core knows where the scan starts.
        if p.height > 0 {
            self.scan_from.get_or_insert(p.height);
        }
        false
    }

    /// The header bar and its time left.
    fn headers(&mut self, p: &SyncProgress, extension: Option<(u64, u64)>) {
        let running = match extension {
            Some((done, total)) => Some((true, done as f64 / total as f64)),
            None if p.phase == SyncPhase::Headers && p.target_height > 0 => {
                let from = *self.header_from.get_or_insert(p.height);
                let span = p.target_height.saturating_sub(from);
                let part = if span == 0 {
                    0.0
                } else {
                    f64::from(p.height.saturating_sub(from)) / f64::from(span)
                };
                Some((false, part))
            }
            None => None,
        };
        self.timed = self.steps.current() == StepKind::Headers
            && running.is_some()
            && p.last_error.is_none()
            && p.next_retry_secs.is_none();
        let Some((extends, part)) = running else {
            return;
        };
        let part = part.clamp(0.0, 1.0);
        let fill = if extends {
            let base = *self.extension_base.get_or_insert(self.header);
            base + (1.0 - base) * part
        } else {
            PLAIN_HEADERS_SHARE * part
        };
        self.header = self.header.max(fill);
        // The two paces have nothing to do with each other.
        if self.eta_extension != extends {
            self.eta_extension = extends;
            self.eta.reset();
        }
        self.eta_fraction = part;
        self.eta.feed(self.now_ms(), part);
    }

    /// The screen's one bar for `lines`: is it up, and its fill.
    #[must_use]
    pub fn bar(&self, lines: &RestoreLines) -> (bool, f64) {
        match self.steps.current() {
            StepKind::Connect => (false, 0.0),
            StepKind::Headers => (lines.bar_visible || self.header > 0.0, self.header),
            StepKind::Electrum if self.asking => (lines.bar_visible, lines.bar_fraction),
            // The step has ended.
            StepKind::Electrum | StepKind::Scan | StepKind::Finish => (true, 1.0),
        }
    }

    /// The header download's time left, in Home's words ("About 12 min left,
    /// ready 3:42 PM"); "" without an estimate and in the other steps.
    #[must_use]
    pub fn time_line(&self) -> String {
        if !self.timed {
            return String::new();
        }
        let now = self.now_ms();
        let times = format::time_settings();
        let (text, tail) = time_left_text(
            self.eta.secs_left(now, self.eta_fraction),
            now.div_euclid(1000),
            &times.zone,
            times.hour24,
        );
        text + &tail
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

    // ── P6-X118: the first-scan screens' progress ────────────────────────

    /// A first sync whose wallet exists, on a fixed clock.
    fn first(fast: bool) -> FirstSync {
        let mut f = FirstSync::new(fast);
        f.set_time_ms(Some(0));
        f.wallet_exists();
        f
    }

    fn extending(done: u64, total: u64) -> ScanContext {
        ScanContext {
            extension: Some((done, total)),
            ..ScanContext::default()
        }
    }

    fn fill(f: &FirstSync, p: &SyncProgress, ctx: &ScanContext) -> f64 {
        let (shown, fill) = f.bar(&super::super::onboarding_restore::scan_lines(p, ctx));
        assert!(shown, "the bar is up");
        fill
    }

    /// The store starts at a checkpoint: the plain round (seconds) and the
    /// extension below it (minutes) are one step, one bar from 0 to full. It
    /// moves in both, never goes back, and a time left shows in both.
    #[test]
    fn x118_the_header_bar_runs_once_and_shows_a_time() {
        let mut f = first(false);
        let mut now = 0;
        let mut last = 0.0;
        let mut timed = [false, false];
        // The plain round: 1,300,000 to 99 % of the way to the tip.
        let (from, tip) = (1_300_000_u32, 1_475_836_u32);
        for i in 0..=99_u32 {
            let p = sync(SyncPhase::Headers, from + (tip - from) * i / 100, tip);
            f.set_time_ms(Some(now));
            f.update(&p, &quiet());
            let at = fill(&f, &p, &quiet());
            assert!(at > last || i == 0, "line {i}: {at} after {last}");
            assert!(at <= 0.1, "the plain round fills at most a tenth: {at}");
            timed[0] |= f.time_line().starts_with("About ");
            last = at;
            now += 2_000;
        }
        assert!(last > 0.09, "{last}");
        // The extension: the rest, 0 to 1.
        for i in 0..=100_u64 {
            let ctx = extending(i * 13_000, 1_300_000);
            let p = sync(SyncPhase::Headers, tip, tip);
            f.set_time_ms(Some(now));
            f.update(&p, &ctx);
            let at = fill(&f, &p, &ctx);
            if i == 0 {
                assert!((at - last).abs() < 1e-9, "no jump, no drop: {at} {last}");
                assert_eq!(f.time_line(), "", "a pace of its own");
            } else {
                assert!(at > last, "line {i}: {at} after {last}");
            }
            timed[1] |= f.time_line().starts_with("About ");
            last = at;
            now += 2_000;
        }
        assert!((last - 1.0).abs() < 1e-9, "full at the end: {last}");
        assert_eq!(timed, [true, true], "a time left in both parts");
        // A retry asks for the headers again: the bar holds.
        let p = sync(SyncPhase::Headers, from, tip);
        f.update(&p, &quiet());
        assert!((fill(&f, &p, &quiet()) - 1.0).abs() < 1e-9);
    }

    /// Home's words: the estimate needs a pace first, then says how long and
    /// when; a stall takes it back; a failing step has none. No extension: the
    /// bar is full when the step ends.
    #[test]
    fn x118_the_header_time_left_is_homes() {
        let mut f = first(true);
        assert_eq!(f.time_line(), "", "nothing yet");
        let line = |i: u32| sync(SyncPhase::Headers, 1_300_000 + i * 1_000, 1_400_000);
        for i in 0..=30_u32 {
            f.set_time_ms(Some(i64::from(i) * 2_000));
            f.update(&line(i), &quiet());
        }
        let shown = f.time_line();
        assert!(
            shown.starts_with("About 2 min left, ready "),
            "70 % at 1 % per 2 s: {shown}"
        );
        // A 100 s gap keeps the line (P6-X166); STALL_MS without a header
        // takes it back.
        f.set_time_ms(Some(60_000 + 100_000));
        assert!(
            f.time_line().starts_with("About "),
            "kept: {}",
            f.time_line()
        );
        f.set_time_ms(Some(60_000 + crate::vm::sync_eta::STALL_MS));
        assert_eq!(f.time_line(), "");
        let mut failing = line(31);
        failing.next_retry_secs = Some(30);
        f.update(&failing, &quiet());
        assert_eq!(f.time_line(), "");
        // The step ends (the servers are asked): the bar was run to the end.
        let p = sync(SyncPhase::Scanning, 1_399_000, 1_400_000);
        f.update(&p, &with_fast(FastRestoreStatus::Asking));
        assert_eq!(f.steps.current(), StepKind::Electrum);
        assert_eq!(f.time_line(), "", "the Electrum step counts payments");
        f.update(&p, &with_fast(FastRestoreStatus::Done));
        assert!((fill(&f, &p, &with_fast(FastRestoreStatus::Done)) - 1.0).abs() < 1e-9);
    }

    /// The screens list the steps up to the scan; the scan and the checks
    /// after it are Home's.
    #[test]
    fn x118_the_rows_end_before_the_scan() {
        let names = |fast| -> Vec<&'static str> {
            let f = FirstSync::new(fast);
            f.rows().iter().map(|r| r.kind.name()).collect()
        };
        assert_eq!(
            names(true),
            [
                "Connect to the network",
                "Download block headers",
                "Ask the Electrum servers"
            ]
        );
        assert_eq!(
            names(false),
            ["Connect to the network", "Download block headers"]
        );
    }

    /// Private, at a start: Core's scan lines come before it knows whether the
    /// headers reach down far enough. None of them ends the screen; the first
    /// line of the scan proper does.
    #[test]
    fn x118_private_begins_when_blocks_are_scanned() {
        let mut f = first(false);
        let mut feed = |p: &SyncProgress, ctx: &ScanContext| {
            f.update(p, ctx);
            (f.began(), f.steps.current())
        };
        let start = sync(SyncPhase::Scanning, 1_100_000, 1_475_836);
        let mut owed = start.clone();
        owed.uncovered_below = Some(1_300_000);
        let headers = (false, StepKind::Headers);
        assert_eq!(
            feed(&sync(SyncPhase::Idle, 0, 0), &quiet()),
            (false, StepKind::Connect)
        );
        assert_eq!(feed(&sync(SyncPhase::Headers, 0, 0), &quiet()), headers);
        assert_eq!(
            feed(&sync(SyncPhase::Scanning, 0, 1_475_836), &quiet()),
            headers
        );
        assert_eq!(feed(&start, &quiet()), headers, "before the gate");
        assert_eq!(feed(&owed, &quiet()), headers, "older headers are owed");
        assert_eq!(feed(&owed, &extending(0, 200_000)), headers);
        let p = sync(SyncPhase::Headers, 1_475_836, 1_475_836);
        assert_eq!(feed(&p, &extending(150_000, 200_000)), headers);
        assert_eq!(
            feed(&sync(SyncPhase::Scanning, 0, 1_475_836), &quiet()),
            headers
        );
        assert_eq!(
            feed(&start, &quiet()),
            (true, StepKind::Scan),
            "the older headers are in, the scan stands at its start"
        );
        // No older headers owed: a height that moves.
        let mut g = first(false);
        g.update(&start, &quiet());
        assert!(!g.began());
        g.update(&sync(SyncPhase::Headers, 1_475_837, 1_475_837), &quiet());
        g.update(&start, &quiet());
        assert!(!g.began(), "a new block's round moved nothing");
        g.update(&sync(SyncPhase::Scanning, 1_104_000, 1_475_837), &quiet());
        assert!(g.began());
        // Or the scan's own step.
        let mut g = first(false);
        let looking = ScanContext {
            step: Some("looking for fast peers".into()),
            ..ScanContext::default()
        };
        g.update(&start, &looking);
        assert!(g.began());
        // A line from before the wallet existed says nothing about its scan.
        let mut g = FirstSync::new(false);
        g.update(&start, &looking);
        assert!(!g.began());
    }

    /// Fast: not while the servers are asked, nor on the line sent again when
    /// they are done; on the scan's place above what they proved.
    #[test]
    fn x118_fast_begins_above_what_the_servers_proved() {
        let mut f = first(true);
        let start = sync(SyncPhase::Scanning, 1_100_000, 1_475_836);
        f.update(&sync(SyncPhase::Headers, 1_475_836, 1_475_836), &quiet());
        f.update(&start, &quiet());
        assert!(!f.began(), "before the exchange");
        assert_eq!(f.steps.current(), StepKind::Headers);
        f.update(&start, &with_fast(FastRestoreStatus::Asking));
        assert!(!f.began());
        assert_eq!(f.steps.current(), StepKind::Electrum);
        let mut busy = with_fast(FastRestoreStatus::Done);
        f.update(&start, &busy);
        assert!(!f.began(), "the payments are being stored");
        busy.step = Some("checking 3 withheld transactions".into());
        f.update(&start, &busy);
        assert!(!f.began());
        assert_eq!(f.steps.current(), StepKind::Electrum);
        f.update(
            &sync(SyncPhase::Scanning, 1_475_100, 1_475_836),
            &with_fast(FastRestoreStatus::Done),
        );
        assert!(f.began());
        assert_eq!(f.steps.current(), StepKind::Scan);
    }

    /// Fast that fell back: the step goes back to the headers (older ones may
    /// be owed), the line shows, and the scan begins as in Private.
    #[test]
    fn x118_a_fallback_waits_for_the_headers_then_begins() {
        for owed in [false, true] {
            let mut f = first(true);
            let start = sync(SyncPhase::Scanning, 1_100_000, 1_475_836);
            let gone = with_fast(FastRestoreStatus::Unreachable);
            f.update(&start, &with_fast(FastRestoreStatus::Asking));
            f.update(&start, &gone);
            assert!(!f.began(), "owed {owed}");
            assert_eq!(f.steps.current(), StepKind::Headers);
            assert_eq!(f.note_line(), FALLBACK_LINE);
            assert_eq!(f.rows().len(), 2, "the Private list");
            if owed {
                let mut gate = start.clone();
                gate.uncovered_below = Some(1_300_000);
                f.update(&gate, &gone);
                assert!(!f.began());
                let mut ctx = gone.clone();
                ctx.extension = Some((1, 2));
                f.update(&gate, &ctx);
                assert!(!f.began());
                f.update(&start, &gone);
            } else {
                f.update(&sync(SyncPhase::Scanning, 1_104_000, 1_475_836), &gone);
            }
            assert!(f.began(), "owed {owed}");
            assert!(f.unreachable());
        }
    }
}
