//! Home's sync progress bar (P6-X110, owner decision 11-29): the state
//! machine behind `ui/components/sync-bar.slint`.
//!
//! One [`SyncBar`] lives in the home VM. It is fed on every flush and, while
//! it is up, on the app's 200 ms tick; a hidden bar costs nothing (the tick
//! skips it, and there is no timer of its own). Its fill is the first sync's
//! weighted total (`vm/scan_steps.rs`), and the sync pill reads the same
//! number. A round ends when the wallet is synced: the next one starts
//! with fresh steps, so an old round's 95 % never shows on a new scan.
//!
//! No I/O here: the caller hands in the sync line, Core's process slots and
//! (through a seam) the clock.

use rl_core::api::{SyncPhase, SyncProgress};
use rl_core::spv::{FastRestoreStatus, ScanState};

use super::format::{self, TimeZone};
use super::onboarding_restore::{ScanContext, first_scan_settled};
use super::scan_steps::{ScanSteps, StepKind};
use super::sync_eta::{STALL_MS, SyncEta};

/// The state must hold this long before the bar appears.
pub const SYNC_BAR_SHOW_MS: i64 = 1_000;

/// How long "Fully synchronized" stays.
pub const SYNC_BAR_DONE_MS: i64 = 4_000;

/// The fade-out after it (skipped under reduced motion).
pub const SYNC_BAR_FADE_MS: i64 = 200;

/// More than this many blocks behind brings the bar up; a new block or two
/// never does.
pub const SYNC_BAR_BLOCKS_BEHIND: u32 = 20;

/// A longer time left (30 days) comes from a rate that means nothing.
const MAX_LEFT_SECS: u64 = 30 * 86_400;

/// The bar's stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BarStage {
    /// Not shown; takes no space.
    #[default]
    Hidden,
    /// The bar is wanted; its first second runs.
    Waiting,
    /// Shown, with its line.
    Showing,
    /// "Fully synchronized" (only ever entered from `Showing`).
    Done,
    /// "Fully synchronized" fading out.
    Fading,
}

/// A catch-up of at most this many blocks (a day's) takes seconds, less than
/// the estimate needs to find a pace.
const SHORT_CATCH_UP_BLOCKS: u32 = 720;

/// The short catch-up's words stand only while its numbers move.
const SHORT_STILL_MS: i64 = 20_000;

/// The balance is still owed blocks: a first scan or a re-check.
#[must_use]
pub const fn scan_owed(state: Option<ScanState>) -> bool {
    matches!(state, Some(ScanState::Initial | ScanState::Recheck))
}

/// Does this sync line ask for the bar? A first scan, a re-check, older
/// headers being fetched, the Electrum exchange, or more than
/// [`SYNC_BAR_BLOCKS_BEHIND`] blocks behind.
///
/// Core says `Scanning 0 of <tip>` and `Headers 0 of 0` at EVERY start before
/// it knows where the wallet stands, so a height of 0 alone asks for nothing:
/// a normal synced start never shows the bar.
#[must_use]
pub fn bar_wants(sync: &SyncProgress, ctx: &ScanContext, state: Option<ScanState>) -> bool {
    (scan_owed(state) && sync.phase != SyncPhase::SteadyState)
        || ctx.extension.is_some_and(|(_, total)| total > 0)
        || ctx.fast == Some(FastRestoreStatus::Asking)
        || (sync.height > 0
            && sync.target_height.saturating_sub(sync.height) > SYNC_BAR_BLOCKS_BEHIND)
}

/// Synced, as "Fully synchronized" needs it: the scan stands at the tip with
/// nothing running beside it, no error, and Core's own word that nothing is
/// owed (`None`: Core gave no word yet, so only its `SteadyState` counts).
#[must_use]
pub fn bar_synced(sync: &SyncProgress, ctx: &ScanContext, state: Option<ScanState>) -> bool {
    first_scan_settled(sync, ctx)
        && sync.target_height > 0
        && sync.last_error.is_none()
        && sync.next_retry_secs.is_none()
        && match state {
            Some(ScanState::Settled) => true,
            None => sync.phase == SyncPhase::SteadyState,
            Some(_) => false,
        }
}

/// P6-X155: the count under the bar while blocks are being read: "Block X of
/// Y" (X the scan's height, Y its target), "" otherwise (no target yet, or
/// nothing left to read).
#[must_use]
pub fn block_count(sync: &SyncProgress) -> String {
    let (height, target) = (sync.height, sync.target_height);
    let counting = match sync.phase {
        SyncPhase::Scanning => target > 0,
        SyncPhase::SteadyState => target > height,
        SyncPhase::Idle | SyncPhase::Headers => false,
    };
    if !counting {
        return String::new();
    }
    crate::i18n::tr_args(
        "Block {} of {}",
        &[
            format::group_digits(u64::from(height)).as_str(),
            format::group_digits(u64::from(target)).as_str(),
        ],
    )
}

/// The bar's right text from the seconds left: the text, and its
/// ", ready ..." tail (a narrow window drops the tail). Nothing without an
/// estimate.
#[must_use]
pub fn time_left_text(
    secs: Option<u64>,
    now_unix: i64,
    zone: &TimeZone,
    hour24: bool,
) -> (String, String) {
    match secs.filter(|s| *s <= MAX_LEFT_SECS) {
        None => (String::new(), String::new()),
        Some(s) if s < 60 => (
            crate::i18n::tr("Less than a minute left").into_owned(),
            String::new(),
        ),
        Some(s) => {
            let d = format::duration_phrase(s);
            let c =
                format::ready_clock(now_unix.saturating_add_unsigned(s), now_unix, zone, hour24);
            (
                crate::i18n::tr_args("About {} left", &[d.as_str()]),
                crate::i18n::tr_args(", ready {}", &[c.as_str()]),
            )
        }
    }
}

/// `"looking for fast peers"` → `"Looking for fast peers"`.
#[must_use]
pub fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// The bar (see the module doc).
#[derive(Clone, Debug, Default)]
pub struct SyncBar {
    stage: BarStage,
    /// When the stage was entered (the gates count from it).
    since_ms: i64,
    /// This round's steps; `None` between rounds (the pill then shows the
    /// plain height / target percent).
    steps: Option<ScanSteps>,
    /// The steps carry the Electrum step.
    fast_plan: bool,
    /// The round's highest total, 0..=1 (kept over a change of plan).
    fraction: f64,
    eta: SyncEta,
    /// What the estimate measures (the step, and whether it is the
    /// re-check): a change starts it over.
    eta_key: Option<(StepKind, bool)>,
    /// The fraction the estimate is fed: the total, or the re-check's own
    /// (the total stands still during a re-check).
    eta_fraction: f64,
    /// The height this re-check's estimate starts at, and its last one.
    recheck_span: Option<(u32, u32)>,
    /// The last line's numbers and when they last changed.
    moved: Option<(i64, (SyncPhase, u32, u32))>,
    /// A wallet catching up at most [`SHORT_CATCH_UP_BLOCKS`].
    short: bool,
    /// P6-X172: any scan (first scan, re-check, catch-up) with at most
    /// [`SHORT_CATCH_UP_BLOCKS`] left, or finishing up.
    near_end: bool,
    /// Core's process slots at the last update.
    ctx: ScanContext,
    /// A sync line landed since the last update.
    fresh: bool,
    /// The newest peer count (a sync line's or a peer report's).
    peers: u32,
    reduced_motion: bool,
    time_ms: Option<i64>,
}

impl SyncBar {
    /// A new wallet, a new scan: start over (the test seams stay).
    pub fn reset(&mut self) {
        *self = Self {
            peers: self.peers,
            reduced_motion: self.reduced_motion,
            time_ms: self.time_ms,
            ..Self::default()
        };
    }

    /// Forget the round's progress; the next line starts a new one.
    fn end_round(&mut self) {
        *self = Self {
            stage: self.stage,
            since_ms: self.since_ms,
            ctx: std::mem::take(&mut self.ctx),
            peers: self.peers,
            reduced_motion: self.reduced_motion,
            time_ms: self.time_ms,
            ..Self::default()
        };
    }

    fn enter(&mut self, stage: BarStage, now: i64) {
        self.stage = stage;
        self.since_ms = now;
    }

    /// Test seam: a fixed clock in Unix milliseconds (`None` = the real one).
    pub fn set_time_ms(&mut self, ms: Option<i64>) {
        self.time_ms = ms;
    }

    /// Reduced motion: no fade. (Slint 1.18.1 reports no such system
    /// setting, so the app leaves it off; the seam is for tests.)
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.reduced_motion = reduced;
    }

    /// A sync line or a peer report landed (the newest count wins).
    pub fn note(&mut self, sync: Option<&SyncProgress>, peers: Option<u32>) {
        if let Some(n) = peers {
            self.peers = n;
        }
        if let Some(s) = sync {
            self.peers = s.peers;
            self.fresh = true;
        }
    }

    fn now_ms(&self) -> i64 {
        self.time_ms.unwrap_or_else(unix_now_ms)
    }

    /// Run the bar: after every flush, and on the 200 ms tick while
    /// [`Self::active`]. `sync` is `None` while there is nothing to follow
    /// (no line yet, or a paused scan: its banner says so). `reads_synced`:
    /// the pill says "Synced" for this line (a routine new block at the tip).
    pub fn update(
        &mut self,
        sync: Option<&SyncProgress>,
        ctx: &ScanContext,
        state: Option<ScanState>,
        reads_synced: bool,
    ) {
        let now = self.now_ms();
        let fresh = std::mem::take(&mut self.fresh);
        self.ctx = ctx.clone();
        let Some(sync) = sync else {
            self.reset();
            return;
        };
        // A clock that steps back must not stretch a gate.
        self.since_ms = self.since_ms.min(now);
        let synced = bar_synced(sync, ctx, state);
        let wants = bar_wants(sync, ctx, state);
        match self.stage {
            BarStage::Hidden if synced => self.end_round(),
            BarStage::Hidden if wants => {
                self.end_round();
                self.enter(BarStage::Waiting, now);
            }
            // Behind again: the words go at once, and a bar that is needed
            // stays up with the new round's fill.
            BarStage::Done | BarStage::Fading if !synced && !reads_synced => {
                self.end_round();
                let next = if wants {
                    BarStage::Showing
                } else {
                    BarStage::Hidden
                };
                self.enter(next, now);
            }
            _ => {}
        }
        if !synced && !self.done() {
            self.progress(now, fresh, sync, ctx, state);
        }
        let held = now.saturating_sub(self.since_ms);
        match self.stage {
            BarStage::Waiting if !wants => self.enter(BarStage::Hidden, now),
            BarStage::Waiting if held >= SYNC_BAR_SHOW_MS => self.enter(BarStage::Showing, now),
            // Once shown, the bar stays until the wallet is synced (the last
            // 20 blocks, an offline spell and the last checks included).
            BarStage::Showing if synced => self.enter(BarStage::Done, now),
            BarStage::Done if held >= SYNC_BAR_DONE_MS => {
                let next = if self.reduced_motion {
                    BarStage::Hidden
                } else {
                    BarStage::Fading
                };
                self.enter(next, now);
            }
            BarStage::Fading if held >= SYNC_BAR_FADE_MS => self.enter(BarStage::Hidden, now),
            _ => {}
        }
    }

    /// Feed the steps and the estimate.
    fn progress(
        &mut self,
        now: i64,
        fresh: bool,
        sync: &SyncProgress,
        ctx: &ScanContext,
        state: Option<ScanState>,
    ) {
        let asking = ctx.fast == Some(FastRestoreStatus::Asking);
        if asking && !self.fast_plan {
            self.fast_plan = true;
            self.steps = None;
        }
        let steps = self
            .steps
            .get_or_insert_with(|| ScanSteps::new(self.fast_plan));
        // Core's "Scanning 0 of <tip>" before it knows the wallet's height is
        // not a scan height: taken as the scan's start, a catch-up of 1,400
        // blocks would begin at 95 %.
        if sync.phase != SyncPhase::Scanning || sync.height > 0 || asking || ctx.extension.is_some()
        {
            steps.update(sync, ctx);
        }
        self.fraction = self.fraction.max(steps.total());

        let recheck = state == Some(ScanState::Recheck);
        let key = (steps.current(), recheck);
        if self.eta_key != Some(key) {
            self.eta_key = Some(key);
            self.eta.reset();
            self.recheck_span = None;
        }
        let numbers = (sync.phase, sync.height, sync.target_height);
        if self.moved.is_none_or(|(_, n)| n != numbers) {
            self.moved = Some((now, numbers));
        }
        self.short = state == Some(ScanState::CatchUp)
            && !asking
            && ctx.extension.is_none_or(|(_, total)| total == 0)
            && matches!(sync.phase, SyncPhase::Scanning | SyncPhase::SteadyState)
            && sync.height > 0
            && sync.target_height.saturating_sub(sync.height) <= SHORT_CATCH_UP_BLOCKS;
        // P6-X172 (the owner, 12-02): the last stretch of any scan holds
        // "Less than a minute left" until the bar closes, standing still
        // included: a blank time there read as stuck. (v1.1: one estimate
        // for the whole process instead of one per step.)
        self.near_end = matches!(
            state,
            Some(ScanState::Initial | ScanState::Recheck | ScanState::CatchUp)
        ) && matches!(sync.phase, SyncPhase::Scanning | SyncPhase::SteadyState)
            && sync.height > 0
            && sync.target_height > 0
            && sync.target_height.saturating_sub(sync.height) <= SHORT_CATCH_UP_BLOCKS;
        self.eta_fraction = if recheck && sync.phase == SyncPhase::Scanning {
            // P6-X129: a lower height starts the estimate over. The re-check
            // is announced before its first line, so the line at hand here
            // may still be the main scan's last one (its top: no span, no
            // pace for the whole pass); a grown window repeats the range.
            let (from, last) = self
                .recheck_span
                .filter(|&(_, last)| sync.height >= last)
                .unwrap_or_else(|| {
                    if self.recheck_span.is_some() {
                        self.eta.reset();
                    }
                    (sync.height, sync.height)
                });
            self.recheck_span = Some((from, last.max(sync.height)));
            let span = sync.target_height.saturating_sub(from);
            if span == 0 {
                0.0
            } else {
                f64::from(sync.height.saturating_sub(from)) / f64::from(span)
            }
        } else {
            self.fraction
        };
        if fresh {
            self.eta.feed(now, self.eta_fraction);
        }
    }

    /// The tick has work: a gate runs, or the time left is on screen.
    #[must_use]
    pub fn active(&self) -> bool {
        self.stage != BarStage::Hidden
    }

    /// The bar takes its space.
    #[must_use]
    pub const fn space(&self) -> bool {
        matches!(
            self.stage,
            BarStage::Showing | BarStage::Done | BarStage::Fading
        )
    }

    /// "Fully synchronized" is on the bar (its fade included).
    #[must_use]
    pub const fn done(&self) -> bool {
        matches!(self.stage, BarStage::Done | BarStage::Fading)
    }

    /// The scan pass (2 and up) that ran at the last update.
    #[must_use]
    pub const fn pass(&self) -> Option<u32> {
        self.ctx.pass
    }

    /// The fade runs.
    #[must_use]
    pub const fn fading(&self) -> bool {
        matches!(self.stage, BarStage::Fading)
    }

    /// The fill, and the sync pill's percent. `None` between rounds.
    #[must_use]
    pub fn percent(&self) -> Option<u8> {
        if self.done() {
            return Some(100);
        }
        // 0..=1 by construction, so the cast is exact.
        self.steps
            .as_ref()
            .map(|_| (self.fraction * 100.0).round() as u8)
    }

    /// No peer, and the phase needs one (or Core says it is retrying).
    fn offline(&self, sync: &SyncProgress) -> bool {
        self.peers == 0
            && self.ctx.fast != Some(FastRestoreStatus::Asking)
            && (sync.last_error.is_some()
                || sync.next_retry_secs.is_some()
                || matches!(sync.phase, SyncPhase::Scanning | SyncPhase::SteadyState))
    }

    /// P6-X155: the bar's two texts: what is happening (above the bar) and
    /// the count (under it, left: "Block X of Y", or "" where nothing is
    /// counted). `recheck` is the re-check's own pair ([`super::home::recheck_lines`]:
    /// it lives here while the bar is up).
    #[must_use]
    pub fn lines(
        &self,
        sync: Option<&SyncProgress>,
        recheck: Option<(String, String)>,
    ) -> (String, String) {
        let Some(sync) = sync.filter(|_| !self.done()) else {
            return (String::new(), String::new());
        };
        let words = |w: String| (w, String::new());
        let of = |done: u64, total: u64| {
            crate::i18n::tr_args(
                "{} of {}",
                &[
                    format::group_digits(done).as_str(),
                    format::group_digits(total).as_str(),
                ],
            )
        };
        let (height, target) = (u64::from(sync.height), u64::from(sync.target_height));
        if self.offline(sync) {
            return words(crate::i18n::tr("Waiting for peers").into_owned());
        }
        if self.ctx.fast == Some(FastRestoreStatus::Asking) {
            // P6-X113: with the payments counted, once they are listed.
            return words(
                self.ctx
                    .checking_line()
                    .unwrap_or_else(|| crate::i18n::tr("Asking the Electrum servers").into_owned()),
            );
        }
        if let Some((done, total)) = self.ctx.extension.filter(|&(_, t)| t > 0) {
            return (
                crate::i18n::tr("Downloading headers").into_owned(),
                of(done, total),
            );
        }
        if let Some(pair) = recheck {
            return pair;
        }
        let count = block_count(sync);
        if let Some(step) = self.ctx.step_words(sync) {
            return (step, count);
        }
        match sync.phase {
            SyncPhase::Idle => words(crate::i18n::tr("Connecting").into_owned()),
            SyncPhase::Headers => words(crate::i18n::tr("Downloading headers").into_owned()),
            SyncPhase::Scanning if target == 0 => {
                words(crate::i18n::tr("Scanning blocks").into_owned())
            }
            SyncPhase::SteadyState if target <= height => {
                words(crate::i18n::tr("Finishing up").into_owned())
            }
            SyncPhase::Scanning | SyncPhase::SteadyState => {
                (crate::i18n::tr("Scanning blocks").into_owned(), count)
            }
        }
    }

    /// The line's right text ([`time_left_text`]); empty while offline.
    #[must_use]
    pub fn right(&self, sync: Option<&SyncProgress>) -> (String, String) {
        let Some(sync) = sync.filter(|s| !self.done() && !self.offline(s)) else {
            return (String::new(), String::new());
        };
        let now = self.now_ms();
        let times = format::time_settings();
        time_left_text(
            // P6-X172: no estimate in the last stretch → under a minute.
            self.secs_left(now, sync).or(self.near_end.then_some(30)),
            now.div_euclid(1000),
            &times.zone,
            times.hour24,
        )
    }

    /// The seconds left: the bar's own estimate, else Core's for this scan
    /// step. Only while blocks are being scanned: the pace of the steps
    /// before it says nothing about the scan they lead to.
    fn secs_left(&self, now: i64, sync: &SyncProgress) -> Option<u64> {
        let scanning = sync.phase == SyncPhase::Scanning
            && matches!(
                self.eta_key,
                Some((StepKind::Scan | StepKind::Finish, _) | (_, true))
            );
        let still = self.moved.map(|(at, _)| now.saturating_sub(at));
        let short = (self.short && still.is_some_and(|ms| ms < SHORT_STILL_MS)).then_some(30);
        if !scanning || still.is_none_or(|ms| ms >= STALL_MS) {
            return short;
        }
        self.eta
            .secs_left(now, self.eta_fraction)
            .or(sync.eta_secs)
            .or(short)
    }
}

/// Now, in Unix milliseconds (0 when the clock is broken).
#[must_use]
pub fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(height: u32, target: u32) -> SyncProgress {
        SyncProgress {
            phase: SyncPhase::Scanning,
            height,
            target_height: target,
            peers: 4,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }
    }

    /// One line at `t` ms, as the VM feeds it.
    fn at(bar: &mut SyncBar, t: i64, height: u32, state: ScanState) {
        let l = line(height, 1_400_000);
        bar.set_time_ms(Some(t));
        bar.note(Some(&l), None);
        bar.update(Some(&l), &ScanContext::default(), Some(state), false);
    }

    fn right(bar: &SyncBar, height: u32) -> String {
        bar.right(Some(&line(height, 1_400_000))).0
    }

    /// P6-X129: the spent-coin pass is announced while the bar still holds
    /// the main scan's last line. Its estimate must follow the pass itself
    /// (it had none to the end), and again when a grown
    /// window makes the pass repeat its range.
    #[test]
    fn x129_the_recheck_has_a_time_left() {
        let mut bar = SyncBar::default();
        let mut t = 0;
        for h in [0, 400_000, 800_000, 1_399_000] {
            at(&mut bar, t, h, ScanState::Initial);
            t += 5_000;
        }
        for _pass in 0..2 {
            // The old line under the new state.
            at(&mut bar, t, 1_399_000, ScanState::Recheck);
            for i in 1..=40 {
                t += 1_000;
                at(&mut bar, t, i * 10_000, ScanState::Recheck);
            }
            // 400,000 of 1,400,000 at 10,000 a second: 100 s are left.
            assert_eq!(right(&bar, 400_000), "About 2 min left");
        }
    }

    /// A day's catch-up says its time at once (it is done before the estimate
    /// has a pace); a longer one says nothing until there is one. P6-X172
    /// (the owner, 12-02): the last day's blocks of ANY scan (a first scan or
    /// a re-check near its end too) hold "Less than a minute left" until the
    /// bar closes, standing still included: a blank there read as stuck.
    #[test]
    fn a_short_catch_up_says_its_time_at_once() {
        let soon = "Less than a minute left";
        for (height, state, want) in [
            (1_399_280, ScanState::CatchUp, soon),
            (1_399_999, ScanState::CatchUp, soon),
            (1_399_279, ScanState::CatchUp, ""),
            (1_399_999, ScanState::Initial, soon),
            (1_399_999, ScanState::Recheck, soon),
            (1_400_000, ScanState::Initial, soon),
            (1_399_279, ScanState::Initial, ""),
        ] {
            let mut bar = SyncBar::default();
            at(&mut bar, 0, height, state);
            at(&mut bar, 1_500, height, state);
            assert_eq!(right(&bar, height), want, "{height} {state:?}");
            at(&mut bar, 20_000, height, state);
            assert_eq!(
                right(&bar, height),
                want,
                "standing still holds it: {height} {state:?}"
            );
        }
    }
}
