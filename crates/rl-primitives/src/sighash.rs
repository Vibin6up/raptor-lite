//! Signature hashing per spec 04: legacy Bitcoin sighash (no FORKID) with
//! the Raptoreum twist that **v3 special txs fold `vExtraPayload` into the
//! hash** (`src/script/interpreter.cpp:1371–1386`).
//!
//! Policy (enforced at verify time in P1-B3): low-S, strict DER, minimal
//! data push, CLEANSTACK, NULLFAIL; DIP0020 opcodes enabled. This file
//! freezes the flag constants and the sighash entry point.

use crate::hash::Hash256;
use crate::tx::RawTx;

/// Sighash flag bits (legacy semantics, spec 04).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SighashFlags(u32);

impl std::ops::BitOr for SighashFlags {
    /// Combine two flag sets (e.g. `SINGLE | ANYONECANPAY`).
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl SighashFlags {
    /// Sign all outputs (the default for normal spends).
    pub const ALL: Self = Self(0x00);
    /// No output constraints (OP_0).
    pub const NONE: Self = Self(0x01);
    /// Only the output at `input_index` (OP_1); `OP_0xFFFFFFFF` when
    /// `input_index == outputs.len()`.
    pub const SINGLE: Self = Self(0x02);
    /// Ignore other inputs (OR-ed with the above).
    pub const ANYONECANPAY: Self = Self(0x80);

    /// Whether this flag set contains `other`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// The raw flag bits.
    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// Compute the sighash for `input_index` of `tx` (spec 04):
///
/// - `prev_scripts[i]` is the scriptPubKey of the input `i` spends
///   (substituted into position `input_index`);
/// - the serialized tx is the spec 04 layout with the signed input's
///   `scriptSig` emptied and its `nSequence` cleared per the flags
///   (and `nLockTime` zeroed under NONE/SINGLE);
/// - for v3 special txs (`version == 3 && nType != 0`) the
///   `vExtraPayload` is included in the hashed serialization;
/// - the digest is `SHA256d(…) ‖ 4-byte little-endian flags`, returned as a
///   display-reversed [`Hash256`].
///
/// Frozen shape; P1-B3 implements (vectors must re-sign byte-identical to
/// Core).
pub fn legacy_sighash(
    _tx: &RawTx,
    _input_index: usize,
    _prev_scripts: &[&[u8]],
    _flags: SighashFlags,
) -> Hash256 {
    unimplemented!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_constants_and_contains() {
        assert_eq!(SighashFlags::ALL.bits(), 0);
        assert_eq!(SighashFlags::NONE.bits(), 1);
        assert_eq!(SighashFlags::SINGLE.bits(), 2);
        assert_eq!(SighashFlags::ANYONECANPAY.bits(), 0x80);

        let acp_single = SighashFlags::SINGLE | SighashFlags::ANYONECANPAY;
        assert!(acp_single.contains(SighashFlags::SINGLE));
        assert!(acp_single.contains(SighashFlags::ANYONECANPAY));
        assert!(!acp_single.contains(SighashFlags::NONE));
        assert!(SighashFlags::NONE.contains(SighashFlags::ALL));
    }
}
