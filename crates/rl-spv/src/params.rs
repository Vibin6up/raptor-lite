//! Per-network policy parameters (PLAN §5.13 — card P2-A4).
//!
//! One table per network: the PoW verification policy constants from
//! PLAN §5.5/§5.13 together with that network's difficulty parameters
//! (P2-A3 [`PowParams`]) and the newest embedded checkpoint height
//! (P2-A2), which splits pre-/post-checkpoint coverage in the policy
//! engine ([`pow::verify`](crate::pow::verify)).
//!
//! PLAN §5.13 requires these constants to live in `rl-spv::params`;
//! P2-A5-1 reads [`NetworkParams::min_tip_peers`] from here.
//!
//! Only mainnet ships both embedded checkpoints and difficulty params
//! (P2-A3), so only [`MAINNET`] is defined here; the testnet/regtest
//! tables follow the same shape once their `PowParams` land.

use crate::pow::PowParams;
use crate::store::checkpoints::{self, Checkpoint};

/// Verification policy and consensus parameters for one network
/// (PLAN §5.5/§5.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkParams {
    /// Network name (e.g. `"mainnet"`).
    pub name: &'static str,
    /// Difficulty parameters feeding the PoW policy engine (P2-A3).
    pub pow: PowParams,
    /// `FINALITY_DEPTH` — blocks below the tip that remain
    /// non-finalized (PLAN §5.13).
    pub finality_depth: u32,
    /// `CL_LIVE_WINDOW` — ChainLock live window in blocks (PLAN §5.13).
    pub cl_live_window: u32,
    /// `MIN_TIP_PEERS` — independent peers that must agree on the tip
    /// before it is accepted (PLAN §5.13; read by P2-A5-1).
    pub min_tip_peers: u32,
    /// `TIP_WINDOW` — count of most recent headers (≈ 1 day) that are
    /// always fully PoW-verified *synchronously* (PLAN §5.5).
    pub tip_window: u64,
    /// `SAMPLE` — denominator of ADR-0002's documented restore-pass
    /// sampling optimization (1/32). **Dormant**: PLAN §5.5 verifies
    /// *everything* in the background; this value stays dormant until
    /// ADR-0002's re-measure clause triggers.
    pub sample: u32,
    /// Height of the newest embedded checkpoint for this network.
    /// Headers *below* this height are pre-checkpoint (linkage + the
    /// DGW nBits check only at the gate; full PoW happens once, at
    /// gen-checkpoints build time — P2-A5-2).
    pub newest_checkpoint_height: u64,
}

impl NetworkParams {
    /// Highest height in an embedded checkpoint table.
    const fn newest_checkpoint(table: &[Checkpoint]) -> u64 {
        let mut newest = 0u64;
        let mut i = 0usize;
        while i < table.len() {
            if table[i].height > newest {
                newest = table[i].height;
            }
            i += 1;
        }
        newest
    }
}

/// Mainnet parameters.
///
/// `newest_checkpoint_height` is derived from P2-A2's embedded table
/// (`store::checkpoints::MAINNET`, newest entry 1,352,257) rather than
/// hardcoded, so the two never drift.
pub const MAINNET: NetworkParams = NetworkParams {
    name: "mainnet",
    pow: PowParams::MAINNET,
    finality_depth: 6,
    cl_live_window: 24,
    min_tip_peers: 3,
    tip_window: 720,
    sample: 32,
    newest_checkpoint_height: NetworkParams::newest_checkpoint(checkpoints::MAINNET),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mainnet_table_matches_plan_5_13() {
        let p = MAINNET;
        assert_eq!(p.name, "mainnet");
        assert_eq!(p.finality_depth, 6, "FINALITY_DEPTH");
        assert_eq!(p.cl_live_window, 24, "CL_LIVE_WINDOW");
        assert_eq!(p.min_tip_peers, 3, "MIN_TIP_PEERS");
        assert_eq!(p.tip_window, 720, "TIP_WINDOW");
        assert_eq!(p.sample, 32, "SAMPLE");
        assert_eq!(
            p.newest_checkpoint_height, 1_352_257,
            "newest embedded checkpoint"
        );
        assert_eq!(p.pow, PowParams::MAINNET);
    }
}
