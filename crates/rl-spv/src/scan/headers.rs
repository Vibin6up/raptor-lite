//! The verified-header-store abstraction the scanner validates against
//! (P3-A4-3).
//!
//! The scanner only accepts a `merkleblock` whose 80-byte header decodes
//! to a header the wallet already stores and verified (PLAN §5.8: "Each
//! merkleblock must verify (PMT → header merkle root)"). The store is
//! abstracted behind [`HeaderProvider`] so the core stays socket-free and
//! testable; A4-4 implements it over [`crate::store::Store`] /
//! [`crate::chain::HeaderChain`].

use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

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
///
/// The backing vector is shared: every clone is a handle into the same
/// storage, so a scan peer (which borrows a handle for its whole lifetime)
/// keeps resolving new heights as the wallet appends verified headers
/// through any other handle (P3-A5-2 acceptance: the mined step).
#[derive(Clone, Debug, Default)]
pub struct MemoryHeaders {
    /// Stored headers, index == height (holes impossible: `push` appends).
    /// `Arc` makes clones share the store; `RwLock` makes an append
    /// through one handle atomic against reads from a live peer's handle.
    headers: Arc<RwLock<Vec<BlockHeader>>>,
}

impl MemoryHeaders {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            headers: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Append `header` at the next height; returns the height.
    pub fn push(&mut self, header: BlockHeader) -> u64 {
        let mut guard = self.write();
        let h = guard.len() as u64;
        guard.push(header);
        h
    }

    /// Number of stored headers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// Whether no header is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Read lock; a poisoned lock (another thread panicked while holding
    /// it) still yields the intact vector — poisoning never corrupts the
    /// stored headers, so recovery is safe and this never panics.
    fn read(&self) -> RwLockReadGuard<'_, Vec<BlockHeader>> {
        self.headers.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Write lock; see [`MemoryHeaders::read`] on poisoning.
    fn write(&self) -> RwLockWriteGuard<'_, Vec<BlockHeader>> {
        self.headers.write().unwrap_or_else(|e| e.into_inner())
    }
}

impl HeaderProvider for MemoryHeaders {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.read().get(height as usize).cloned()
    }

    fn tip(&self) -> Option<u64> {
        (!self.read().is_empty()).then(|| self.read().len() as u64 - 1)
    }
}
