//! PoW math and policy for Raptoreum (PLAN §4.2, cards P2-A3/P2-A4).
//!
//! The **pure difficulty engine** ([`difficulty`]) ports Raptoreum Core's
//! `GetNextWorkRequired` / `DarkGravityWave` / `CalculateNextWorkRequired`
//! (`src/pow.cpp`, develop@458a069) as a function of header metadata and
//! consensus parameters, with no storage, networking, or policy.
//!
//! The **policy engine** (P2-A4) layers PLAN §5.5 on top: [`verify`]
//! enforces the bad-diffbits rule on every header (pre- and post-checkpoint,
//! before any GhostRider gate), runs full GhostRider PoW synchronously for
//! the last `TIP_WINDOW` headers and every new header, and defers every
//! other post-checkpoint header to the background audit pool ([`pool`]) —
//! all of them, newest first, no sampling (ADR-0002's `SAMPLE = 1/32` stays
//! dormant until its re-measure clause triggers).
//!
//! Mainnet behaviour: heights below `nPowDGWHeight` (60) carry the tip's
//! `nBits` verbatim (Bitcoin-style, no retarget boundary is reachable at
//! those heights), height 60 returns `powLimit` (the DGW guard), and height
//! ≥ 61 uses DGW v3 — a 60-block running-average target scaled by the
//! clamped actual timespan. See [`difficulty::next_work_required`].
//!
//! Byte order (AGENTS.md rule 7): compact targets expand to **big-endian**
//! 32-byte targets via `rl_primitives::block::target_from_bits`; 256-bit
//! hashes are stored in wire (little-endian) order and must be reversed
//! before value comparison (the P0-07 SML gotcha).

/// Difficulty engine: `GetNextWorkRequired` port (DGW v3 + BTC-style carry).
pub mod difficulty;
/// Background verification pool — "audit mode" (P2-A4).
pub mod pool;
/// PoW verification policy engine — PLAN §5.5 (P2-A4).
pub mod verify;

pub use difficulty::next_work_required;
pub use pool::{
    AuditItem, AuditPool, AuditedItem, BatchOutcome, ItemResult, PoolBuildError, pool_size,
    tip_threads_for, tip_window_threads,
};
pub use verify::{
    AuditFailure, AuditOutcome, HeaderClass, PeerBanHook, PolicyEngine, PolicyError, PowHasher,
    PowPolicy, SyncBatchItem, SyncContext, header_bytes, pow_within_target,
};

use rl_primitives::block::target_from_bits;

/// One header's difficulty-engine inputs (height, nTime, nBits).
///
/// Lightweight by design: the chain store (P2-A2) materializes these from
/// its `Node`s, and the policy engine (P2-A4) feeds slices of them to
/// [`difficulty::next_work_required`]. P2-A2's `chain::Node` intentionally
/// stays untouched — it is a storage record, not a difficulty input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderMeta {
    /// Block height.
    pub height: u64,
    /// Unix time (nTime), seconds.
    pub time: u32,
    /// Compact target (nBits) the block was mined at.
    pub bits: u32,
}

/// Consensus parameters the difficulty engine reads — a mirror of the
/// `Consensus::Params` fields used by Core's `src/pow.cpp` @ 458a069.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowParams {
    /// `powLimit` in compact form (mainnet `0x2000ffff`).
    pub pow_limit: u32,
    /// `powLimit` as a 32-byte **big-endian** target — the
    /// `consensus.powLimit` uint256 from chainparams.cpp (mainnet
    /// `2^248 - 1`). Core caps new targets at this *value*, not at
    /// `SetCompact(pow_limit)` (`0xffff << 232`): the two differ by
    /// `2^232 - 1`, and `GetCompact(pow_limit_target)` round-trips back to
    /// `pow_limit`.
    pub pow_limit_target: [u8; 32],
    /// `nMinimumDifficultyBlocks` — the min-difficulty prefix length
    /// ("devnets only" per Core; 0 on mainnet, so the rule never fires).
    pub n_minimum_difficulty_blocks: u64,
    /// `nPowDGWHeight` — first block height computed by DGW (mainnet 60).
    pub n_pow_dgw_height: u64,
    /// `DGWBlocksAvg` — the DGW averaging window in blocks (mainnet 60).
    pub dgw_blocks_avg: u64,
    /// `nPowTargetSpacing` (seconds; mainnet 120).
    pub n_pow_target_spacing: i64,
    /// `nPowTargetTimespan` (seconds; mainnet 86400). Used by the
    /// Bitcoin-style retarget clamp only; DGW uses
    /// `dgw_blocks_avg * n_pow_target_spacing` (7200), matching Core.
    pub n_pow_target_timespan: i64,
    /// `fPowAllowMinDifficultyBlocks` (false on mainnet).
    pub f_pow_allow_min_difficulty_blocks: bool,
    /// `fPowNoRetargeting` (false on mainnet).
    pub f_pow_no_retargeting: bool,
}

impl PowParams {
    /// Mainnet parameters (Raptoreum Core `CMainParams`, chainparams.cpp
    /// @ 458a069, cross-checked against `test-vectors/dgw/*/params`).
    pub const MAINNET: Self = Self {
        pow_limit: 0x2000_ffff,
        // chainparams.cpp @ 458a069:
        //   "00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        //   // ~uint256(0) >> 20
        pow_limit_target: [
            0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ],
        n_minimum_difficulty_blocks: 0,
        n_pow_dgw_height: 60,
        dgw_blocks_avg: 60,
        n_pow_target_spacing: 120,
        n_pow_target_timespan: 24 * 60 * 60,
        f_pow_allow_min_difficulty_blocks: false,
        f_pow_no_retargeting: false,
    };

    /// `DifficultyAdjustmentInterval()` — `nPowTargetTimespan /
    /// nPowTargetSpacing` (720 on mainnet).
    pub fn difficulty_adjustment_interval(&self) -> u64 {
        (self.n_pow_target_timespan / self.n_pow_target_spacing) as u64
    }
}

/// A compact difficulty target (nBits): top byte exponent, low 23 bits
/// mantissa — Raptoreum's Dash-lineage 23-bit mask (see
/// `rl_primitives::block::target_from_bits` and `docs/spec/ERRATA.md` for
/// the divergence from vanilla Bitcoin's 24-bit mask).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactTarget(pub u32);

impl CompactTarget {
    /// Wrap a raw nBits value.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// The raw nBits value.
    pub const fn as_bits(self) -> u32 {
        self.0
    }

    /// Expanded 32-byte **big-endian** target (Core `SetCompact` value —
    /// identical to `rl_primitives::block::target_from_bits`).
    pub fn to_target_bytes(self) -> [u8; 32] {
        target_from_bits(self.0)
    }
}

impl core::fmt::Display for CompactTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "0x{:08x}", self.0)
    }
}
