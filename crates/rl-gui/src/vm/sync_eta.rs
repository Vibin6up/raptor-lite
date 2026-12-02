//! The sync bar's time-left estimate (P6-X110, owner decision 11-29): a pure
//! struct fed `(now_ms, fraction)` per sync line. The rate comes from the last
//! 60 s (at least 20 s and two points); one update moves the time left by at
//! most 20 % (a reset starts over). P6-X166 (the owner, 12-02, rc3l: a stretch
//! of full blocks made the estimate vanish, then come back at ~100 h): the pace
//! changes only when the fraction moves, so a slowdown or a stall keeps the
//! last estimate on the line; after a gap the flat repeats leave the window and
//! the kept pace carries on (20 % per update); only 10 min without progress
//! means "no estimate". The clock is the caller's, and may stand still or step
//! back.

use std::collections::VecDeque;

/// The estimate's sliding window: samples older than this are dropped.
pub const WINDOW_MS: i64 = 60_000;

/// The youngest window that carries a rate: the span between its ends. (At
/// 10 s a mainnet scan first said 3 h 37 min, then 37 min, P6-X111-f1.)
pub const MIN_SPAN_MS: i64 = 20_000;

/// No fraction progress for this long: no time left again (and the rate is
/// cleared, so the movement after it starts a new estimate). P6-X166: 10 min,
/// up from 90 s; a shorter stall keeps the last estimate on the line.
pub const STALL_MS: i64 = 600_000;

/// Progress after at least this long without any drops the flat repeats fed
/// during the gap from the window (P6-X166): with them, the window's rate is
/// diluted by the stretch and the line jumps to a wild number (rc3l: ~100 h,
/// then falling to 5 h).
pub const RESUME_GAP_MS: i64 = MIN_SPAN_MS;

/// One update moves the time left by at most this fraction (a reset or a
/// stall clears the rate first).
const MAX_JUMP: f64 = 0.2;

/// The window's sample cap (a feed cadence finer than this never matters).
const MAX_POINTS: usize = 512;

/// One window sample: the wall-clock millisecond and the total fraction.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    t: i64,
    f: f64,
}

/// The estimate. [`SyncEta::secs_left`] is `None` while there is no rate (a
/// young or flat window, a stall).
#[derive(Clone, Debug)]
pub struct SyncEta {
    /// The sliding window, oldest first.
    window: VecDeque<Point>,
    /// The smoothed rate — fraction of the whole per second.
    rate: Option<f64>,
    /// The last feed whose fraction was a new high-water mark (the stall
    /// rule counts from it).
    last_progress_ms: Option<i64>,
    /// The highest fraction seen (progress means strictly above it).
    highest_fraction: f64,
}

impl Default for SyncEta {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncEta {
    /// An empty estimate (nothing measured yet).
    #[must_use]
    pub fn new() -> Self {
        Self {
            window: VecDeque::new(),
            rate: None,
            last_progress_ms: None,
            highest_fraction: 0.0,
        }
    }

    /// Start over (a phase change: the old pace must not smooth into the new).
    pub fn reset(&mut self) {
        self.window.clear();
        self.rate = None;
        self.last_progress_ms = None;
        self.highest_fraction = 0.0;
    }

    /// One feed from the VM: the wall clock in milliseconds and the total
    /// fraction (0..=1; the VM's steps never move it backwards).
    pub fn feed(&mut self, now_ms: i64, fraction: f64) {
        if fraction.is_nan() {
            return;
        }
        let f = fraction.clamp(0.0, 1.0);

        // The clock stepped back: the window's times mean nothing now.
        if self.window.back().is_some_and(|p| p.t > now_ms) {
            self.reset();
        }

        // How long since the last progress (none before the first).
        let gap = self
            .last_progress_ms
            .map(|last| now_ms.saturating_sub(last));
        // A stall clears the rate first: the movement after it is a new
        // phase of work, not an outlier on the old rate.
        if gap.is_some_and(|g| g >= STALL_MS) {
            self.rate = None;
        }

        // Progress = strictly above the high-water mark (a re-feed at the
        // same fraction is not progress; the steps make decreases
        // impossible anyway).
        let progress = f > self.highest_fraction;
        if progress {
            // P6-X166: after a gap the flat repeats fed during it leave the
            // window (the samples up to the last progress stay), so the
            // stretch cannot dilute the pace into a wild number.
            if let Some(last) = self.last_progress_ms
                && gap.is_some_and(|g| g >= RESUME_GAP_MS)
            {
                self.window.retain(|p| p.t <= last);
            }
            self.last_progress_ms = Some(now_ms);
            self.highest_fraction = f;
        }

        // Drop samples outside the window, then take this one in.
        while let Some(&oldest) = self.window.front()
            && now_ms.saturating_sub(oldest.t) > WINDOW_MS
        {
            self.window.pop_front();
        }
        self.window.push_back(Point { t: now_ms, f });
        while self.window.len() > MAX_POINTS {
            self.window.pop_front();
        }

        // The window's rate, once it is old enough and has two points. P6-X166:
        // only progress moves the pace; a re-feed, a young window or a flat
        // one keeps the pace there is (none at the start, after a reset or
        // after a full stall).
        if progress
            && let (Some(first), Some(last)) = (self.window.front(), self.window.back())
            && last.t.saturating_sub(first.t) >= MIN_SPAN_MS
            && last.f > first.f
        {
            let span_secs = last.t.saturating_sub(first.t) as f64 / 1000.0;
            let raw = (last.f - first.f) / span_secs;
            self.rate = Some(clamp_jump(self.rate, raw));
        }
    }

    /// The remaining seconds at `fraction`, or `None` (still estimating, a
    /// flat window, or a stall — the line says nothing).
    /// `now_ms` is the same clock as the feeds.
    #[must_use]
    pub fn secs_left(&self, now_ms: i64, fraction: f64) -> Option<u64> {
        let f = fraction.clamp(0.0, 1.0);
        if f >= 1.0 {
            return Some(0);
        }
        // Positive: `feed` only stores the rate of a rising window.
        let rate = self.rate.filter(|r| *r > 0.0)?;
        // The stall rule at read time too: a feed that moved nothing for
        // 10 min (STALL_MS) keeps the estimate out of the line.
        if let Some(last) = self.last_progress_ms
            && now_ms.saturating_sub(last) >= STALL_MS
        {
            return None;
        }
        Some(((1.0 - f) / rate).round() as u64)
    }
}

/// The smoothing step, in time left (1 / rate): at most [`MAX_JUMP`] longer or
/// shorter than before. Without an old rate the raw pace stands.
fn clamp_jump(prev: Option<f64>, raw: f64) -> f64 {
    match prev {
        Some(p) => raw.min(p / (1.0 - MAX_JUMP)).max(p / (1.0 + MAX_JUMP)),
        None => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A feed cadence helper: every `step` ms, moving the fraction by `df`.
    fn drive(eta: &mut SyncEta, start_ms: i64, end_ms: i64, step: i64, start_f: f64, df: f64) {
        let mut t = start_ms;
        let mut f = start_f;
        while t < end_ms {
            eta.feed(t, f);
            t += step;
            f += df;
        }
        eta.feed(t, f);
    }

    #[test]
    fn steady_rate_gives_a_stable_estimate() {
        let mut eta = SyncEta::new();
        // 0 → 0.2 over 20 s at 1 Hz: a pace of 0.01 fraction/s.
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        let at = eta.secs_left(20_000, 0.2);
        assert_eq!(at, Some(80), "the remaining 0.8 at 0.01/s is 80 s");
        // A little more progress: the estimate stays put (within a tick).
        eta.feed(21_000, 0.21);
        let after = eta.secs_left(21_000, 0.21);
        assert_eq!(
            after,
            Some(79),
            "one step of progress shortens it by a step"
        );
    }

    #[test]
    fn under_twenty_seconds_of_span_is_estimating() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 15_000, 1_000, 0.0, 0.01);
        assert_eq!(
            eta.secs_left(15_000, 0.15),
            None,
            "15 s of span is not a window yet"
        );
        drive(&mut eta, 16_000, 19_000, 1_000, 0.16, 0.01);
        assert_eq!(eta.secs_left(19_000, 0.19), None, "nor is 19 s");
        eta.feed(20_000, 0.2);
        assert_eq!(eta.secs_left(20_000, 0.2), Some(80), "20 s is");
    }

    #[test]
    fn slowdown_moves_the_estimate_at_most_twenty_percent() {
        let mut eta = SyncEta::new();
        // A fast phase: 0.01/s over 20 s (0 → 0.2).
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        let before = eta.secs_left(20_000, 0.2).expect("a rate by now");
        // A four-times slower feed: the rate may drop at most 20 % on this
        // update, so the estimate may GROW at most a bounded step.
        eta.feed(21_000, 0.2025);
        let after = eta.secs_left(21_000, 0.2025).expect("still a rate");
        assert!(
            after <= before + before.div_euclid(5) + 1,
            "slowdown {before} -> {after} stays within the smoothed bound"
        );
        // A leap forward: at most 20 % shorter per update, too.
        eta.feed(22_000, 0.9);
        let leap = eta.secs_left(22_000, 0.2025).expect("still a rate");
        assert!(
            leap + 1 >= after - after.div_euclid(5),
            "jump {after} -> {leap} stays within the smoothed bound"
        );
    }

    /// A clock that stands still, steps back or leaps, and a fraction that
    /// sticks, drops or is not a number: no panic, no division by zero, and
    /// an estimate again once time runs forward.
    #[test]
    fn a_bad_clock_or_fraction_never_panics_and_recovers() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 100_000, 120_000, 1_000, 0.0, 0.01);
        assert!(eta.secs_left(120_000, 0.2).is_some());
        // Back an hour: the window starts over, no estimate for now.
        eta.feed(-3_480_000, 0.21);
        assert_eq!(eta.secs_left(-3_480_000, 0.21), None);
        drive(&mut eta, -3_479_000, -3_460_000, 1_000, 0.22, 0.01);
        assert!(
            eta.secs_left(-3_460_000, 0.4).is_some(),
            "an estimate again 20 s later, not an hour later"
        );
        // Stands still: all the points at one instant.
        let mut still = SyncEta::new();
        for i in 0..600 {
            still.feed(5_000, f64::from(i) / 1_000.0);
        }
        assert_eq!(still.secs_left(5_000, 0.6), None);
        // The ends of the range, a dropping fraction, NaN.
        let mut wild = SyncEta::new();
        for t in [i64::MIN, 0, i64::MAX, i64::MIN, i64::MAX] {
            for f in [0.5, f64::NAN, 0.1, f64::INFINITY, -1.0, f64::NEG_INFINITY] {
                wild.feed(t, f);
                let _ = wild.secs_left(t, f);
                let _ = wild.secs_left(i64::MIN, f);
                let _ = wild.secs_left(i64::MAX, f);
            }
        }
        // A rate too small for the seconds to mean anything: no panic.
        let mut slow = SyncEta::new();
        slow.feed(0, 0.0);
        slow.feed(50_000, f64::MIN_POSITIVE);
        let _ = slow.secs_left(50_000, 0.0);
    }

    /// P6-X166: a stall keeps the last estimate on the line (it used to go
    /// blank after 90 s); only `STALL_MS` (10 min) without progress clears it.
    #[test]
    fn a_stall_keeps_the_last_estimate_until_ten_minutes() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        let before = eta.secs_left(20_000, 0.2);
        assert_eq!(before, Some(80));
        // No progress for 91 s (same fraction, kept feeding the clock): the
        // re-feeds move nothing.
        for t in (21_000..=111_000).step_by(1_000) {
            eta.feed(t, 0.2);
            assert_eq!(eta.secs_left(t, 0.2), before, "at {t}");
        }
        // Ten minutes without progress: no estimate.
        for t in (112_000..20_000 + STALL_MS).step_by(1_000) {
            eta.feed(t, 0.2);
        }
        assert_eq!(eta.secs_left(20_000 + STALL_MS - 1_000, 0.2), before);
        eta.feed(20_000 + STALL_MS, 0.2);
        assert_eq!(
            eta.secs_left(20_000 + STALL_MS, 0.2),
            None,
            "10 min without progress is estimating again"
        );
    }

    /// P6-X166, the rc3l case: after a stall shorter than `STALL_MS` the pace
    /// carries on from before it. The flat repeats leave the window, so the
    /// line never jumps to a diluted number (it read ~100 h on mainnet).
    #[test]
    fn progress_after_a_stall_carries_the_old_pace_on() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        assert_eq!(eta.secs_left(20_000, 0.2), Some(80));
        for t in (21_000..=111_000).step_by(1_000) {
            eta.feed(t, 0.2);
        }
        // Movement resumes at the old pace: the estimate follows it at once.
        let mut f = 0.21;
        for t in (112_000..=122_000).step_by(1_000) {
            eta.feed(t, f);
            let left = eta.secs_left(t, f).expect("never blank");
            assert!(left <= 80, "never a wild number: {left} s at {t}");
            f += 0.01;
        }
        assert_eq!(eta.secs_left(122_000, 0.31), Some(69), "0.69 at 0.01/s");
        // A slower pace after the stall moves the line at most 20 % per update.
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        for t in (21_000..=111_000).step_by(1_000) {
            eta.feed(t, 0.2);
        }
        let mut prev = eta.secs_left(111_000, 0.2).expect("kept") as f64;
        let mut f = 0.2;
        for t in (112_000..=160_000).step_by(4_000) {
            f += 0.004; // a tenth of the old pace
            eta.feed(t, f);
            let left = eta.secs_left(t, f).expect("never blank") as f64;
            assert!(left <= prev * 1.25 + 1.0, "{left} after {prev} at {t}");
            prev = left;
        }
    }

    /// After a full stall (`STALL_MS`) the pace starts over: the next phase is
    /// new work, so its own pace stands, not a clamped step off the old one.
    #[test]
    fn after_ten_minutes_the_pace_starts_over() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        let t0 = 20_000 + STALL_MS;
        drive(&mut eta, t0, t0 + 25_000, 1_000, 0.201, 0.0005);
        let left = eta.secs_left(t0 + 25_000, 0.2135).expect("a new pace");
        assert!(left > 1_000, "the new, slow pace stands as-is: {left} s");
    }

    #[test]
    fn a_phase_change_forgets_the_pace() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        assert!(eta.secs_left(20_000, 0.2).is_some());
        eta.reset();
        assert_eq!(eta.secs_left(20_000, 0.2), None, "reset = estimating");
        // One point in: still estimating (the window starts over).
        eta.feed(21_000, 0.21);
        assert_eq!(eta.secs_left(21_000, 0.21), None);
    }

    #[test]
    fn a_reset_rate_is_not_clamped_to_the_old_one() {
        let mut eta = SyncEta::new();
        // A slow phase first (0.001/s).
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.001);
        let slow = eta.secs_left(20_000, 0.02).expect("slow rate");
        eta.reset();
        // A fast phase after the reset adopts its pace immediately (the
        // exception to the 20 % rule), not a clamped step off the old one.
        drive(&mut eta, 20_000, 40_000, 1_000, 0.02, 0.04);
        let fast = eta.secs_left(40_000, 0.82).expect("fast rate");
        assert!(
            fast < slow,
            "the new phase's pace is used as-is ({fast} < {slow})"
        );
    }

    #[test]
    fn a_full_fraction_is_zero_left() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.05);
        assert_eq!(eta.secs_left(20_000, 1.0), Some(0), "done is done");
    }

    #[test]
    fn a_flat_window_keeps_the_last_pace() {
        let mut eta = SyncEta::new();
        drive(&mut eta, 0, 20_000, 1_000, 0.0, 0.01);
        assert!(eta.secs_left(20_000, 0.2).is_some());
        // The window slides past the progress: after 61 s the samples left
        // are all at the same fraction.
        for t in (21_000..=81_000).step_by(1_000) {
            eta.feed(t, 0.2);
        }
        // P6-X166: the re-feeds move nothing, so the last pace stands (it used
        // to go back to estimating here).
        assert_eq!(eta.secs_left(81_000, 0.2), Some(80));
    }

    #[test]
    fn the_fraction_is_clamped_never_negative_never_over_one() {
        let mut eta = SyncEta::new();
        eta.feed(0, 1.5);
        eta.feed(20_000, 2.0);
        // 1.0 by clamp: zero left.
        assert_eq!(eta.secs_left(20_000, 1.5), Some(0));
        let mut neg = SyncEta::new();
        neg.feed(0, -0.5);
        neg.feed(20_000, -0.25);
        // Negative clamps to zero: a flat window carries no pace — estimating.
        assert_eq!(neg.secs_left(20_000, -0.5), None);
    }
}
