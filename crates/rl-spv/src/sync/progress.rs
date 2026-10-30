//! Sync progress reporting (P2-A5-1).
//!
//! `SyncProgress` is owned by `rl-spv`; `rl-core` maps it to the frozen
//! `Event::Sync` in P3-B4 — do not add fields without checking that mapping.

/// Sync phase (the sequence a wallet walks through).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPhase {
    /// No headers yet: a cold start has just been seeded from the newest
    /// embedded checkpoint.
    ColdStart,
    /// Downloading header segments from peers.
    HeaderSync,
    /// Segments landed; the background audit pool is being drained (PLAN §5.5).
    AuditDrain,
    /// Tip agreement reached (§5.13) and we are at the agreed tip.
    Synced,
}

/// Snapshot of sync state. `height` is monotonic non-decreasing.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncProgress {
    /// Current phase.
    pub phase: SyncPhase,
    /// Highest committed header height (monotonic).
    pub height: u64,
    /// Network target height (most-work announced tip).
    pub target: u64,
    /// Handshaked peers participating in this sync.
    pub peers: usize,
    /// Estimated seconds until target (from recent header rate); `None` when
    /// the rate is unknown or zero.
    pub eta: Option<u64>,
    /// Number of real phase transitions recorded since construction.
    pub phase_events: u64,
}

impl SyncProgress {
    /// New progress at `height`, targeting `target`, with `peers` connected.
    pub fn new(height: u64, target: u64, peers: usize) -> Self {
        Self {
            phase: SyncPhase::HeaderSync,
            height,
            target,
            peers,
            eta: None,
            phase_events: 0,
        }
    }

    /// Record a newly committed height. Monotonic: lower values are ignored
    /// and return `false` (a restart must never move the height backwards).
    pub fn advance(&mut self, height: u64) -> bool {
        if height <= self.height {
            return false;
        }
        self.height = height;
        true
    }

    /// Set the network target (peers may announce higher tips over time).
    pub fn set_target(&mut self, target: u64) {
        self.target = target;
    }

    /// Set the number of participating peers.
    pub fn set_peers(&mut self, peers: usize) {
        self.peers = peers;
    }

    /// Update the ETA from a header rate (headers per second). `rate <= 0`
    /// clears the estimate.
    pub fn update_eta(&mut self, rate: f64) {
        if rate <= 0.0 {
            self.eta = None;
            return;
        }
        let remaining = self.target.saturating_sub(self.height) as f64;
        self.eta = Some((remaining / rate).ceil() as u64);
    }

    /// Move to `phase`. Counts a `phase_events` increment only when the phase
    /// actually changes. Returns whether a transition happened.
    pub fn transition_to(&mut self, phase: SyncPhase) -> bool {
        if self.phase == phase {
            return false;
        }
        self.phase = phase;
        self.phase_events += 1;
        true
    }

    /// Blocks still to download (0 when caught up).
    pub fn remaining(&self) -> u64 {
        self.target.saturating_sub(self.height)
    }

    /// True once the driver declares synced (tip agreement met and caught up).
    pub fn is_synced(&self) -> bool {
        self.phase == SyncPhase::Synced
    }
}
