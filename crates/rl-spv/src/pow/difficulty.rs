//! Port of Raptoreum Core's `GetNextWorkRequired` (src/pow.cpp @ 458a069).
//!
//! Line-for-line semantics:
//! 1. Min-difficulty prefix — `height < nMinimumDifficultyBlocks` ⇒
//!    `powLimit` (devnets only; mainnet value is 0, so it never fires).
//! 2. Below `nPowDGWHeight`: `CalculateNextWorkRequired` — Bitcoin-style
//!    retarget on interval boundaries; off-boundary, the tip's `nBits` is
//!    carried verbatim (or min-difficulty walk-back when
//!    `fPowAllowMinDifficultyBlocks`). Unreachable on mainnet below the
//!    onset (60 < 720), ported for faithfulness.
//! 3. `nPowDGWHeight` and above: `DarkGravityWave` — 60-block running
//!    average target scaled by the clamped actual timespan.
//!
//! All multi-precision math is `ruint` (no `num-bigint`, per PLAN §1.4):
//! 512-bit for the DGW product (Core uses `arith_uint512` — the cap is
//! applied to the full product **before** any 256-bit trim), 256-bit for
//! the Bitcoin path (Core's `arith_uint256`, whose multiply wraps mod
//! 2^256 — reproduced here with wrapping `*`).
//!
//! Fail-closed: an incomplete window, a missing boundary header, or any
//! degenerate intermediate returns `powLimit`, exactly as Core does for
//! its null-pointer / zero cases.

use crate::pow::{CompactTarget, HeaderMeta, PowParams};
use crate::store::error::U256;
use rl_primitives::block::target_from_bits;

/// 512-bit accumulator (Core: `arith_uint512`).
type U512 = ruint::Uint<512, 8>;

/// Compute the required work for the block after `last`.
///
/// Contract (P2-A3): `last` holds up to the 61 most recent headers,
/// oldest first, **tip last**. With a full window at height ≥ 61 the
/// result is deterministic; with an incomplete prefix it fails closed to
/// `powLimit` (Core's `!pindexLast` / `pindexLast->nHeight < nPastBlocks`
/// guards).
pub fn next_work_required(last: &[HeaderMeta], params: &PowParams) -> CompactTarget {
    let Some(tip) = last.last() else {
        return pow_limit(params);
    };
    // Core rule 1: `if (pindexLast->nHeight < params.nMinimumDifficultyBlocks)`
    if tip.height < params.n_minimum_difficulty_blocks {
        return pow_limit(params);
    }
    // Core rule 2: `if (pindexLast->nHeight + 1 < params.nPowDGWHeight)`
    if tip.height.saturating_add(1) < params.n_pow_dgw_height {
        return next_work_required_btc(last, tip, params);
    }
    // Core rule 3: `return DarkGravityWave(pindexLast, params);`
    dark_gravity_wave(last, tip, params)
}

/// `DarkGravityWave` (src/pow.cpp @ 458a069).
fn dark_gravity_wave(last: &[HeaderMeta], tip: &HeaderMeta, params: &PowParams) -> CompactTarget {
    let limit = pow_limit(params);
    let n_past = params.dgw_blocks_avg as usize;
    // Core: `if (!pindexLast || pindexLast->nHeight < nPastBlocks)`
    if tip.height < params.dgw_blocks_avg {
        return limit;
    }
    // A correct caller passes min(61, height) headers, which at
    // height ≥ nPastBlocks + 1 is a full nPastBlocks. A shorter slice
    // cannot produce Core's value — fail closed.
    if last.len() < n_past {
        return limit;
    }
    // The window Core walks: the nPastBlocks most recent blocks, tip first.
    let window = &last[last.len() - n_past..];
    // Running average — Core loop order (newest first), nCountBlocks 1..=nPast:
    // `n == 1 ? target : (avg * n + target) / (n + 1)`.
    let mut avg: U512 = U512::ZERO;
    for (k, meta) in window.iter().rev().enumerate() {
        let t = u512_from_bits(meta.bits);
        let count = (k + 1) as u64;
        avg = if count == 1 {
            t
        } else {
            (avg * U512::from(count) + t) / U512::from(count + 1)
        };
    }
    // nActualTimespan = tip time − window start (Core: int64_t; may be
    // negative on backwards timestamps — Core clamps, it does not reject).
    let target_span = (params.dgw_blocks_avg as i64) * params.n_pow_target_spacing;
    let mut actual = tip.time as i64 - window[0].time as i64;
    if actual < target_span / 3 {
        actual = target_span / 3;
    }
    if actual > target_span * 3 {
        actual = target_span * 3;
    }
    // Core: `bnNew = avg * nActualTimespan / nTargetTimeSpan` (arith_uint512 —
    // the cap below lands on the FULL product before any 256-bit trim).
    let bn_new = avg * U512::from(actual as u64) / U512::from(target_span as u64);
    let limit512 = {
        let mut b = [0u8; 64];
        b[32..].copy_from_slice(&params.pow_limit_target);
        U512::from_be_bytes(b)
    };
    let bn_new = if bn_new.is_zero() || bn_new > limit512 {
        limit512
    } else {
        bn_new
    };
    let l = bn_new.as_limbs();
    let hi = U256::from_limbs([l[4], l[5], l[6], l[7]]);
    let lo = U256::from_limbs([l[0], l[1], l[2], l[3]]);
    debug_assert!(hi.is_zero(), "capped value must fit 256 bits");
    // Core's second guard (redundant after the cap; kept for line parity).
    let limit256 = U256::from_be_bytes(params.pow_limit_target);
    let bn_final = if lo.is_zero() || lo > limit256 {
        limit256
    } else {
        lo
    };
    CompactTarget::from_bits(to_compact(&bn_final))
}

/// `GetNextWorkRequired`'s pre-DGW branch (src/pow.cpp @ 458a069).
fn next_work_required_btc(
    last: &[HeaderMeta],
    tip: &HeaderMeta,
    params: &PowParams,
) -> CompactTarget {
    let limit = pow_limit(params);
    let dai = params.difficulty_adjustment_interval() as i64;
    if (tip.height as i64 + 1) % dai != 0 {
        if params.f_pow_allow_min_difficulty_blocks {
            // Core's special rule compares the *new* block's time with the
            // tip (+2×spacing); this contract carries past headers only, so
            // the stale-time branch is unreachable here — the min-difficulty
            // walk-back (testnet-only path) runs as in Core.
            let mut i = last.len() - 1;
            while i > 0
                && !last[i]
                    .height
                    .is_multiple_of(params.difficulty_adjustment_interval())
                && last[i].bits == params.pow_limit
            {
                i -= 1;
            }
            return CompactTarget::from_bits(last[i].bits);
        }
        // Mainnet: carry the last block's nBits verbatim.
        return CompactTarget::from_bits(tip.bits);
    }
    // Retarget boundary. Core: `nHeightFirst = tip − (DAI − 1)`,
    // `assert(nHeightFirst >= 0)`, `pindexFirst = GetAncestor(nHeightFirst)`
    // — GetAncestor lands exactly on `nHeightFirst`, the first block OF the
    // interval (there is no "one further"). Unreachable on mainnet (onset
    // 60 < 720) but ported for faithfulness.
    let dai_u = params.difficulty_adjustment_interval();
    if tip.height.saturating_add(1) < dai_u {
        // Core: assert(nHeightFirst >= 0). At a real boundary tip + 1 is a
        // multiple of DAI (hence ≥ DAI), so this cannot fire — it mirrors
        // the assert for parameterized devnets.
        return limit;
    }
    let first_height = tip.height - (dai_u - 1);
    let Some(first) = last.iter().find(|m| m.height == first_height) else {
        // Core: `assert(pindexFirst)` — a missing header fails closed to
        // powLimit (rule 5: no panic on header data).
        return limit;
    };
    calculate_next_work_required(tip, first.time, params)
}

/// `CalculateNextWorkRequired` (src/pow.cpp @ 458a069).
fn calculate_next_work_required(
    tip: &HeaderMeta,
    first_time: u32,
    params: &PowParams,
) -> CompactTarget {
    if params.f_pow_no_retargeting {
        return CompactTarget::from_bits(tip.bits);
    }
    let mut actual = tip.time as i64 - first_time as i64;
    let n_min = params.n_pow_target_timespan / 4;
    let n_max = params.n_pow_target_timespan * 4;
    if actual < n_min {
        actual = n_min;
    }
    if actual > n_max {
        actual = n_max;
    }
    // Core: arith_uint256 word arithmetic — the multiply wraps mod 2^256.
    let mut bn = u256_target(tip.bits);
    bn *= U256::from(actual as u64);
    bn /= U256::from(params.n_pow_target_timespan as u64);
    let limit = U256::from_be_bytes(params.pow_limit_target);
    if bn.is_zero() || bn > limit {
        bn = limit;
    }
    CompactTarget::from_bits(to_compact(&bn))
}

fn pow_limit(params: &PowParams) -> CompactTarget {
    CompactTarget::from_bits(params.pow_limit)
}

fn u256_target(bits: u32) -> U256 {
    U256::from_be_bytes(target_from_bits(bits))
}

/// A compact nBits expanded (Core `SetCompact`) to 512 bits, zero-extended.
fn u512_from_bits(bits: u32) -> U512 {
    let t = target_from_bits(bits);
    let mut b = [0u8; 64];
    b[32..].copy_from_slice(&t);
    U512::from_be_bytes(b)
}

/// `arith_uint256::GetCompact(false)` (src/arith_uint256.cpp @ 458a069):
/// significant-byte size in the top byte, 23-bit mantissa in the low bits.
/// Input is a non-negative target already capped at `powLimit`.
fn to_compact(v: &U256) -> u32 {
    // Core: `nSize = (bits() + 7) / 8` — significant byte count (0 when zero).
    let b: [u8; 32] = v.to_be_bytes();
    let mut n_size: u32 = match b.iter().position(|&x| x != 0) {
        Some(p) => 32 - p as u32,
        None => 0,
    };
    if n_size == 0 {
        return 0;
    }
    let mut n_compact: u32 = if n_size <= 3 {
        // Core: `GetLow64() << 8 * (3 - nSize)` (value < 2^24 here).
        let mut low: u64 = 0;
        for &x in &b[24..32] {
            low = (low << 8) | x as u64;
        }
        (low << (8 * (3 - n_size))) as u32
    } else {
        // Core: `(*this >> 8 * (nSize - 3)).GetLow64()` — the low 32 bits
        // after shifting past all but the top `nSize - 3` significant bytes.
        let shifted = *v >> (8 * (n_size - 3));
        let s: [u8; 32] = shifted.to_be_bytes();
        ((s[28] as u32) << 24) | ((s[29] as u32) << 16) | ((s[30] as u32) << 8) | s[31] as u32
    };
    // The 0x00800000 bit denotes the sign: divide the mantissa by 256 and
    // increase the exponent (exactly once, as in Core).
    if n_compact & 0x0080_0000 != 0 {
        n_compact >>= 8;
        n_size += 1;
    }
    debug_assert_eq!(n_compact & !0x007f_ffff, 0, "mantissa exceeds 23 bits");
    n_compact | (n_size << 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(height: u64, time: u32, bits: u32) -> HeaderMeta {
        HeaderMeta { height, time, bits }
    }

    #[test]
    fn empty_window_is_pow_limit() {
        assert_eq!(
            next_work_required(&[], &PowParams::MAINNET),
            CompactTarget::from_bits(0x2000_ffff)
        );
    }

    #[test]
    fn btc_carry_below_onset_is_verbatim() {
        // Mainnet, height 10: no retarget boundary reachable → the tip's
        // nBits is carried VERBATIM (Core does not normalize non-fixed-point
        // values like RTM's genesis 0x20001fff).
        let last: Vec<HeaderMeta> = (0..=10)
            .map(|i| h(i, (1_000_000 + i * 120) as u32, 0x2000_1fff))
            .collect();
        assert_eq!(
            next_work_required(&last, &PowParams::MAINNET),
            CompactTarget::from_bits(0x2000_1fff)
        );
    }

    #[test]
    fn btc_retarget_boundary_first_block_of_interval() {
        // P2-A3-R F1 regression (Core `GetNextWorkRequiredBTC` @ 458a069):
        // at a boundary tip, `nHeightFirst = tip − (DAI − 1)` and
        // `GetAncestor(nHeightFirst)` lands exactly there — the first block
        // OF the interval. Devnet-shaped params put DAI at 4.
        let params = PowParams {
            n_pow_target_timespan: 480,
            n_pow_target_spacing: 120,
            n_pow_dgw_height: 1000,
            n_minimum_difficulty_blocks: 0,
            f_pow_allow_min_difficulty_blocks: false,
            f_pow_no_retargeting: false,
            ..PowParams::MAINNET
        };
        assert_eq!(params.difficulty_adjustment_interval(), 4);
        // Distinct times, 100 s apart, chosen so the candidate first blocks
        // (h0 for tip 3; h3 vs h4 for tip 7) give different compacts.
        let hdrs: Vec<HeaderMeta> = (0..=8)
            .map(|i| h(i, (1_000_000 + i * 100) as u32, 0x1f00_ffff))
            .collect();
        // Core `CalculateNextWorkRequired` computed in-test: clamp
        // tip.time − first.time to [T/4, 4T], scale the tip target by
        // actual/T, cap at powLimit.
        fn core_retarget(tip: &HeaderMeta, first_time: u32, p: &PowParams) -> CompactTarget {
            let mut actual = tip.time as i64 - first_time as i64;
            actual = actual.max(p.n_pow_target_timespan / 4);
            actual = actual.min(p.n_pow_target_timespan * 4);
            let mut bn = u256_target(tip.bits);
            bn *= U256::from(actual as u64);
            bn /= U256::from(p.n_pow_target_timespan as u64);
            let limit = U256::from_be_bytes(p.pow_limit_target);
            if bn.is_zero() || bn > limit {
                bn = limit;
            }
            CompactTarget::from_bits(to_compact(&bn))
        }

        // tip = 3: boundary (3 + 1 ≡ 0 mod 4); first_height = 3 − 3 = 0.
        // The old port returned powLimit here (`tip < DAI`); Core computes
        // from h0's time.
        assert_eq!(
            next_work_required(&hdrs[0..4], &params),
            core_retarget(&hdrs[3], hdrs[0].time, &params),
            "tip=3 must retarget from h0.time (first block of the interval)"
        );
        assert_ne!(
            next_work_required(&hdrs[0..4], &params),
            CompactTarget::from_bits(params.pow_limit),
            "tip=3 must not fall back to powLimit"
        );
        // tip = 7: boundary (7 + 1 ≡ 0 mod 4); first_height = 7 − 3 = 4 —
        // h4's time, not h3's (the old port's tip − DAI).
        assert_eq!(
            next_work_required(&hdrs[0..8], &params),
            core_retarget(&hdrs[7], hdrs[4].time, &params),
            "tip=7 must use h4.time (Core: tip − (DAI − 1))"
        );
        assert_ne!(
            next_work_required(&hdrs[0..8], &params),
            core_retarget(&hdrs[7], hdrs[3].time, &params),
            "the old port's h3.time (tip − DAI) must give a different compact"
        );
    }

    #[test]
    fn min_difficulty_prefix_is_pow_limit() {
        let params = PowParams {
            n_minimum_difficulty_blocks: 10,
            ..PowParams::MAINNET
        };
        let last: Vec<HeaderMeta> = (0..=5)
            .map(|i| h(i, (1_000_000 + i * 120) as u32, 0x2000_1fff))
            .collect();
        assert_eq!(
            next_work_required(&last, &params),
            CompactTarget::from_bits(params.pow_limit)
        );
    }

    #[test]
    fn dgw_onset_height_60_is_pow_limit() {
        // Height 59 tip (60 headers): DGW guard `tip.height < nPastBlocks`
        // → powLimit — matches vectors/dgw height 60 (`regime: dgw-powlimit`).
        let last: Vec<HeaderMeta> = (0..=59)
            .map(|i| h(i, (1_000_000 + i * 120) as u32, 0x2000_1fff))
            .collect();
        assert_eq!(
            next_work_required(&last, &PowParams::MAINNET),
            CompactTarget::from_bits(0x2000_ffff)
        );
    }

    #[test]
    fn dgw_fixed_point_window() {
        // 61 headers, fixed-point bits throughout, tip time exactly one DGW
        // target span (7200 s) after the window start → new == old.
        let mut last = Vec::with_capacity(61);
        for i in 0..=60u32 {
            let time = if i == 1 {
                1_000_000
            } else {
                1_000_000 + i * 120
            };
            last.push(h(i as u64, time, 0x1f00_ffff));
        }
        assert_eq!(
            next_work_required(&last, &PowParams::MAINNET),
            CompactTarget::from_bits(0x1f00_ffff)
        );
    }

    #[test]
    fn compact_roundtrip_matches_core_selftest() {
        // tools/vectors/mainnet_vectors.py cmd_selftest invariants.
        assert_eq!(to_compact(&u256_target(0x2000_ffff)), 0x2000_ffff);
        for bits in [0x2000_ffff, 0x1f00_ffff, 0x1e0f_ffff, 0x1d00_ffff] {
            assert_eq!(to_compact(&u256_target(bits)), bits, "{bits:#010x}");
        }
        // RTM's genesis bits are NOT a compact fixed point — carry copies
        // them verbatim; GetCompact would normalize to 0x1f1fff00.
        assert_eq!(to_compact(&u256_target(0x2000_1fff)), 0x1f1f_ff00);
        assert_eq!(to_compact(&U256::ZERO), 0);
    }
}
