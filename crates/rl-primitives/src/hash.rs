//! Hashes: sha256d, RIPEMD-160, hash160, plus the [`Hash256`] / [`Hash160`]
//! value types with Core byte-order semantics.
//!
//! **Byte order (frozen contract, AGENTS.md rule 7).** A `Hash256`/`Hash160`
//! *holds* Core's internal (wire) bytes — the bytes Core puts on the wire, in
//! its internal little-endian representation — computed and decoded alike,
//! and is *displayed* reversed: exactly the hex string Core RPC returns and
//! the one in the genesis-hash tables (spec 01-networks). `Hash256::of` is
//! the natural sha256d digest, stored as-is: `of(b"")` stores
//! `5df6e0e2…9456` and its `to_string()` is that digest reversed,
//! `56944c5d…f65d`. Serialization always uses the stored bytes as-is; only
//! `Display`/`FromStr`/`to_display_hex`/`from_display_hex` ever reverse.
//!
//! P6-X161: the bodies run on `bitcoin_hashes`, linked through `secp256k1`'s
//! `hashes` feature (already in every binary through `bitcoin`): no per-hash
//! allocation, SHA-NI selected at run time. The former hand-written scalar
//! SHA-256 (the pure-std core proven against Python `hashlib` in P0-01,
//! `xtask/src/sha256.rs`) and the RIPEMD-160 port of Go's `crypto/ripemd160`
//! (BSD-licensed) round tables live on in the test module below as the
//! reference for the property test that compares both implementations byte
//! for byte; no production path calls the reference.

use std::fmt;
use std::str::FromStr;

use secp256k1::hashes::Hash;

use crate::encoding::{Decodable, Encodable};
use crate::encoding::{DecodeError, Decoder, Encoder};

/// One pass of SHA-256 (FIPS 180-4) over `data`, big-endian digest output.
/// P6-X161: runs on `bitcoin_hashes` (linked through `secp256k1`'s `hashes`
/// feature, already in every binary) — no allocation per hash, SHA-NI at run
/// time. Raw byte array only: the hash types' `Display` prints reversed, this
/// digest never does.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    secp256k1::hashes::sha256::Hash::hash(data).to_byte_array()
}

/// Double SHA-256: `SHA256(SHA256(data))`. The workhorse of the network: txids,
/// block hashes, merkle trees, signing hashes.
pub fn sha256d(data: &[u8]) -> [u8; 32] {
    secp256k1::hashes::sha256d::Hash::hash(data).to_byte_array()
}

/// RIPEMD-160 (Dobbertin/Bosselaers/Preneel) over `data`, little-endian digest
/// output — the raw form hash160 consumes.
pub fn ripemd160(data: &[u8]) -> [u8; 20] {
    secp256k1::hashes::ripemd160::Hash::hash(data).to_byte_array()
}

/// RIPEMD160(SHA256(data)) — the address hash (P2PKH/P2SH prefixes).
pub fn hash160(data: &[u8]) -> [u8; 20] {
    secp256k1::hashes::hash160::Hash::hash(data).to_byte_array()
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A 256-bit hash in Core storage (wire) byte order.
///
/// See the [module-level byte-order note](self) for the storage/display
/// convention. Every 32-byte consensus hash (txid, block hash, merkle root,
/// quorum hash, …) uses this type or a thin alias over it ([`crate::tx::Txid`],
/// [`crate::block::BlockHash`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hash256([u8; 32]);

impl Hash256 {
    /// The all-zero hash (e.g. `mnlistdiff` "give me the full list" base).
    pub const ZERO: Self = Self([0u8; 32]);

    /// Construct directly from stored (wire-order) bytes.
    pub const fn from_stored(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Hash `data` with sha256d and store Core's internal (wire) bytes —
    /// the natural digest order, exactly what Core keeps in its `uint256`
    /// (AGENTS.md rule 7).
    pub fn of(data: &[u8]) -> Self {
        Self(sha256d(data))
    }

    /// Stored (wire-order) bytes — what goes into serializations.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parse a display-order hex string (64 chars, e.g. a genesis hash) into
    /// stored order. Rejects wrong length and non-hex input.
    pub fn from_display_hex(s: &str) -> Result<Self, DecodeError> {
        if s.len() != 64 {
            return Err(DecodeError::Invalid(format!(
                "Hash256 hex must be 64 chars, got {} ({s:?})",
                s.len()
            )));
        }
        let digest = hex_decode(s)?;
        let mut stored = [0u8; 32];
        for (i, b) in digest.iter().enumerate() {
            stored[31 - i] = *b;
        }
        Ok(Self(stored))
    }

    /// Display-order hex (the string Core would print).
    pub fn to_display_hex(&self) -> String {
        let mut reversed = self.0;
        reversed.reverse();
        to_hex(&reversed)
    }
}

fn hex_decode(s: &str) -> Result<[u8; 32], DecodeError> {
    let bytes = s
        .as_bytes()
        .chunks_exact(2)
        .map(|c| {
            let hi = (c[0] as char)
                .to_digit(16)
                .ok_or_else(|| DecodeError::Invalid(format!("non-hex char in {s:?}")))?;
            let lo = (c[1] as char)
                .to_digit(16)
                .ok_or_else(|| DecodeError::Invalid(format!("non-hex char in {s:?}")))?;
            Ok((hi << 4 | lo) as u8)
        })
        .collect::<Result<Vec<u8>, DecodeError>>()?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

impl fmt::Display for Hash256 {
    /// Reversed (display) hex — Core RPC format.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display_hex())
    }
}

impl FromStr for Hash256 {
    type Err = DecodeError;

    /// Parses display-order hex.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_display_hex(s)
    }
}

impl Encodable for Hash256 {
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(&self.0);
        Ok(())
    }
}

impl Decodable for Hash256 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self(d.fixed()?))
    }
}

/// A 160-bit hash in Core storage byte order (same convention as [`Hash256`]).
///
/// Used for P2PKH/P2SH key hashes ([`crate::script::Script`]), WIF payloads and
/// quorum member identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hash160([u8; 20]);

impl Hash160 {
    /// The all-zero hash.
    pub const ZERO: Self = Self([0u8; 20]);

    /// Construct directly from stored (wire-order) bytes.
    pub const fn from_stored(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// Hash `data` with hash160 and store Core's internal (wire) bytes —
    /// the natural digest order (AGENTS.md rule 7).
    pub fn of(data: &[u8]) -> Self {
        Self(hash160(data))
    }

    /// Stored (wire-order) bytes — what goes into serializations.
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// Parse a display-order hex string (40 chars) into stored order.
    pub fn from_display_hex(s: &str) -> Result<Self, DecodeError> {
        if s.len() != 40 {
            return Err(DecodeError::Invalid(format!(
                "Hash160 hex must be 40 chars, got {} ({s:?})",
                s.len()
            )));
        }
        let digest = hex_decode16(s)?;
        let mut stored = [0u8; 20];
        for (i, b) in digest.iter().enumerate() {
            stored[19 - i] = *b;
        }
        Ok(Self(stored))
    }

    /// Display-order hex.
    pub fn to_display_hex(&self) -> String {
        let mut reversed = self.0;
        reversed.reverse();
        to_hex(&reversed)
    }
}

fn hex_decode16(s: &str) -> Result<[u8; 20], DecodeError> {
    let bytes = s
        .as_bytes()
        .chunks_exact(2)
        .map(|c| {
            let hi = (c[0] as char)
                .to_digit(16)
                .ok_or_else(|| DecodeError::Invalid(format!("non-hex char in {s:?}")))?;
            let lo = (c[1] as char)
                .to_digit(16)
                .ok_or_else(|| DecodeError::Invalid(format!("non-hex char in {s:?}")))?;
            Ok((hi << 4 | lo) as u8)
        })
        .collect::<Result<Vec<u8>, DecodeError>>()?;
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

impl fmt::Display for Hash160 {
    /// Reversed (display) hex.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display_hex())
    }
}

impl FromStr for Hash160 {
    type Err = DecodeError;

    /// Parses display-order hex.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_display_hex(s)
    }
}

impl Encodable for Hash160 {
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.raw(&self.0);
        Ok(())
    }
}

impl Decodable for Hash160 {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self(d.fixed()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── P6-X161 reference (test-only) ─────────────────────────────────────────────
    // The hand-written scalar implementation that was the production code up to
    // P6-X161: SHA-256 (P0-01, xtask/src/sha256.rs) and the RIPEMD-160 port of
    // Go's `crypto/ripemd160` (BSD-licensed) round tables. It is the oracle for
    // the property test below; no production path may call it.
    /// Number of SHA-256 compression rounds' worth of constants.
    const SHA256_K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn ref_sha256_compress_block(h: &mut [u32; 8], chunk: &[u8]) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h7) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h7
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h7 = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(h7);
    }

    /// Reference SHA-256: the former production body (the pure-std core proven
    /// against Python `hashlib` in P0-01), kept test-only as the oracle for the
    /// P6-X161 property test.
    fn ref_sha256(data: &[u8]) -> [u8; 32] {
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in msg.chunks_exact(64) {
            ref_sha256_compress_block(&mut h, chunk);
        }

        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    /// Reference double SHA-256: the former production body, test-only.
    fn ref_sha256d(data: &[u8]) -> [u8; 32] {
        ref_sha256(&ref_sha256(data))
    }

    /// RIPEMD-160 round constants per line (Go `crypto/ripemd160` tables).
    #[rustfmt::skip]
    const R_LEFT: [u32; 80] = [
        11, 14, 15, 12,  5,  8,  7,  9, 11, 13, 14, 15,  6,  7,  9,  8,
         7,  6,  8, 13, 11,  9,  7, 15,  7, 12, 15,  9, 11,  7, 13, 12,
        11, 13,  6,  7, 14,  9, 13, 15, 14,  8, 13,  6,  5, 12,  7,  5,
        11, 12, 14, 15, 14, 15,  9,  8,  9, 14,  5,  6,  8,  6,  5, 12,
         9, 15,  5, 11,  6,  8, 13, 12,  5, 12, 13, 14, 11,  8,  5,  6,
    ];
    /// RIPEMD-160 left-line message word selection.
    #[rustfmt::skip]
    const N_LEFT: [u32; 80] = [
         0,  1,  2,  3,  4,  5,  6,  7,  8,  9, 10, 11, 12, 13, 14, 15,
         7,  4, 13,  1, 10,  6, 15,  3, 12,  0,  9,  5,  2, 14, 11,  8,
         3, 10, 14,  4,  9, 15,  8,  1,  2,  7,  0,  6, 13, 11,  5, 12,
         1,  9, 11, 10,  0,  8, 12,  4, 13,  3,  7, 15, 14,  5,  6,  2,
         4,  0,  5,  9,  7, 12,  2, 10, 14,  1,  3,  8, 11,  6, 15, 13,
    ];
    /// RIPEMD-160 right-line rotation amounts.
    #[rustfmt::skip]
    const R_RIGHT: [u32; 80] = [
         8,  9,  9, 11, 13, 15, 15,  5,  7,  7,  8, 11, 14, 14, 12,  6,
         9, 13, 15,  7, 12,  8,  9, 11,  7,  7, 12,  7,  6, 15, 13, 11,
         9,  7, 15, 11,  8,  6,  6, 14, 12, 13,  5, 14, 13, 13,  7,  5,
        15,  5,  8, 11, 14, 14,  6, 14,  6,  9, 12,  9, 12,  5, 15,  8,
         8,  5, 12,  9, 12,  5, 14,  6,  8, 13,  6,  5, 15, 13, 11, 11,
    ];
    /// RIPEMD-160 right-line message word selection.
    #[rustfmt::skip]
    const N_RIGHT: [u32; 80] = [
         5, 14,  7,  0,  9,  2, 11,  4, 13,  6, 15,  8,  1, 10,  3, 12,
         6, 11,  3,  7,  0, 13,  5, 10, 14, 15,  8, 12,  4,  9,  1,  2,
        15,  5,  1,  3,  7, 14,  6,  9, 11,  8, 12,  2, 10,  0,  4, 13,
         8,  6,  4,  1,  3, 11, 15,  0,  5, 12,  2, 13,  9,  7, 10, 14,
        12, 15, 10,  4,  1,  5,  8,  7,  6,  2, 13, 14,  0,  3,  9, 11,
    ];

    const K_LEFT: [u32; 5] = [0x00000000, 0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xa953fd4e];
    const K_RIGHT: [u32; 5] = [0x50a28be6, 0x5c4dd124, 0x6d703ef3, 0x7a6d76e9, 0x00000000];

    fn ref_f_left(r: u32, b: u32, c: u32, d: u32) -> u32 {
        match r {
            0 => b ^ c ^ d,
            1 => (b & c) | (!b & d),
            2 => (b | !c) ^ d,
            3 => (b & d) | (c & !d),
            _ => b ^ (c | !d),
        }
    }

    fn ref_f_right(r: u32, b: u32, c: u32, d: u32) -> u32 {
        match r {
            0 => b ^ (c | !d),
            1 => (b & d) | (c & !d),
            2 => (b | !c) ^ d,
            3 => (b & c) | (!b & d),
            _ => b ^ c ^ d,
        }
    }

    /// One RIPEMD-160 block step (port of Go's `ripemd160block.go` `_Block`):
    /// two parallel 80-operation lines with 10-bit register rotations.
    fn ref_ripemd160_block(s: &mut [u32; 5], p: &[u8]) {
        let mut x = [0u32; 16];
        for (i, word) in p.chunks_exact(4).enumerate() {
            x[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (s[0], s[1], s[2], s[3], s[4]);
        let (mut aa, mut bb, mut cc, mut dd, mut ee) = (a, b, c, d, e);

        for i in 0..80usize {
            let r = (i / 16) as u32;
            // left line (round 0 uses K = 0, matching Go's K(r))
            let k = K_LEFT[r as usize];
            let alpha = a
                .wrapping_add(ref_f_left(r, b, c, d))
                .wrapping_add(x[N_LEFT[i] as usize])
                .wrapping_add(k);
            let alpha = alpha.rotate_left(R_LEFT[i]).wrapping_add(e);
            let beta = c.rotate_left(10);
            (a, b, c, d, e) = (e, alpha, b, beta, d);
            // right line (K_RIGHT[0] applies from round 0, unlike the left line)
            let alpha = aa
                .wrapping_add(ref_f_right(r, bb, cc, dd))
                .wrapping_add(x[N_RIGHT[i] as usize])
                .wrapping_add(K_RIGHT[r as usize]);
            let alpha = alpha.rotate_left(R_RIGHT[i]).wrapping_add(ee);
            let beta = cc.rotate_left(10);
            (aa, bb, cc, dd, ee) = (ee, alpha, bb, beta, dd);
        }

        dd = dd.wrapping_add(c).wrapping_add(s[1]);
        let t1 = s[2].wrapping_add(d).wrapping_add(ee);
        let t2 = s[3].wrapping_add(e).wrapping_add(aa);
        let t3 = s[4].wrapping_add(a).wrapping_add(bb);
        s[4] = s[0].wrapping_add(b).wrapping_add(cc);
        s[0] = dd;
        s[1] = t1;
        s[2] = t2;
        s[3] = t3;
    }

    /// Reference RIPEMD-160: the former production body (port of Go's
    /// `crypto/ripemd160`, BSD-licensed), test-only.
    fn ref_ripemd160(data: &[u8]) -> [u8; 20] {
        let mut s: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_le_bytes());
        for chunk in msg.chunks_exact(64) {
            ref_ripemd160_block(&mut s, chunk);
        }
        let mut out = [0u8; 20];
        for (i, word) in s.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// Reference hash160: the former production body, test-only.
    fn ref_hash160(data: &[u8]) -> [u8; 20] {
        ref_ripemd160(&ref_sha256(data))
    }

    fn hex(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 1000 'a's spans several 512-bit blocks.
        let a1000 = vec![b'a'; 1000];
        assert_eq!(
            to_hex(&sha256(&a1000)),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn sha256d_vectors() {
        // Python hashlib cross-check (P0-06).
        assert_eq!(
            to_hex(&sha256d(b"")),
            "5df6e0e2761359d30a8275058e299fcc0381534545f55cf43e41983f5d4c9456"
        );
        assert_eq!(
            to_hex(&sha256d(b"abc")),
            "4f8b42c22dd3729b519ba6f68d2da7cc5b2d606d05daed5ad5128cc03e6c6358"
        );
        assert_eq!(
            to_hex(&sha256d(b"The quick brown fox jumps over the lazy dog")),
            "6d37795021e544d82b41850edf7aabab9a0ebe274e54a519840c4666f35b3937"
        );
        let a1000 = vec![b'a'; 1000];
        assert_eq!(
            to_hex(&sha256d(&a1000)),
            "f2b6fd3c03e69a9201ec5826310c02da24d154d2fe3c9041527696bb1f693dce"
        );
        // Padding edges around the 56/64-byte block boundary.
        for (len, expected) in [
            (
                55,
                "3690fa64bd6abb8fcf8bb41505ef3549829f7e2964cdeb2c68c7e950060c15b0",
            ),
            (
                56,
                "09638bc4680999640f3a19965be6cd0b1be1517ab3322af05b1d009697727475",
            ),
            (
                63,
                "f228873c38ada8675769803fb167e8cec88911c5df26e51cec16c29ab525ddd7",
            ),
            (
                64,
                "e2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf9",
            ),
        ] {
            let zeros = vec![0u8; len];
            assert_eq!(to_hex(&sha256d(&zeros)), expected);
        }
    }

    #[test]
    fn ripemd160_vectors() {
        assert_eq!(
            to_hex(&ripemd160(b"")),
            "9c1185a5c5e9fc54612808977ee8f548b2258d31"
        );
        assert_eq!(
            to_hex(&ripemd160(b"abc")),
            "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"
        );
        assert_eq!(
            to_hex(&ripemd160(b"The quick brown fox jumps over the lazy dog")),
            "37f332f68db77bd9d7edd4969571ad671cf9dd3b"
        );
    }

    #[test]
    fn hash160_vectors() {
        assert_eq!(
            to_hex(&hash160(b"")),
            "b472a266d0bd89c13706a4132ccfb16f7c3b9fcb"
        );
        assert_eq!(
            to_hex(&hash160(b"abc")),
            "bb1be98c142444d7a56aa3981c3942a978e4dc33"
        );
        assert_eq!(
            to_hex(&hash160(&vec![b'a'; 1000])),
            "7c2b902bbfae7c54f2498f50bc78fa46c0693802"
        );
    }

    #[test]
    fn hash256_display_is_reversed_stored() {
        let h = Hash256::of(b"");
        // Stored: Core's internal bytes = the natural sha256d digest of the
        // empty string.
        assert_eq!(
            h.as_bytes(),
            &hex("5df6e0e2761359d30a8275058e299fcc0381534545f55cf43e41983f5d4c9456")
        );
        // Display: that digest reversed (what Core RPC prints).
        assert_eq!(
            h.to_string(),
            "56944c5d3f98413ef45cf54545538103cc9f298e0575820ad3591376e2e0f65d"
        );
    }

    #[test]
    fn hash256_genesis_mainnet_roundtrip() {
        // Spec 01-networks mainnet genesis hash (display form).
        let s = "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0";
        let h = Hash256::from_display_hex(s).unwrap();
        assert_eq!(h.to_string(), s);
        // Wire bytes are the display string's hex pairs in reverse (stored
        // little-endian, per the byte-order convention in the crate docs).
        let pairs = std::array::from_fn(|i| {
            let start = 2 * (31 - i);
            u8::from_str_radix(&s[start..start + 2], 16).unwrap()
        });
        assert_eq!(h.as_bytes(), &pairs);
    }

    #[test]
    fn hash256_rejects_bad_hex() {
        assert!(matches!(
            Hash256::from_display_hex("zz"),
            Err(DecodeError::Invalid(_))
        ));
        assert!(matches!(
            Hash256::from_display_hex("ab"),
            Err(DecodeError::Invalid(_))
        ));
    }

    #[test]
    fn hash256_wire_roundtrip() {
        let h = Hash256::of(b"payload");
        let mut e = Encoder::new();
        h.encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert_eq!(Hash256::decode(&mut d).unwrap(), h);
        assert!(d.is_finished());
    }

    #[test]
    fn hash160_roundtrip_and_display() {
        let h = Hash160::of(b"key material");
        assert_eq!(h.to_string().len(), 40);
        assert_eq!(Hash160::from_display_hex(&h.to_string()).unwrap(), h);
        let mut e = Encoder::new();
        h.encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert_eq!(Hash160::decode(&mut d).unwrap(), h);
    }

    #[test]
    fn hash160_of_known_key() {
        // hash160 of the ASCII string "abc" (vector above): the stored bytes
        // are the natural digest; display is reversed.
        let h = Hash160::of(b"abc");
        assert_eq!(h.to_string(), "33dce478a942391c98a36aa5d74424148ce91bbb");
        assert_eq!(
            h.as_bytes(),
            &hex16("bb1be98c142444d7a56aa3981c3942a978e4dc33")
        );
    }

    fn hex16(s: &str) -> [u8; 20] {
        let mut out = [0u8; 20];
        for i in 0..20 {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    // ── P6-X161: the bitcoin_hashes bodies vs the reference above ───────────────

    use proptest::prelude::*;

    proptest! {
        /// The new bodies equal the hand-written reference byte for byte on
        /// random inputs of 0 to 10,000 bytes (proptest default case count).
        #[test]
        fn bodies_match_reference_random_inputs(
            input in proptest::collection::vec(any::<u8>(), 0..=10_000),
        ) {
            assert_eq!(sha256(&input), ref_sha256(&input));
            assert_eq!(sha256d(&input), ref_sha256d(&input));
            assert_eq!(ripemd160(&input), ref_ripemd160(&input));
            assert_eq!(hash160(&input), ref_hash160(&input));
        }
    }

    /// Deterministic coverage of the 55/56/64-byte padding edges (and a few
    /// multi-block lengths) that the random strategy undersamples.
    #[test]
    fn bodies_match_reference_padding_edges() {
        for len in [
            0usize, 1, 2, 54, 55, 56, 57, 62, 63, 64, 65, 127, 128, 129, 255, 256, 1000,
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            assert_eq!(sha256(&data), ref_sha256(&data), "sha256 @ len {len}");
            assert_eq!(sha256d(&data), ref_sha256d(&data), "sha256d @ len {len}");
            assert_eq!(
                ripemd160(&data),
                ref_ripemd160(&data),
                "ripemd160 @ len {len}"
            );
            assert_eq!(hash160(&data), ref_hash160(&data), "hash160 @ len {len}");
        }
    }
}
