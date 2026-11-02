//! BIP37 bloom filters and the scan privacy policy (P3-A4-1, P3-A4-2; PLAN
//! §3.11, §5.8).
//!
//! P3-A4-1 delivers the BIP37 filter primitive used by SPV scanning:
//!
//! - [`murmur3_x86_32`] — Core's `MurmurHash3` (src/hash.cpp @458a069)
//!   ported verbatim; the seed convention is `n * 0xFBA4C795 + nTweak`;
//! - [`BloomFilter`] — Core's `CBloomFilter` (src/bloom.h/.cpp @458a069):
//!   size and hash count from (elements, fp rate) under the protocol caps
//!   (36,000 bytes / 50 functions, spec 3.11), `insert`/`contains`/`clear`/
//!   `reset`, and byte-exact wire serialization
//!   (cs-bytes vData | nHashFuncs u32 LE | nTweak u32 LE | nFlags u8)
//!   that builds the rl-p2p [`rl_p2p::FilterLoad`] payload.
//!
//! Raptor Lite uses [`BLOOM_UPDATE_NONE`] and inserts its own outpoints
//! (PLAN §5.8); [`policy`] delivers the scan privacy policy on top of this
//! filter (P3-A4-2).
//!
//! Byte-exactness is pinned by `test-vectors/bloom/` (Core's own test
//! cases from `src/test/bloom_tests.cpp` and `src/test/hash_tests.cpp`,
//! asserted in `tests/bloom_vectors.rs`).

use rl_p2p::cs::{read_cs_bytes, write_cs_bytes};
use rl_primitives::encoding::{DecodeError, Decoder, Encoder};

/// Scan privacy policy (P3-A4-2; PLAN §5.8): [`policy::WatchSet`],
/// [`policy::partition`] (per-peer shares + decoys), [`policy::load`] (fresh
/// random nTweak per load) and [`policy::reload_due`].
pub mod policy;

/// `0xFBA4C795` — "chosen as it guarantees a reasonable bit difference
/// between nHashNum values" (src/bloom.cpp @458a069).
const SEED_MULTIPLIER: u32 = 0xFBA4C795;

/// Core's literal (src/bloom.cpp @458a069): `ln(2)^2`. The ln(2) factor is
/// `std::f64::consts::LN_2` (bit-identical to Core's literal).
const LN2SQUARED: f64 = 0.4804530139182014246671025263266649717305529515945455;

/// BIP37 update flags — Core's `bloomflags` enum (src/bloom.h @458a069).
/// Only the low two bits control how a matched transaction updates the
/// filter; the remaining bits are reserved.
pub const BLOOM_UPDATE_NONE: u8 = 0;
/// On a match, add the matched outputs to the filter (so the spending
/// transactions match too).
pub const BLOOM_UPDATE_ALL: u8 = 1;
/// Add matched outputs only when their script is pay-to-pubkey or
/// pay-to-multisig.
pub const BLOOM_UPDATE_P2PUBKEY_ONLY: u8 = 2;
/// Mask over the two update bits.
pub const BLOOM_UPDATE_MASK: u8 = 3;

/// MurmurHash3 x86_32 — a verbatim port of Core's `MurmurHash3`
/// (src/hash.cpp @458a069), the x86_32 variant from the original
/// smhasher implementation. `seed` is the hash seed; in
/// `BloomFilter::hash` it is `n * 0xFBA4C795 + nTweak`.
#[must_use]
pub fn murmur3_x86_32(seed: u32, data: &[u8]) -> u32 {
    let mut h1 = seed;
    const C1: u32 = 0xcc9e2d51;
    const C2: u32 = 0x1b873593;

    // body: every 4-byte block, little-endian words
    for chunk in data.chunks_exact(4) {
        let mut k1 = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(13).wrapping_mul(5).wrapping_add(0xe6546b64);
    }

    // tail: up to 3 trailing bytes, folded the way the C++ switch
    // case 3 → 2 → 1 fallthrough does (byte 2 first, then byte 1, then byte 0)
    let tail = &data[data.len() - (data.len() % 4)..];
    let mut k1: u32 = 0;
    if tail.len() >= 3 {
        k1 ^= (u32::from(tail[2])) << 16;
    }
    if tail.len() >= 2 {
        k1 ^= (u32::from(tail[1])) << 8;
    }
    if !tail.is_empty() {
        k1 ^= u32::from(tail[0]);
    }
    if !tail.is_empty() {
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
    }

    // finalization
    h1 ^= data.len() as u32;
    h1 ^= h1 >> 16;
    h1 = h1.wrapping_mul(0x85ebca6b);
    h1 ^= h1 >> 13;
    h1 = h1.wrapping_mul(0xc2b2ae35);
    h1 ^= h1 >> 16;
    h1
}

/// BIP37 bloom filter — a byte-exact port of Core's `CBloomFilter`
/// (src/bloom.h/.cpp @458a069).
///
/// Construction derives the filter size and hash count with Core's exact
/// expressions, including the intermediate integer truncations that matter
/// for small filters: Core's test vectors show (3 elements, 0.01 fp)
/// yielding a **3-byte** filter with **5** hash functions (the ideal-formula
/// size is 28.75 bits, truncated to 28, then divided by 8), and (2, 0.001)
/// 3 bytes / 8 functions. Parameters outside the protocol limits are
/// clamped as Core clamps them (see [`BloomFilter::new`]).
#[derive(Clone, Debug)]
pub struct BloomFilter {
    data: Vec<u8>,
    n_hash_funcs: u32,
    n_tweak: u32,
    flags: u8,
    is_full: bool,
    is_empty: bool,
}

impl BloomFilter {
    /// Protocol cap on filter size in bytes (Core `MAX_BLOOM_FILTER_SIZE`).
    pub const MAX_BLOOM_FILTER_SIZE: u32 = 36_000;
    /// Protocol cap on the number of hash functions (Core `MAX_HASH_FUNCS`).
    pub const MAX_HASH_FUNCS: u32 = 50;

    /// Create a filter that will provide `fp_rate` false-positive rate when
    /// filled with `n_elements` items — Core's constructor expressions
    /// (src/bloom.cpp @458a069):
    ///
    /// ```text
    /// bits       = min(trunc(-1/LN2SQUARED * n_elements * ln(fp_rate)),
    ///                  MAX_BLOOM_FILTER_SIZE * 8)
    /// n_bytes    = bits / 8
    /// n_hashes   = min(trunc((n_bytes * 8 / n_elements) * LN2), MAX_HASH_FUNCS)
    /// ```
    ///
    /// `n_bytes * 8 / n_elements` is integer division *before* the
    /// `LN2` multiply (Core's type order), and the bit count is truncated
    /// *before* the division by 8 — both truncations are load-bearing for
    /// the small filters in the vectors.
    ///
    /// Out-of-range parameters are clamped to the protocol limits, like
    /// Core's `std::min` caps: `fp_rate >= 1.0` (negative bit count in
    /// Core's wrapped unsigned cast) and non-finite rates land on the
    /// 36,000-byte cap; `n_elements == 0` yields a zero-byte filter with
    /// zero hash functions (Core would divide by zero there — undefined,
    /// so the Rust port defines it as the empty filter).
    #[must_use]
    pub fn new(n_elements: u32, fp_rate: f64, n_tweak: u32, flags: u8) -> Self {
        if n_elements == 0 {
            return Self {
                data: Vec::new(),
                n_hash_funcs: 0,
                n_tweak,
                flags,
                is_full: false,
                is_empty: true,
            };
        }
        let x = (-1.0 / LN2SQUARED) * f64::from(n_elements) * fp_rate.ln();
        let bits: u32 = if x.is_finite() && x > 0.0 {
            x as u32
        } else {
            // Negative (fp_rate >= 1.0): Core's double-to-unsigned cast wraps
            // to ~2^32, which min()s down to the cap. Non-finite: Core's cast
            // is undefined; the cap keeps the filter in protocol bounds.
            Self::MAX_BLOOM_FILTER_SIZE * 8
        };
        let n_bytes = bits.min(Self::MAX_BLOOM_FILTER_SIZE * 8) / 8;
        let per = (n_bytes * 8) / n_elements;
        let n_hash_funcs =
            ((f64::from(per) * std::f64::consts::LN_2) as u32).min(Self::MAX_HASH_FUNCS);
        Self {
            data: vec![0; n_bytes as usize],
            n_hash_funcs,
            n_tweak,
            flags,
            is_full: false,
            is_empty: true,
        }
    }

    /// One bit position for hash number `n_hash_num` over `key` — Core's
    /// `CBloomFilter::Hash`: `MurmurHash3(n * 0xFBA4C795 + nTweak) % bits`.
    fn hash(&self, n_hash_num: u32, key: &[u8]) -> u32 {
        let bits = (self.data.len() * 8) as u32;
        if bits == 0 {
            return 0;
        }
        let seed = n_hash_num
            .wrapping_mul(SEED_MULTIPLIER)
            .wrapping_add(self.n_tweak);
        murmur3_x86_32(seed, key) % bits
    }

    /// Insert `key` (no-op while the filter is full).
    pub fn insert(&mut self, key: &[u8]) {
        if self.is_full {
            return;
        }
        for i in 0..self.n_hash_funcs {
            let idx = self.hash(i, key);
            self.data[(idx >> 3) as usize] |= 1 << (7 & idx);
        }
        self.is_empty = false;
    }

    /// Whether `key` may be in the filter (a `true` result is probabilistic;
    /// `false` is definite). Matches Core's `contains(const std::vector&)`.
    #[must_use]
    pub fn contains(&self, key: &[u8]) -> bool {
        if self.is_full {
            return true;
        }
        if self.is_empty {
            return false;
        }
        for i in 0..self.n_hash_funcs {
            let idx = self.hash(i, key);
            if self.data[(idx >> 3) as usize] & (1 << (7 & idx)) == 0 {
                return false;
            }
        }
        true
    }

    /// Zero all bits, keeping size and parameters (Core `clear`).
    pub fn clear(&mut self) {
        self.data.fill(0);
        self.is_full = false;
        self.is_empty = true;
    }

    /// Zero all bits and adopt `new_tweak` (Core `reset`).
    pub fn reset(&mut self, new_tweak: u32) {
        self.clear();
        self.n_tweak = new_tweak;
    }

    /// Recompute the full/empty flags from the bits (Core
    /// `UpdateEmptyFull`).
    pub fn update_empty_full(&mut self) {
        let mut full = true;
        let mut empty = true;
        for &b in &self.data {
            full &= b == 0xff;
            empty &= b == 0;
        }
        self.is_full = full;
        self.is_empty = empty;
    }

    /// True when the size and hash count are within the protocol caps
    /// (Core `IsWithinSizeConstraints`).
    #[must_use]
    pub fn within_size_constraints(&self) -> bool {
        u32::try_from(self.data.len()).is_ok_and(|n| n <= Self::MAX_BLOOM_FILTER_SIZE)
            && self.n_hash_funcs <= Self::MAX_HASH_FUNCS
    }

    /// Raw filter bits (wire `vData`).
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Wire `nHashFuncs`.
    #[must_use]
    pub fn n_hash_funcs(&self) -> u32 {
        self.n_hash_funcs
    }

    /// Wire `nTweak`.
    #[must_use]
    pub fn n_tweak(&self) -> u32 {
        self.n_tweak
    }

    /// Wire `nFlags` (a `BLOOM_UPDATE_*` value).
    #[must_use]
    pub fn flags(&self) -> u8 {
        self.flags
    }

    /// Wire serialization, byte-exact with Core's `CBloomFilter`
    /// `SERIALIZE_METHODS` (src/bloom.h): cs-bytes vData | nHashFuncs u32
    /// LE | nTweak u32 LE | nFlags u8.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        write_cs_bytes(&mut e, &self.data);
        e.u32(self.n_hash_funcs);
        e.u32(self.n_tweak);
        e.u8(self.flags);
        e.finish()
    }

    /// Inverse of [`BloomFilter::to_bytes`] — the peer-side `vRecv >> filter`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut d = Decoder::new(bytes);
        let data = read_cs_bytes(&mut d)?;
        let n_hash_funcs = d.u32()?;
        let n_tweak = d.u32()?;
        let flags = d.u8()?;
        let mut f = Self {
            data,
            n_hash_funcs,
            n_tweak,
            flags,
            is_full: false,
            is_empty: true,
        };
        // A decoded filter keeps its bit state: Core's filterload handler
        // runs `pfrom->pfilter->UpdateEmptyFull()` right after
        // deserializing (src/net_processing.cpp:3763), so the flags must be
        // recomputed from the bytes or `contains` would deny every element
        // of a non-empty filter.
        f.update_empty_full();
        Ok(f)
    }

    /// Build the rl-p2p `filterload` payload for this filter: `data` is the
    /// raw filter bits (compact-size prefixed on the wire) plus the
    /// `nHashFuncs`/`nTweak`/`nFlags` wire fields of [`rl_p2p::FilterLoad`]
    /// — byte-exact with Core's `CBloomFilter` serialization (the
    /// trailing `nFlags` byte included).
    #[must_use]
    pub fn to_filter_load(&self) -> rl_p2p::FilterLoad {
        rl_p2p::FilterLoad {
            data: self.data.clone(),
            n_hash_funcs: self.n_hash_funcs,
            n_tweak: self.n_tweak,
            n_flags: self.flags,
        }
    }
}
