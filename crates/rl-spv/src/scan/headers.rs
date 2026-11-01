//! The verified-header-store abstraction the scanner validates against
//! (P3-A4-3).
//!
//! The scanner only accepts a `merkleblock` whose 80-byte header decodes
//! to a header the wallet already stores and verified (PLAN §5.8: "Each
//! merkleblock must verify (PMT → header merkle root)"). The store is
//! abstracted behind [`HeaderProvider`] so the core stays socket-free and
//! testable; A4-4 implements it over [`crate::store::Store`] /
//! [`crate::chain::HeaderChain`].

use rl_primitives::block::BlockHeader;

/// A store of verified block headers, indexed by height.
pub trait HeaderProvider {
    /// The stored header at `height`, if the store holds it.
    fn header_at(&self, height: u64) -> Option<BlockHeader>;

    /// The highest stored height (the scan upper bound), if any header is
    /// stored.
    fn tip(&self) -> Option<u64>;
}

/// A contiguous in-memory verified-header store: height `i` is
/// `headers[i]`. Used by the scanner tests and available to the A4-4..A4-6
/// wiring for integration tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryHeaders {
    /// Stored headers, index == height (holes impossible: `push` appends).
    headers: Vec<BlockHeader>,
}

impl MemoryHeaders {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            headers: Vec::new(),
        }
    }

    /// Append `header` at the next height; returns the height.
    pub fn push(&mut self, header: BlockHeader) -> u64 {
        let h = self.headers.len() as u64;
        self.headers.push(header);
        h
    }

    /// Number of stored headers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.headers.len()
    }

    /// Whether no header is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }
}

impl HeaderProvider for MemoryHeaders {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.headers.get(height as usize).cloned()
    }

    fn tip(&self) -> Option<u64> {
        (!self.headers.is_empty()).then(|| self.headers.len() as u64 - 1)
    }
}
