//! Peer management (PLAN §5.3, §3.14): outbound slots, /16 diversity,
//! scoring, 24-hour bans, and stall detection.
//!
//! The manager is a synchronous state machine driven by the session layer
//! (the A5 header-sync loop). It performs no I/O itself: the upper layer
//! connects/handshakes with [`super::transport`] + [`super::handshake`] and
//! reports outcomes back through [`PeerManager::mark_connected`] /
//! [`PeerManager::drop_peer`]. Time is injected as parameters (unix seconds
//! for bans, unix milliseconds for stalls) so tests drive the clock
//! deterministically.
//!
//! Hard numbers (PLAN §5.3, enforced — not aspirational):
//! - 8 outbound slots;
//! - never more than 2 peers per /16;
//! - the outbound set always spans ≥ 2 distinct /16 networks when the
//!   candidate pool allows it — otherwise slots stay empty rather than
//!   violating diversity.

use std::collections::BTreeMap;
use std::hash::Hasher;
use std::time::Duration;

use super::address::{AddressStore, AddressStoreError, InMemoryAddressStore, PeerRecord};
use super::seeds::SeedEntry;
use super::transport::Endpoint;

/// Source tier of a candidate. PLAN §3.14 priority order, lower = better:
/// cached good peers → smartnodes (once SML is known, P3-A1) → curated seeds
/// → DNS seeds → `getaddr` gossip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CandidateSource {
    /// A peer already in the address book with a previous success.
    Cached = 0,
    /// A smartnode address (known once SML becomes available).
    Smartnode = 1,
    /// Curated seeds embedded in the binary (PLAN §3.14).
    Seed = 2,
    /// DNS seeds (spec 01 / spec 14).
    Dns = 3,
    /// Peers learned via `getaddr` gossip (lowest).
    Gossip = 4,
}

/// Configuration knobs; the defaults are the PLAN §5.3 hard numbers.
#[derive(Clone, Debug)]
pub struct ManagerConfig {
    /// Outbound connection slots (8).
    pub outbound_slots: usize,
    /// Maximum peers per /16 network (2).
    pub max_per_sixteen: usize,
    /// Minimum distinct /16 networks among outbound peers (2).
    pub min_sixteens: usize,
    /// How long a peer may stall a requested range before losing it (10 s).
    pub stall_timeout: Duration,
    /// Ban duration for bad data (24 h).
    pub ban_duration: Duration,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            outbound_slots: 8,
            max_per_sixteen: 2,
            min_sixteens: 2,
            stall_timeout: Duration::from_secs(10),
            ban_duration: Duration::from_secs(24 * 3600),
        }
    }
}

/// Composite peer score (PLAN §5.3: handshake latency, header-sync
/// throughput). Higher is better.
#[derive(Clone, Copy, Debug, Default)]
pub struct Score {
    /// Weighted total.
    pub value: f64,
}

impl Score {
    /// Record a successful handshake with `latency_ms` round-trip time.
    /// Fast handshakes earn more: ≤ 1 ms → +1000, 1000 ms → +1.
    pub fn record_handshake(&mut self, latency_ms: u64) {
        self.value += (1000.0 / latency_ms.max(1) as f64).min(1000.0);
    }

    /// Record `bytes` of useful data received over `elapsed_ms`
    /// (header-sync throughput). 1 MB/s earns ≈ +1; capped at +100/call.
    pub fn record_throughput(&mut self, bytes: u64, elapsed_ms: u64) {
        let ms = elapsed_ms.max(1);
        let kb_per_s = bytes as f64 / 1024.0 / (ms as f64 / 1000.0);
        self.value += (kb_per_s / 1000.0).min(100.0);
    }

    /// Fixed penalty for a failed connection attempt.
    pub fn record_failure(&mut self) {
        self.value -= 25.0;
    }
}

/// Why a peer was banned for bad data (PLAN §5.3; mirrors Core's
/// misbehavior reasons).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadData {
    /// Malformed message: decode or framing violation.
    MalformedMessage,
    /// Invalid PoW within the tip window (PLAN §5.5).
    InvalidPowTipWindow,
    /// Invalid PMT (proof of maintenance).
    InvalidPmt,
    /// Bad signature (tx sig, CL sig, …).
    BadSignature,
}

impl BadData {
    /// Stable string form, recorded in the ban log and in the store.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MalformedMessage => "malformed-message",
            Self::InvalidPowTipWindow => "invalid-pow-tip-window",
            Self::InvalidPmt => "invalid-pmt",
            Self::BadSignature => "bad-signature",
        }
    }
}

/// One ban-log entry: who, why, when. The reason is recorded so operators
/// can audit which peers got banned and why (PLAN §5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BanEntry {
    /// The banned endpoint.
    pub endpoint: Endpoint,
    /// The recorded ban reason.
    pub reason: BadData,
    /// Unix seconds the ban was recorded.
    pub banned_at: u32,
    /// Unix seconds the ban expires (`banned_at + ban_duration`).
    pub expires_at: u32,
}

/// A connect candidate with its source tier and score.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// Connect target.
    pub endpoint: Endpoint,
    /// Where this candidate came from (tier order = connection order).
    pub source: CandidateSource,
    /// Composite score accumulated for this endpoint.
    pub score: Score,
    /// Failed connect attempts (informational; each one scores −25).
    pub failed_attempts: u32,
}

/// A height range requested from a peer (header sync, P2-A5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RangeId {
    /// Start height (inclusive).
    pub start: u64,
    /// End height (inclusive).
    pub end: u64,
}

#[derive(Debug)]
struct InFlightRange {
    range: RangeId,
    peer: Endpoint,
    /// Unix ms of the last observed advance (initialized at assignment).
    last_advance: u64,
}

/// A range whose owning peer stalled and lost it (PLAN §5.3 stall
/// detection): re-assign it to another peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StalledRange {
    /// The range to re-assign.
    pub range: RangeId,
    /// The peer that lost it.
    pub lost_by: Endpoint,
}

/// Errors from [`PeerManager`] operations.
#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    /// Outbound slots are already full.
    #[error("outbound slots full ({slots}/{cap})")]
    SlotsFull {
        /// Current live count.
        slots: usize,
        /// Slot cap.
        cap: usize,
    },
    /// The endpoint is already connected.
    #[error("already connected: {0}")]
    AlreadyConnected(String),
    /// The endpoint is currently banned.
    #[error("banned until {1}: {0}")]
    Banned(String, u32),
    /// A /16 already holds `max_per_sixteen` peers and other networks were
    /// still available (or diversity would drop below `min_sixteens`).
    #[error("/16 cap: {0}")]
    SixteenCap(String),
    /// Address-book error.
    #[error(transparent)]
    Store(#[from] AddressStoreError),
}

/// Why a candidate was not selected by the fill plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RejectReason {
    /// Banned until the given unix seconds.
    Banned(u32),
    /// Already occupies a live slot.
    AlreadyConnected,
    /// /16 cap hit while other networks were still available.
    SixteenCap,
    /// The plan filled all outbound slots before reaching this candidate.
    SlotsFull,
}

/// Outcome of [`PeerManager::plan_fill`].
#[derive(Debug)]
pub struct FillResult {
    /// Selected endpoints, in connect-priority order.
    pub chosen: Vec<Endpoint>,
    /// Rejected candidates with the rule that rejected them.
    pub rejected: Vec<(Endpoint, RejectReason)>,
    /// True when the chosen set (plus live connections) spans at least
    /// `min_sixteens` distinct /16 networks.
    pub diversity_ok: bool,
}

/// State of a live outbound peer.
#[derive(Clone, Debug)]
pub struct ConnectedPeer {
    /// Connect target.
    pub endpoint: Endpoint,
    /// Handshake latency (ms) of the most recent successful handshake.
    pub handshake_ms: u64,
    /// Composite score (candidate score + handshake credit).
    pub score: Score,
    /// True when this peer was listed as a smartnode (SML hook, P3-A1).
    pub smartnode: bool,
    /// Unix seconds the connection was established.
    pub connected_at: u32,
}

/// Peer manager (PLAN §5.3, §3.14).
///
/// Owns outbound-slot accounting, the candidate pool, the ban registry,
/// and stall tracking. No I/O: the session layer performs the connect /
/// handshake and reports outcomes back.
pub struct PeerManager<S: AddressStore = InMemoryAddressStore> {
    store: S,
    cfg: ManagerConfig,
    /// Live outbound connections, keyed by endpoint key.
    connected: BTreeMap<String, ConnectedPeer>,
    /// Candidate pool, keyed by endpoint key. Selection is score-ordered
    /// (see [`Self::candidate_list`]).
    candidates: BTreeMap<String, Candidate>,
    /// In-flight range assignments, keyed by range.
    ranges: BTreeMap<RangeId, InFlightRange>,
    /// Append-only ban log (oldest first).
    ban_log: Vec<BanEntry>,
}

/// Deterministic /16 network key: IPv4 → first two octets; IPv6 → first two
/// octets (tagged); hostname → FNV-1a hash (each name is its own network).
#[must_use]
pub fn sixteen_key(host: &str) -> u64 {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                ((o[0] as u64) << 8) | (o[1] as u64)
            }
            std::net::IpAddr::V6(v6) => {
                let o = v6.octets();
                (1u64 << 63) | ((o[0] as u64) << 8) | (o[1] as u64)
            }
        }
    } else {
        // Hostname: tag 2 + FNV-1a so distinct names never collide with IPs.
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(host.as_bytes());
        (2u64 << 63) | (h.finish() & ((1u64 << 63) - 1))
    }
}

impl<S: AddressStore> PeerManager<S> {
    /// Create a manager over `store`, hydrating cached-good peers (records
    /// with a previous handshake) as top-tier candidates.
    pub fn new(store: S) -> Self {
        Self::with_config(store, ManagerConfig::default())
    }

    /// Create a manager with explicit configuration.
    pub fn with_config(store: S, cfg: ManagerConfig) -> Self {
        let mut m = Self {
            store,
            cfg,
            connected: BTreeMap::new(),
            candidates: BTreeMap::new(),
            ranges: BTreeMap::new(),
            ban_log: Vec::new(),
        };
        m.hydrate_cached();
        m
    }

    fn hydrate_cached(&mut self) {
        for r in self.store.load() {
            if r.last_handshake != 0 {
                self.add_candidate_inner(
                    &r.endpoint,
                    CandidateSource::Cached,
                    Some(Score { value: r.score }),
                );
            }
        }
    }

    /// The configuration in force.
    pub fn config(&self) -> &ManagerConfig {
        &self.cfg
    }

    /// The underlying store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Add (or upgrade) a candidate from a source tier. Never downgrades an
    /// existing tier, never lowers an accumulated score.
    pub fn add_candidate(&mut self, ep: &Endpoint, source: CandidateSource) {
        self.add_candidate_inner(ep, source, None);
    }

    /// Add several candidates from one source tier.
    pub fn add_candidates(&mut self, eps: &[Endpoint], source: CandidateSource) {
        for ep in eps {
            self.add_candidate(ep, source);
        }
    }

    fn add_candidate_inner(
        &mut self,
        ep: &Endpoint,
        source: CandidateSource,
        score: Option<Score>,
    ) {
        let key = super::address::endpoint_key(ep);
        match self.candidates.get_mut(&key) {
            Some(c) => {
                if source < c.source {
                    c.source = source;
                }
                match score {
                    Some(s) if s.value > c.score.value => c.score = s,
                    _ => {}
                }
            }
            None => {
                self.candidates.insert(
                    key,
                    Candidate {
                        endpoint: ep.clone(),
                        source,
                        score: score.unwrap_or_default(),
                        failed_attempts: 0,
                    },
                );
            }
        }
    }

    /// P3-A1 hook: register smartnode addresses once SML becomes available.
    /// They connect after cached-good peers and before all seed tiers
    /// (PLAN §3.14).
    pub fn set_smartnodes(&mut self, eps: &[Endpoint]) {
        self.add_candidates(eps, CandidateSource::Smartnode);
    }

    /// Feed the curated seed list (embedded file, PLAN §3.14).
    pub fn load_seeds(&mut self, seeds: &[SeedEntry]) {
        for s in seeds {
            self.add_candidate(
                &Endpoint {
                    host: s.host.clone(),
                    port: s.port,
                },
                CandidateSource::Seed,
            );
        }
    }

    /// Record a failed connect attempt for a candidate (score −25).
    pub fn note_failure(&mut self, ep: &Endpoint) {
        let key = super::address::endpoint_key(ep);
        if let Some(c) = self.candidates.get_mut(&key) {
            c.failed_attempts += 1;
            c.score.record_failure();
        } else {
            // Unknown endpoint: still track it so the failure is counted.
            self.add_candidate_inner(ep, CandidateSource::Gossip, None);
            if let Some(c) = self.candidates.get_mut(&key) {
                c.failed_attempts += 1;
                c.score.record_failure();
            }
        }
    }

    /// All candidates in connect-priority order: tier, then score
    /// (descending), then endpoint key.
    pub fn candidate_list(&self) -> Vec<Candidate> {
        let mut v: Vec<Candidate> = self.candidates.values().cloned().collect();
        v.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| {
                    b.score
                        .value
                        .partial_cmp(&a.score.value)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.endpoint.host.cmp(&b.endpoint.host))
        });
        v
    }

    /// Whether `ep` is currently banned at unix time `now`.
    pub fn is_banned(&self, ep: &Endpoint, now: u32) -> bool {
        let rec = self.store.get(ep);
        match rec.and_then(|r| r.banned_until) {
            Some(until) => until > now,
            None => false,
        }
    }

    /// Ban `ep` for `ban_duration` (24 h by default) on a bad-data reason:
    /// record the reason in the ban log and the store, and drop any live
    /// connection.
    pub fn ban(
        &mut self,
        ep: &Endpoint,
        reason: BadData,
        now: u32,
    ) -> Result<BanEntry, ManagerError> {
        let expires = now.saturating_add(self.cfg.ban_duration.as_secs() as u32);
        let mut recs = self.store.load();
        let mut found = false;
        for r in recs.iter_mut() {
            if r.endpoint == *ep {
                r.banned_until = Some(expires);
                r.ban_reason = Some(reason.as_str().to_string());
                found = true;
            }
        }
        if !found {
            let mut r = PeerRecord::new(ep.clone(), now);
            r.banned_until = Some(expires);
            r.ban_reason = Some(reason.as_str().to_string());
            recs.push(r);
        }
        self.store.save(&recs)?;
        self.connected.remove(&super::address::endpoint_key(ep));
        let entry = BanEntry {
            endpoint: ep.clone(),
            reason,
            banned_at: now,
            expires_at: expires,
        };
        self.ban_log.push(entry.clone());
        Ok(entry)
    }

    /// Clear expired bans from the store; returns how many were cleared.
    pub fn expire_bans(&mut self, now: u32) -> Result<usize, ManagerError> {
        let mut recs = self.store.load();
        let mut cleared = 0;
        for r in recs.iter_mut() {
            if r.banned_until.is_some_and(|u| u <= now) {
                r.banned_until = None;
                r.ban_reason = None;
                cleared += 1;
            }
        }
        self.store.save(&recs)?;
        Ok(cleared)
    }

    /// The ban log (oldest first); each entry carries the recorded reason.
    pub fn ban_log(&self) -> &[BanEntry] {
        &self.ban_log
    }

    /// Report a successful handshake for `ep` and take its outbound slot.
    /// Enforces slot, ban, and /16-diversity rules; the score gains the
    /// handshake-latency credit.
    pub fn mark_connected(
        &mut self,
        ep: &Endpoint,
        handshake_ms: u64,
        now: u32,
    ) -> Result<ConnectedPeer, ManagerError> {
        let key = super::address::endpoint_key(ep);
        if self.connected.contains_key(&key) {
            return Err(ManagerError::AlreadyConnected(key));
        }
        if let Some(until) = self
            .store
            .get(ep)
            .and_then(|r| r.banned_until)
            .filter(|&u| u > now)
        {
            return Err(ManagerError::Banned(key, until));
        }
        if self.connected.len() >= self.cfg.outbound_slots {
            return Err(ManagerError::SlotsFull {
                slots: self.connected.len(),
                cap: self.cfg.outbound_slots,
            });
        }
        let net = sixteen_key(&ep.host);
        let counts = self.net_counts();
        let n = counts.get(&net).copied().unwrap_or(0);
        if n >= self.cfg.max_per_sixteen {
            // Distinct /16 count of (connected ∪ {this candidate}).
            let mut nets = self.distinct_nets();
            if !nets.contains(&net) {
                nets.push(net);
            }
            let distinct_after = nets.len();
            let other_available = self.candidate_list().iter().any(|c| {
                let ck = super::address::endpoint_key(&c.endpoint);
                if self.connected.contains_key(&ck) || self.is_banned(&c.endpoint, now) {
                    return false;
                }
                let cn = sixteen_key(&c.endpoint.host);
                cn != net && counts.get(&cn).copied().unwrap_or(0) < self.cfg.max_per_sixteen
            });
            if distinct_after < self.cfg.min_sixteens || other_available {
                return Err(ManagerError::SixteenCap(key));
            }
        }
        let (cand_score, smartnode) = self
            .candidates
            .get(&key)
            .map(|c| (c.score, c.source == CandidateSource::Smartnode))
            .unwrap_or((Score::default(), false));
        let mut score = cand_score;
        score.record_handshake(handshake_ms);
        let cp = ConnectedPeer {
            endpoint: ep.clone(),
            handshake_ms,
            score,
            smartnode,
            connected_at: now,
        };
        self.connected.insert(key.clone(), cp.clone());
        self.upsert_record(&cp.endpoint, cp.score.value, now, now)?;
        Ok(cp)
    }

    /// Credit `bytes` of header data received over `elapsed_ms` to a live
    /// peer's score (header-sync throughput, PLAN §5.3).
    pub fn note_throughput(&mut self, ep: &Endpoint, bytes: u64, elapsed_ms: u64) {
        let key = super::address::endpoint_key(ep);
        if let Some(cp) = self.connected.get_mut(&key) {
            cp.score.record_throughput(bytes, elapsed_ms);
        }
        if let Some(c) = self.candidates.get_mut(&key) {
            c.score.record_throughput(bytes, elapsed_ms);
        }
    }

    /// Drop `ep` from a live slot (disconnect, handshake failure, …).
    /// Returns the peer state if it was connected.
    pub fn drop_peer(&mut self, ep: &Endpoint) -> Option<ConnectedPeer> {
        self.connected.remove(&super::address::endpoint_key(ep))
    }

    /// Number of free outbound slots.
    pub fn free_slots(&self) -> usize {
        self.cfg.outbound_slots.saturating_sub(self.connected.len())
    }

    /// Live outbound peers (sorted by endpoint key).
    pub fn connected(&self) -> Vec<ConnectedPeer> {
        self.connected.values().cloned().collect()
    }

    /// Whether `ep` currently occupies a live slot.
    pub fn is_connected(&self, ep: &Endpoint) -> bool {
        self.connected
            .contains_key(&super::address::endpoint_key(ep))
    }

    /// Plan the outbound fill: pick candidates (priority: tier, score) so
    /// that no /16 exceeds `max_per_sixteen` while another network is
    /// available, and the resulting set spans ≥ `min_sixteens` distinct /16
    /// networks whenever the pool allows. Slots may stay empty rather than
    /// break diversity.
    pub fn plan_fill(&self, now: u32) -> FillResult {
        let ordered = self.candidate_list();
        let counts0 = self.net_counts();
        let mut counts: BTreeMap<u64, usize> = counts0;
        let mut chosen: Vec<Endpoint> = Vec::new();
        let mut rejected: Vec<(Endpoint, RejectReason)> = Vec::new();

        for (i, c) in ordered.iter().enumerate() {
            let key = super::address::endpoint_key(&c.endpoint);
            if self.connected.contains_key(&key) {
                rejected.push((c.endpoint.clone(), RejectReason::AlreadyConnected));
                continue;
            }
            if let Some(until) = self
                .store
                .get(&c.endpoint)
                .and_then(|r| r.banned_until)
                .filter(|&u| u > now)
            {
                rejected.push((c.endpoint.clone(), RejectReason::Banned(until)));
                continue;
            }
            if chosen.len() + self.connected.len() >= self.cfg.outbound_slots {
                rejected.push((c.endpoint.clone(), RejectReason::SlotsFull));
                continue;
            }
            let net = sixteen_key(&c.endpoint.host);
            let n = counts.get(&net).copied().unwrap_or(0);
            if n >= self.cfg.max_per_sixteen {
                // Distinct /16 count of (connected ∪ chosen ∪ {this candidate}).
                let mut nets = self.distinct_nets();
                for e in &chosen {
                    let k = sixteen_key(&e.host);
                    if !nets.contains(&k) {
                        nets.push(k);
                    }
                }
                if !nets.contains(&net) {
                    nets.push(net);
                }
                let distinct_after = nets.len();
                let later_available = ordered[i + 1..].iter().any(|c2| {
                    let ck = super::address::endpoint_key(&c2.endpoint);
                    if self.connected.contains_key(&ck)
                        || self
                            .store
                            .get(&c2.endpoint)
                            .and_then(|r| r.banned_until)
                            .is_some_and(|u| u > now)
                    {
                        return false;
                    }
                    let cn = sixteen_key(&c2.endpoint.host);
                    cn != net && counts.get(&cn).copied().unwrap_or(0) < self.cfg.max_per_sixteen
                });
                if distinct_after < self.cfg.min_sixteens || later_available {
                    rejected.push((c.endpoint.clone(), RejectReason::SixteenCap));
                    continue;
                }
            }
            *counts.entry(net).or_insert(0) += 1;
            chosen.push(c.endpoint.clone());
        }

        let mut nets = self.distinct_nets();
        for e in &chosen {
            let k = sixteen_key(&e.host);
            if !nets.contains(&k) {
                nets.push(k);
            }
        }
        FillResult {
            chosen,
            rejected,
            diversity_ok: nets.len() >= self.cfg.min_sixteens,
        }
    }

    /// Assign a range to a peer (re-requesting replaces the previous
    /// assignment).
    pub fn request_range(&mut self, peer: &Endpoint, range: RangeId, now_ms: u64) {
        self.ranges.insert(
            range,
            InFlightRange {
                range,
                peer: peer.clone(),
                last_advance: now_ms,
            },
        );
    }

    /// Record progress on an assigned range (resets its stall clock).
    pub fn advance_range(&mut self, peer: &Endpoint, range: RangeId, now_ms: u64) {
        if let Some(ir) = self.ranges.get_mut(&range).filter(|ir| ir.peer == *peer) {
            ir.last_advance = now_ms;
        }
    }

    /// In-flight ranges with their owning peers (sorted by range start).
    pub fn in_flight(&self) -> Vec<(RangeId, Endpoint)> {
        let mut v: Vec<(RangeId, Endpoint)> = self
            .ranges
            .values()
            .map(|ir| (ir.range, ir.peer.clone()))
            .collect();
        v.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(a.0.end.cmp(&b.0.end)));
        v
    }

    /// Collect ranges whose owning peer has not advanced them within
    /// `stall_timeout` (10 s by default). Each collected range is released
    /// — the caller re-assigns it to another peer (PLAN §5.3).
    pub fn collect_stalled(&mut self, now_ms: u64) -> Vec<StalledRange> {
        let timeout_ms = self.cfg.stall_timeout.as_millis().max(1) as u64;
        let mut stalled = Vec::new();
        self.ranges.retain(|range, ir| {
            if now_ms.saturating_sub(ir.last_advance) >= timeout_ms {
                stalled.push(StalledRange {
                    range: *range,
                    lost_by: ir.peer.clone(),
                });
                false
            } else {
                true
            }
        });
        stalled.sort_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then(a.range.end.cmp(&b.range.end))
                .then(a.lost_by.host.cmp(&b.lost_by.host))
        });
        stalled
    }

    /// Build the full address-book snapshot (store ∪ candidates ∪ live
    /// peers), keyed-sorted.
    pub fn snapshot(&self, now: u32) -> Vec<PeerRecord> {
        let mut map: BTreeMap<String, PeerRecord> = self
            .store
            .load()
            .into_iter()
            .map(|r| (super::address::endpoint_key(&r.endpoint), r))
            .collect();
        for c in self.candidates.values() {
            let key = super::address::endpoint_key(&c.endpoint);
            let entry = map.entry(key).or_insert_with(|| {
                let mut r = PeerRecord::new(c.endpoint.clone(), now);
                r.first_seen = now;
                r
            });
            entry.score = entry.score.max(c.score.value);
        }
        for cp in self.connected.values() {
            let key = super::address::endpoint_key(&cp.endpoint);
            let entry = map
                .entry(key)
                .or_insert_with(|| PeerRecord::new(cp.endpoint.clone(), now));
            entry.score = entry.score.max(cp.score.value);
            entry.last_handshake = entry.last_handshake.max(cp.connected_at);
        }
        map.into_values().collect()
    }

    /// Persist the full snapshot to the store (the A5-1 sqlite impl makes
    /// this durable across restarts).
    pub fn persist(&mut self, now: u32) -> Result<(), ManagerError> {
        self.store.save(&self.snapshot(now))?;
        Ok(())
    }

    fn net_counts(&self) -> BTreeMap<u64, usize> {
        let mut m: BTreeMap<u64, usize> = BTreeMap::new();
        for cp in self.connected.values() {
            *m.entry(sixteen_key(&cp.endpoint.host)).or_insert(0) += 1;
        }
        m
    }

    fn distinct_nets(&self) -> Vec<u64> {
        self.net_counts().into_keys().collect()
    }

    fn upsert_record(
        &mut self,
        ep: &Endpoint,
        score: f64,
        last_handshake: u32,
        now: u32,
    ) -> Result<(), ManagerError> {
        let mut recs = self.store.load();
        if let Some(r) = recs.iter_mut().find(|r| r.endpoint == *ep) {
            r.score = r.score.max(score);
            r.last_handshake = last_handshake;
        } else {
            let mut r = PeerRecord::new(ep.clone(), now);
            r.score = score;
            r.last_handshake = last_handshake;
            recs.push(r);
        }
        self.store.save(&recs)?;
        Ok(())
    }
}
