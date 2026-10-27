//! A 256-bit hash value, in the byte order Raptoreum stores it.
//!
//! Byte-order convention (AGENTS.md rule 7, spec 02-headers-pow.md §3.2):
//! the inner bytes are **as stored** — internal little-endian order, exactly
//! what Core produces (`uint256::begin()`) and what `hashPrevBlock` links
//! against. `Display` prints the **reversed** (RPC) byte order, like
//! Raptoreum Core's RPC output. Anything serializing this value must
//! serialize the stored order (`inner()`), never the display form.
//!
//! Provenance note (P0-02): this type lives here because the canonical home,
//! `rl_primitives::hash::Hash256` (card P0-06), was not on `main` when this
//! card ran. Its semantics (reversed display / stored serialization) were
//! chosen to match P0-06's contract exactly so the swap at integration is a
//! mechanical re-export; see `docs/adr/ADR-0002.md` (Consequences) and the
//! comment left on P0-06's card.

/// A 256-bit hash (stored-order bytes; reversed for display, like Core RPC).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hash256([u8; 32]);

impl Hash256 {
    /// Build from the 32 stored-order bytes (internal little-endian).
    pub const fn from_inner(inner: [u8; 32]) -> Self {
        Self(inner)
    }

    /// The 32 stored-order bytes (what Core stores; what gets serialized).
    pub const fn inner(&self) -> &[u8; 32] {
        &self.0
    }

    /// Borrowed stored-order bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Parse 32 stored-order bytes; `None` if the slice is not exactly 32.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    /// The bytes in reversed (RPC display) order.
    #[must_use]
    pub const fn reversed(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut i = 0usize;
        while i < 32 {
            out[i] = self.0[31 - i];
            i += 1;
        }
        out
    }

    /// Reversed (RPC display) order as lowercase hex, 64 chars.
    #[must_use]
    pub fn to_display_hex(&self) -> String {
        let r = self.reversed();
        let mut s = String::with_capacity(64);
        for b in r {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }
}

impl From<[u8; 32]> for Hash256 {
    fn from(inner: [u8; 32]) -> Self {
        Self(inner)
    }
}

impl core::fmt::Display for Hash256 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.to_display_hex())
    }
}

impl core::fmt::Debug for Hash256 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Hash256({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_reversed_hex() {
        // Stored order 000102..1f displays as 1f..020100 (RPC style).
        let mut inner = [0u8; 32];
        for (i, b) in inner.iter_mut().enumerate() {
            *b = i as u8;
        }
        let h = Hash256::from_inner(inner);
        assert_eq!(
            h.to_string(),
            "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100"
        );
        // Stored order round-trips untouched.
        assert_eq!(h.inner(), &inner);
        assert_eq!(h.reversed()[0], 0x1f);
        // All-equal bytes: reversal is identity.
        let e = Hash256::from_inner([0xab; 32]);
        assert_eq!(e.to_string(), "ab".repeat(32));
    }

    #[test]
    fn from_bytes_roundtrip() {
        let mut inner = [0u8; 32];
        inner[31] = 7;
        match Hash256::from_bytes(&inner) {
            Some(h) => assert_eq!(h.inner(), &inner),
            None => panic!("32-byte input must be accepted"),
        }
        assert_eq!(Hash256::from_bytes(&inner[..31]), None);
        let long = [0u8; 33];
        assert_eq!(Hash256::from_bytes(&long), None);
    }

    #[test]
    fn ordering_is_by_stored_bytes() {
        let a = Hash256::from_inner([0u8; 32]);
        let mut b = [0u8; 32];
        b[31] = 1;
        assert!(a < Hash256::from_inner(b));
    }
}
