//! Address book (PLAN §3.14, §5.3): known peers with score and ban state.
//!
//! `rl-p2p` sits below `rl-spv`, so it cannot open `chain.sqlite`. This
//! module defines the [`AddressStore`] trait (load/save known peers with
//! score and ban state) plus an in-memory implementation that
//! [`PeerManager`](super::manager::PeerManager) and the tests use.
//! P2-A2 creates the `peers` table (schema only); P2-A5-1 implements
//! [`AddressStore`] over it and owns the restart-persistence test.
//!
//! Connection priority order (PLAN §3.14): cached good peers → (smartnodes
//! once known) → curated seeds (embedded, see [`super::seeds`]) → DNS seeds
//! → `getaddr` gossip. The tiers are modeled by
//! [`CandidateSource`](super::manager::CandidateSource).

use std::collections::BTreeMap;

use thiserror::Error;

use super::transport::Endpoint;

/// Key under which a record is stored: the endpoint's `host:port` string.
pub fn endpoint_key(ep: &Endpoint) -> String {
    format!("{}:{}", ep.host, ep.port)
}

/// One known peer — the row shape of the future `peers` table (P2-A2).
#[derive(Clone, Debug, PartialEq)]
pub struct PeerRecord {
    /// Connect target (hostname/IP + port).
    pub endpoint: Endpoint,
    /// Service bits learned from `version` (0 = unknown).
    pub services: u64,
    /// Composite score carried across restarts (higher = preferred).
    pub score: f64,
    /// Unix seconds first seen (0 = unknown).
    pub first_seen: u32,
    /// Unix seconds of the last successful handshake (0 = never).
    pub last_handshake: u32,
    /// Unix seconds at which the ban expires (None = not banned).
    pub banned_until: Option<u32>,
    /// Recorded ban reason while banned (see `BadData::as_str`).
    pub ban_reason: Option<String>,
}

impl PeerRecord {
    /// A fresh record for a first-seen endpoint.
    pub fn new(endpoint: Endpoint, now: u32) -> Self {
        Self {
            endpoint,
            services: 0,
            score: 0.0,
            first_seen: now,
            last_handshake: 0,
            banned_until: None,
            ban_reason: None,
        }
    }
}

/// Errors from address-book operations.
#[derive(Debug, Error)]
pub enum AddressStoreError {
    /// Underlying persistence failure (e.g. sqlite I/O in the P2-A5-1 impl).
    #[error("address store persistence: {0}")]
    Persist(String),
}

/// Persistence boundary for the address book.
///
/// Implementations must be usable without side effects on `load`: the
/// in-memory impl returns owned copies; the sqlite impl (P2-A5-1) reads
/// the `peers` table.
pub trait AddressStore {
    /// Load all known peer records.
    fn load(&self) -> Vec<PeerRecord>;

    /// Persist a full snapshot, replacing previous contents.
    fn save(&mut self, records: &[PeerRecord]) -> Result<(), AddressStoreError>;

    /// A clone of the record for `ep`, if present.
    ///
    /// Default: linear scan over [`Self::load`]. Implementations with random
    /// access (in-memory map, sqlite index) override it.
    fn get(&self, ep: &Endpoint) -> Option<PeerRecord> {
        self.load().into_iter().find(|r| r.endpoint == *ep)
    }
}

/// In-memory [`AddressStore`]: a `BTreeMap` keyed by endpoint string.
///
/// Deterministic iteration order (by key) keeps selection stable across
/// runs, which the fill-order tests rely on.
#[derive(Default, Clone)]
pub struct InMemoryAddressStore {
    records: BTreeMap<String, PeerRecord>,
}

impl InMemoryAddressStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from records (duplicates: last write wins per endpoint).
    pub fn from_records(records: impl IntoIterator<Item = PeerRecord>) -> Self {
        let mut s = Self::default();
        for r in records {
            s.set(&r);
        }
        s
    }

    /// Number of stored records.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// True when no records are stored.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// A clone of the record for `ep`, if present.
    pub fn get(&self, ep: &Endpoint) -> Option<PeerRecord> {
        self.records.get(&endpoint_key(ep)).cloned()
    }

    /// Insert or replace one record.
    pub fn set(&mut self, record: &PeerRecord) {
        self.records
            .insert(endpoint_key(&record.endpoint), record.clone());
    }

    /// Remove one record; true if it was present.
    pub fn remove(&mut self, ep: &Endpoint) -> bool {
        self.records.remove(&endpoint_key(ep)).is_some()
    }
}

impl AddressStore for InMemoryAddressStore {
    fn load(&self) -> Vec<PeerRecord> {
        self.records.values().cloned().collect()
    }

    fn save(&mut self, records: &[PeerRecord]) -> Result<(), AddressStoreError> {
        self.records = records
            .iter()
            .map(|r| (endpoint_key(&r.endpoint), r.clone()))
            .collect();
        Ok(())
    }

    fn get(&self, ep: &Endpoint) -> Option<PeerRecord> {
        self.records.get(&endpoint_key(ep)).cloned()
    }
}
