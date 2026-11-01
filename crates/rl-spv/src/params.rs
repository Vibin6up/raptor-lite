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
//! [`MAINNET`] ships the embedded checkpoints and mainnet difficulty params
//! (P2-A2/P2-A3); [`REGTEST`] (P2-A5-1) carries the regtest consensus
//! constants from `CRegTestParams` (chainparams.cpp @ 458a069) so the sync
//! driver and `sync_probe` can verify a live regtest chain end-to-end.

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

/// ChainLock LLMQ parameters for one network (spec 09-llmq-finality §3.9;
/// PLAN §5.7 — card P3-A2-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainlockLlmq {
    /// `LLMQType` of the ChainLock quorum: mainnet 2 (`LLMQ_400_60`,
    /// `consensus.llmqTypeChainLocks`), regtest 100 (`LLMQ_5_60`).
    pub llmq_type: u8,
    /// `signingActiveQuorumCount` — how many active quorums of that type
    /// form the §3.9 signing pool (mainnet 4, regtest 2).
    pub signing_pool: usize,
}

/// Mainnet: LLMQ_400_60, pool 4 (chainparams.cpp @ 458a069).
pub const MAINNET_CHAINLOCK_LLMQ: ChainlockLlmq = ChainlockLlmq {
    llmq_type: 2,
    signing_pool: 4,
};

/// Regtest: LLMQ_5_60 (type 100), pool 2 (chainparams.cpp `CRegTestParams`).
pub const REGTEST_CHAINLOCK_LLMQ: ChainlockLlmq = ChainlockLlmq {
    llmq_type: 100,
    signing_pool: 2,
};

/// InstantSend LLMQ parameters for one network (spec 09-llmq-finality §3.9 —
/// card P3-A5-1; chainparams.cpp @ 458a069).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstantSendLlmq {
    /// `LLMQType` of the InstantSend quorum: mainnet 1 (`LLMQ_50_60`,
    /// `consensus.llmqTypeInstantSend`), regtest 100 (`LLMQ_5_60`).
    pub llmq_type: u8,
    /// `signingActiveQuorumCount` — how many active quorums of that type form
    /// the signing pool (mainnet 2, regtest 2).
    pub signing_pool: usize,
    /// `dkgInterval` — blocks per DKG interval (mainnet 30, regtest 30). Drives
    /// the isdlock sign-height rule and the two-pass quorum search offsets
    /// (`0` and `dkgInterval`).
    pub dkg_interval: u32,
}

/// Mainnet: LLMQ_50_60 (type 1), pool 2, dkgInterval 30
/// (chainparams.cpp `CMainParams::llmqs[LLMQ_50_60] = llmq3_60`).
pub const MAINNET_INSTANTSEND_LLMQ: InstantSendLlmq = InstantSendLlmq {
    llmq_type: 1,
    signing_pool: 2,
    dkg_interval: 30,
};

/// Regtest: LLMQ_5_60 (type 100), pool 2, dkgInterval 30
/// (chainparams.cpp `CRegTestParams::llmqs[LLMQ_5_60] = llmq_test`).
pub const REGTEST_INSTANTSEND_LLMQ: InstantSendLlmq = InstantSendLlmq {
    llmq_type: 100,
    signing_pool: 2,
    dkg_interval: 30,
};

impl NetworkParams {
    /// ChainLock LLMQ parameters for this network (spec 09 §3.9; card
    /// P3-A2-1).
    pub fn chainlock_llmq(&self) -> ChainlockLlmq {
        if self.name == "regtest" {
            REGTEST_CHAINLOCK_LLMQ
        } else {
            MAINNET_CHAINLOCK_LLMQ
        }
    }

    /// InstantSend LLMQ parameters for this network (spec 09 §3.9; card
    /// P3-A5-1).
    pub fn instant_send_llmq(&self) -> InstantSendLlmq {
        if self.name == "regtest" {
            REGTEST_INSTANTSEND_LLMQ
        } else {
            MAINNET_INSTANTSEND_LLMQ
        }
    }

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

/// Regtest parameters (P2-A5-1).
///
/// Consensus constants mirror `CRegTestParams` (chainparams.cpp @ 458a069):
/// `powLimit = ~uint256(0) >> 1` — compact form `0x207fffff`, the exact bits
/// every live regtest header carries (verified against the running node; the
/// card body's `0x1d7fffff` was a typo — see `docs/spec/ERRATA.md`).
/// `nMinimumDifficultyBlocks = 2000` with `fPowNoRetargeting = true`: below
/// height 2000 the required work is the pow limit (Core rule 1), and the
/// Bitcoin-style retarget is disabled entirely. No embedded checkpoints
/// exist for regtest (`newest_checkpoint_height = 0`) — the driver starts
/// from genesis via [`crate::sync::SyncMode::Base`].
pub const REGTEST: NetworkParams = NetworkParams {
    name: "regtest",
    pow: PowParams {
        pow_limit: 0x207f_ffff,
        // chainparams.cpp @ 458a069:
        //   "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        //   // ~uint256(0) >> 1
        pow_limit_target: [
            0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ],
        n_minimum_difficulty_blocks: 2000,
        n_pow_dgw_height: 60,
        dgw_blocks_avg: 60,
        n_pow_target_spacing: 120,
        n_pow_target_timespan: 24 * 60 * 60,
        f_pow_allow_min_difficulty_blocks: true,
        f_pow_no_retargeting: true,
    },
    // PLAN §5.13's policy constants are network-independent.
    finality_depth: 6,
    cl_live_window: 24,
    min_tip_peers: 3,
    tip_window: 720,
    sample: 32,
    newest_checkpoint_height: 0,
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

    #[test]
    fn regtest_table_matches_c_reg_test_params() {
        let p = REGTEST;
        assert_eq!(p.name, "regtest");
        assert_eq!(
            p.newest_checkpoint_height, 0,
            "no embedded regtest checkpoints"
        );
        // CRegTestParams (chainparams.cpp @ 458a069)
        assert_eq!(
            p.pow.pow_limit, 0x207f_ffff,
            "compact of ~uint256(0)>>1 (live regtest bits)"
        );
        assert_eq!(p.pow.pow_limit_target[0], 0x7f);
        assert!(p.pow.pow_limit_target[1..].iter().all(|&b| b == 0xff));
        assert_eq!(p.pow.n_minimum_difficulty_blocks, 2000);
        assert_eq!(p.pow.n_pow_dgw_height, 60);
        assert_eq!(p.pow.dgw_blocks_avg, 60);
        assert_eq!(p.pow.n_pow_target_spacing, 120);
        assert_eq!(p.pow.n_pow_target_timespan, 24 * 60 * 60);
        assert!(p.pow.f_pow_allow_min_difficulty_blocks);
        assert!(p.pow.f_pow_no_retargeting);
        // PLAN §5.13 policy constants
        assert_eq!(p.min_tip_peers, 3);
        assert_eq!(p.tip_window, 720);
    }
}
