//! Gap-limit address scanning (spec 13: gap 50; a used address at index `i`
//! extends the scan window to `i + gap`).
//!
//! The scan window is tracked per chain (external/internal) per account and
//! is independent of the allocation counters in
//! [`crate::keys::derivation::AccountCounters`] — the window is how far a
//! sync pass must scan for *received* addresses, while the counters track
//! how many keys have been *created*.

/// Core's default gap limit (spec 13; matches Core's scan behaviour of
/// looking `50` unused addresses past the last known-used one).
pub const DEFAULT_GAP: u32 = 50;

/// P6-X62 (X17-R item 8): the wallet derives indices `0..MAX_DERIVATION_INDEX`
/// on each chain and never one further (2^20 = 1,048,576 addresses a chain).
///
/// A real wallet stays far below it: "New address" stops at 20 unused
/// addresses in a row, and each further index needs a payment or a send. A
/// stored counter or address row at or past it can only come from a changed
/// wallet file, and the callers refuse it as one (`WalletFileChanged` in
/// rl-core). Without the cap such a value made the watch set and the send key
/// map derive every address up to it: a hang, then out of memory, at open.
pub const MAX_DERIVATION_INDEX: u32 = 1 << 20;

/// Per-account gap state: which indices on each chain are known-used, and
/// the resulting scan window.
#[derive(Debug, Clone)]
pub struct GapPolicy {
    gap: u32,
    used_external: Vec<u32>,
    used_internal: Vec<u32>,
}

impl Default for GapPolicy {
    fn default() -> Self {
        Self {
            gap: DEFAULT_GAP,
            used_external: Vec::new(),
            used_internal: Vec::new(),
        }
    }
}

impl GapPolicy {
    /// Default policy: gap 50, no known-used addresses → windows 0..50.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Policy with an explicit gap (must be > 0).
    #[inline]
    pub fn with_gap(gap: u32) -> Result<Self, GapError> {
        if gap == 0 {
            return Err(GapError::ZeroGap);
        }
        Ok(Self {
            gap,
            ..Self::default()
        })
    }

    /// The configured gap limit.
    #[inline]
    pub fn gap(&self) -> u32 {
        self.gap
    }

    /// Record that an address at `index` on the given chain was used
    /// (received funds). Idempotent.
    #[inline]
    pub fn mark_used(&mut self, internal: bool, index: u32) {
        let used = if internal {
            &mut self.used_internal
        } else {
            &mut self.used_external
        };
        if !used.contains(&index) {
            used.push(index);
            used.sort_unstable();
        }
    }

    /// The largest known-used index on a chain, if any.
    #[inline]
    pub fn max_used(&self, internal: bool) -> Option<u32> {
        let used = if internal {
            &self.used_internal
        } else {
            &self.used_external
        };
        used.last().copied()
    }

    /// Next address index to scan up to (exclusive) on a chain:
    /// `max(gap, max_used + gap)`. With the default gap and a used index of
    /// 60 this is 110 (spec 13 / card truth).
    ///
    /// P6-X62: never past [`MAX_DERIVATION_INDEX`], the end of what the
    /// wallet derives (real wallets sit far below it, so their window is
    /// unchanged).
    #[inline]
    pub fn next_address_index(&self, internal: bool) -> u32 {
        let m = self.max_used(internal);
        let end = match m {
            Some(m) => m.saturating_add(self.gap),
            None => self.gap,
        };
        end.min(MAX_DERIVATION_INDEX)
    }

    /// The scan window on a chain: `0..next_address_index`.
    #[inline]
    pub fn window(&self, internal: bool) -> std::ops::Range<u32> {
        0..self.next_address_index(internal)
    }
}

use thiserror::Error;

/// Gap-policy construction errors (typed, per AGENTS rule 5).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum GapError {
    /// A gap limit of 0 would make the scan window empty.
    #[error("gap limit must be > 0")]
    ZeroGap,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_window_is_gap_50() {
        let p = GapPolicy::new();
        assert_eq!(p.gap(), 50);
        assert_eq!(p.next_address_index(false), 50);
        assert_eq!(p.next_address_index(true), 50);
        assert_eq!(p.window(false), 0..50);
    }

    #[test]
    fn used_index_60_extends_to_110() {
        // Card truth: use index 60 → window extends to 110.
        let mut p = GapPolicy::new();
        p.mark_used(false, 60);
        assert_eq!(p.next_address_index(false), 110);
        assert_eq!(p.window(false), 0..110);
    }

    #[test]
    fn chains_are_independent() {
        let mut p = GapPolicy::new();
        p.mark_used(false, 60);
        p.mark_used(true, 10);
        assert_eq!(p.next_address_index(false), 110);
        // 10 + 50 = 60 > 50
        assert_eq!(p.next_address_index(true), 60);
    }

    #[test]
    fn used_index_below_gap_extends_to_i_plus_gap() {
        // Card truth: a used address at index i extends the scan window to
        // i + 50 — even below the initial window (max(gap, i+gap)).
        let mut p = GapPolicy::new();
        assert_eq!(p.next_address_index(false), 50);
        p.mark_used(false, 7);
        assert_eq!(p.next_address_index(false), 57);
        assert_eq!(p.window(false), 0..57);
    }

    #[test]
    fn mark_used_is_idempotent_and_order_free() {
        let mut p = GapPolicy::new();
        p.mark_used(false, 42);
        p.mark_used(false, 3);
        p.mark_used(false, 42);
        assert_eq!(p.max_used(false), Some(42));
        assert_eq!(p.next_address_index(false), 92);
    }

    #[test]
    fn window_never_passes_the_derivation_cap() {
        // P6-X62: a used index near or past the cap (only a changed wallet
        // file can seed one) ends the window at the cap, not at
        // `index + gap` (or u32::MAX, which the watch set then derived up to).
        let mut p = GapPolicy::new();
        p.mark_used(false, MAX_DERIVATION_INDEX - 10);
        assert_eq!(p.window(false), 0..MAX_DERIVATION_INDEX);
        p.mark_used(true, u32::MAX - 1);
        assert_eq!(p.next_address_index(true), MAX_DERIVATION_INDEX);
        // Below the cap nothing changes: index + gap, as before.
        let mut q = GapPolicy::new();
        q.mark_used(false, MAX_DERIVATION_INDEX - DEFAULT_GAP - 1);
        assert_eq!(q.next_address_index(false), MAX_DERIVATION_INDEX - 1);
    }

    #[test]
    fn zero_gap_rejected() {
        assert_eq!(GapPolicy::with_gap(0).unwrap_err(), GapError::ZeroGap);
        assert!(GapPolicy::with_gap(30).is_ok());
    }
}
