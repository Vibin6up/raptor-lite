//! Scan privacy policy (P3-A4-2; PLAN §5.8) — pure functions on top of the
//! BIP37 [`super::BloomFilter`].
//!
//! The wallet's watch set is split across **at least two** scan peers so no
//! single peer ever sees the full element set:
//!
//! - [`WatchSet`] — the elements to watch: the hash160 of each watched
//!   pubkey plus our unspent outpoints (`txid ‖ vout`, wire bytes, 36 bytes).
//!   rl-spv never sees rl-wallet; rl-core fills this in later.
//! - [`partition`] — assigns each real element to exactly one of the given
//!   peers and pads every share with random decoy hash160s, so all shares
//!   carry the same element count and no two shares ever carry the same
//!   full element set (reals are disjoint by construction; decoys are
//!   drawn globally unique).
//! - [`load`] — one full load: a partition plus a **fresh random nTweak**,
//!   i.e. every load differs from the last even for an unchanged watch set.
//! - [`reload_due`] — a reload is due every [`RELOAD_EVERY_BLOCKS`] (500)
//!   scanned blocks and on reconnect.
//!
//! All randomness is caller-supplied ([`RandomSource`]), so the functions
//! are pure and deterministic under a seeded rng.
//!
//! False-positive budget: [`DEFAULT_FP_RATE`] (2 %) is a **per-transaction**
//! target — PLAN §5.8 wants well under one extra delivered tx per block.
//! Core tests every item of a tx (txid, prevouts, every script push) against
//! every peer's filter, and we union what the peers relay, so each filter is
//! sized at the much lower per-element rate from
//! [`per_element_fp_rate`] (P3-A4-8 measurement: a typical Raptoreum tx has
//! ~[`TYPICAL_ITEMS_PER_TX`] items). Every share is padded with decoys to at
//! least [`MIN_SCAN_FILTER_ELEMENTS`] and its filter is then *full* from the
//! first load — an under-filled filter realizes far below the design rate
//! (P3-A4-8: sized-but-empty headroom starved the realized rate to ~0.04 %
//! per tx, destroying the privacy cover; a tiny filter cannot reach the low
//! rate at all).

use rand::TryRng;
use rl_primitives::Hash160;
use rl_primitives::tx::OutPoint;
use std::collections::HashSet;
use std::convert::Infallible;

use super::{BLOOM_UPDATE_NONE, BloomFilter};

/// A non-fallible randomness source for the policy functions.
///
/// Blanket-implemented for every `rand::TryRng` whose error type is
/// [`Infallible`] (e.g. `rand::rngs::StdRng`, `rand::rngs::Pcg32`), so the
/// policy stays pure under a seeded rng while callers may pass any
/// infallible generator.
pub trait RandomSource {
    /// Next random u32.
    fn next_u32(&mut self) -> u32;
    /// Fill `buf` with random bytes.
    fn fill_bytes(&mut self, buf: &mut [u8]);
}

impl<T: TryRng<Error = Infallible>> RandomSource for T {
    #[inline]
    fn next_u32(&mut self) -> u32 {
        match self.try_next_u32() {
            Ok(v) => v,
            // `Infallible` has no values — this arm is unreachable.
            Err(e) => match e {},
        }
    }

    #[inline]
    fn fill_bytes(&mut self, buf: &mut [u8]) {
        match self.try_fill_bytes(buf) {
            Ok(()) => {}
            Err(e) => match e {},
        }
    }
}

/// Default false-positive **budget per transaction** (PLAN §5.8: well under
/// one extra delivered tx per block). It is NOT the per-element rate: each
/// filter element is sized at [`per_element_fp_rate`] so that a typical
/// [`TYPICAL_ITEMS_PER_TX`]-item tx screened by all `n_shares` peers
/// false-positives at about this rate (P3-A4-8 — measured mainnet blocks
/// 208900–209400, 4,626 txs: mean 79.9 items/tx, median 21, max 2068; a
/// per-element 2 % rate delivered ~100 % of txs).
pub const DEFAULT_FP_RATE: f64 = 0.02;

/// Number of items Core tests for one typical Raptoreum transaction in
/// `CBloomFilter::IsRelevantAndUpdate` (src/bloom.cpp:210 @458a069): the
/// txid, every input prevout, every scriptSig push, every scriptPubKey
/// push. Measured mean over 4,626 mainnet txs (blocks 208900–209400,
/// P3-A4-8) — far heavier than Bitcoin's, so per-element rates must be
/// divided by this, not by a handful.
pub const TYPICAL_ITEMS_PER_TX: u32 = 80;

/// Minimum number of elements each share's scan filter is sized for, reached
/// by padding the share's [`Share::decoys`] up to this count in [`partition`]
/// (PLAN §5.8, P3-A4-8). A BIP37 filter realizes its target per-element rate
/// only when its bit and hash-function counts are large enough for Core's
/// discrete formula to express it; below this the truncations floor the bits
/// and a small wallet's 1–4-element filter cannot reach [`per_element_fp_rate`]
/// (a 1-element filter at that rate measures ~13 % per tx — ~24× over the 2 %
/// budget). Padding to this count keeps every filter *full* from the first
/// load, so the realized per-tx false-positive rate is the 2 % privacy cover,
/// not a starved ~0.04 %.
pub const MIN_SCAN_FILTER_ELEMENTS: u32 = 20;

/// Per-element false-positive rate for a load of `n_shares` peer shares:
/// the rate at which each peer's filter must be sized so that a typical
/// [`TYPICAL_ITEMS_PER_TX`]-item transaction is a false positive of the
/// UNION of the peers' filters at [`DEFAULT_FP_RATE`] (2 % per tx).
///
/// Core tests every item of the tx against every peer's filter, and the
/// delivered set is the union across peers, so for small rates
/// `P(tx FP) ≈ n_shares · E · p`. The exact inversion is
/// `p = 1 - (1 - DEFAULT_FP_RATE)^(1 / (n_shares · E))` (each of the
/// `E` independent items must miss all `n_shares` filters).
#[must_use]
pub fn per_element_fp_rate(n_shares: usize) -> f64 {
    let total = n_shares.max(1) as f64 * TYPICAL_ITEMS_PER_TX as f64;
    1.0 - (1.0 - DEFAULT_FP_RATE).powf(1.0 / total)
}

/// A filter reload is due after this many scanned blocks (PLAN §5.8).
pub const RELOAD_EVERY_BLOCKS: u64 = 500;

/// Minimum number of scan peers before any `filterload` is sent — with a
/// single peer one observer would see the wallet's full element set.
pub const MIN_SCAN_PEERS: usize = 2;

/// The elements this wallet watches (PLAN §5.8):
///
/// - `hash160s` — the hash160 of each watched pubkey (20 bytes each);
/// - `outpoints` — our unspent outpoints; each contributes its wire bytes
///   (`txid ‖ vout`: 32-byte txid + 4-byte little-endian vout, 36 bytes).
///
/// rl-spv never sees rl-wallet; rl-core fills this in later.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchSet {
    /// Hash160 of each watched pubkey.
    pub hash160s: Vec<Hash160>,
    /// Our unspent outpoints (`txid ‖ vout`, wire bytes).
    pub outpoints: Vec<OutPoint>,
}

impl WatchSet {
    /// Total number of elements (hash160s + outpoints).
    #[must_use]
    pub fn len(&self) -> usize {
        self.hash160s.len() + self.outpoints.len()
    }

    /// Whether the watch set has no elements at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One scan peer's share of a load: the real elements assigned to it plus
/// random decoys padding it to the load's common element count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share<I> {
    /// The peer this share is sent to (identity chosen by the caller).
    pub peer: I,
    /// Real hash160 elements assigned to this peer.
    pub hash160s: Vec<Hash160>,
    /// Real outpoint elements assigned to this peer.
    pub outpoints: Vec<OutPoint>,
    /// Random decoy hash160s — never equal to any real element of the
    /// watch set, and unique across all shares of the load.
    pub decoys: Vec<Hash160>,
}

impl<I> Share<I> {
    /// Number of filter elements in this share (reals + decoys).
    #[must_use]
    pub fn element_count(&self) -> usize {
        self.hash160s.len() + self.outpoints.len() + self.decoys.len()
    }

    /// Build this share's BIP37 filter for the given `n_tweak` and
    /// per-element false-positive rate: sized for exactly this share's
    /// element count and filled with it (all reals and decoys; Raptor Lite
    /// uses `BLOOM_UPDATE_NONE`, PLAN §5.8). Scan loads use
    /// [`scan_filter`](Self::scan_filter) instead, whose shares are padded to
    /// [`MIN_SCAN_FILTER_ELEMENTS`] so the filter stays full and the
    /// per-transaction budget holds.
    #[must_use]
    pub fn filter(&self, n_tweak: u32, fp_rate: f64) -> BloomFilter {
        let mut f = BloomFilter::new(
            self.element_count() as u32,
            fp_rate,
            n_tweak,
            BLOOM_UPDATE_NONE,
        );
        self.insert_elements(&mut f);
        f
    }

    /// This share's **scan** filter (PLAN §5.8, P3-A4-8): sized for exactly
    /// the share's element count and filled with it, at the given per-element
    /// false-positive rate — pass [`per_element_fp_rate`] of the load's share
    /// count so the union of all peers' filters holds the 2 % per-tx privacy
    /// budget. Shares come from [`partition`], which pads their decoys to at
    /// least [`MIN_SCAN_FILTER_ELEMENTS`], so the filter is *full* from the
    /// first load and realizes that rate (P3-A4-8: leaving empty headroom
    /// starved the realized rate to ~0.04 %, destroying the privacy cover).
    #[must_use]
    pub fn scan_filter(&self, n_tweak: u32, fp_rate: f64) -> BloomFilter {
        let mut f = BloomFilter::new(
            self.element_count() as u32,
            fp_rate,
            n_tweak,
            BLOOM_UPDATE_NONE,
        );
        self.insert_elements(&mut f);
        f
    }

    /// Insert every real element and decoy of this share into `filter`.
    fn insert_elements(&self, filter: &mut BloomFilter) {
        for h in &self.hash160s {
            filter.insert(h.as_bytes());
        }
        for o in &self.outpoints {
            filter.insert(&outpoint_bytes(o));
        }
        for d in &self.decoys {
            filter.insert(d.as_bytes());
        }
    }
}

/// Wire bytes of an outpoint: 32-byte txid (stored order) + 4-byte LE vout —
/// the exact layout `rl_primitives::tx::OutPoint::encode` writes (spec 04).
fn outpoint_bytes(o: &OutPoint) -> [u8; 36] {
    let mut b = [0u8; 36];
    b[..32].copy_from_slice(o.txid.as_bytes());
    b[32..].copy_from_slice(&o.vout.to_le_bytes());
    b
}

/// One full load: a fresh random tweak plus one share per scan peer (same
/// order as the `peers` argument to [`load`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanLoad<I> {
    /// Fresh random `nTweak` — different per load even for an unchanged
    /// watch set.
    pub n_tweak: u32,
    /// One share per scan peer.
    pub shares: Vec<Share<I>>,
}

impl<I> ScanLoad<I> {
    /// Each share's scan filter: sized for the share's padded element count
    /// (≥ [`MIN_SCAN_FILTER_ELEMENTS`]) and fully filled with it, at the
    /// per-element rate from [`per_element_fp_rate`] of this load's share
    /// count — so the union of all peers' filters false-positives a typical
    /// [`TYPICAL_ITEMS_PER_TX`]-item transaction at about
    /// [`DEFAULT_FP_RATE`] (2 % per tx, PLAN §5.8; P3-A4-8).
    #[must_use]
    pub fn filters(&self) -> Vec<BloomFilter> {
        let rate = per_element_fp_rate(self.shares.len());
        self.shares
            .iter()
            .map(|s| s.scan_filter(self.n_tweak, rate))
            .collect()
    }
}

/// Why a load could not be built.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// Fewer than [`MIN_SCAN_PEERS`] scan peers: a `filterload` would hand a
    /// single observer the wallet's full element set.
    #[error("scan needs at least {min} peers, got {have}")]
    TooFewPeers {
        /// How many peers were given.
        have: usize,
        /// [`MIN_SCAN_PEERS`].
        min: usize,
    },
}

/// Split `set`'s elements across the given scan peers (PLAN §5.8).
///
/// - Requires at least [`MIN_SCAN_PEERS`] peers ([`PolicyError::TooFewPeers`]
///   otherwise).
/// - Each real element lands in **exactly one** share (uniform,
///   rejection-sampled assignment — no modulo bias).
/// - Every share is padded with random decoy hash160s up to the fullest
///   share's real-element count, so all shares carry the same element count
///   and the real/decoy ratio is not observable from size.
/// - Decoys are drawn globally unique and never equal to any real element,
///   so no two shares ever carry the same full element set.
/// - An empty `WatchSet` produces no shares (nothing to load).
///
/// `rng` is caller-supplied so the split is pure under a seeded rng.
pub fn partition<I: Clone, R: RandomSource>(
    set: &WatchSet,
    peers: &[I],
    rng: &mut R,
) -> Result<Vec<Share<I>>, PolicyError> {
    if peers.len() < MIN_SCAN_PEERS {
        return Err(PolicyError::TooFewPeers {
            have: peers.len(),
            min: MIN_SCAN_PEERS,
        });
    }
    if set.is_empty() {
        return Ok(Vec::new());
    }
    let n = peers.len();
    let mut shares: Vec<Share<I>> = peers
        .iter()
        .map(|p| Share {
            peer: p.clone(),
            hash160s: Vec::new(),
            outpoints: Vec::new(),
            decoys: Vec::new(),
        })
        .collect();

    // Assign each real element to exactly one peer.
    for h in &set.hash160s {
        shares[uniform(rng, n)].hash160s.push(*h);
    }
    for o in &set.outpoints {
        shares[uniform(rng, n)].outpoints.push(*o);
    }

    // Common element count = the fullest share's real elements, raised to
    // [`MIN_SCAN_FILTER_ELEMENTS`] so a small wallet's filters stay large
    // enough to realize the per-transaction budget (P3-A4-8).
    let target: usize = shares
        .iter()
        .map(|s| s.hash160s.len() + s.outpoints.len())
        .max()
        .unwrap_or(0)
        .max(MIN_SCAN_FILTER_ELEMENTS as usize);

    // Decoys: globally unique, never equal to any real hash160 element.
    let mut used: HashSet<[u8; 20]> = set.hash160s.iter().map(|h| *h.as_bytes()).collect();
    for s in &mut shares {
        while s.hash160s.len() + s.outpoints.len() + s.decoys.len() < target {
            let mut b = [0u8; 20];
            rng.fill_bytes(&mut b);
            if used.insert(b) {
                s.decoys.push(Hash160::from_stored(b));
            }
        }
    }
    Ok(shares)
}

/// Build one load: [`partition`] plus a fresh random `nTweak` (PLAN §5.8 —
/// "a fresh random nTweak per load"). An empty `WatchSet` yields a load with
/// no shares.
pub fn load<I: Clone, R: RandomSource>(
    set: &WatchSet,
    peers: &[I],
    rng: &mut R,
) -> Result<ScanLoad<I>, PolicyError> {
    let shares = partition(set, peers, rng)?;
    Ok(ScanLoad {
        n_tweak: rng.next_u32(),
        shares,
    })
}

/// A full-set load for single-requester rescan passes (P3-A4-11): every
/// listed peer receives a filter holding **all** of `set`'s elements — no
/// disjoint split, so a lone re-requesting peer's PMT can match every
/// watched element.
///
/// The defence and the third rescan each re-request their window from a
/// single peer. Under [`partition`] that peer would carry only ~1/n of
/// each element's landing spots, so a tx whose delivery was lost in an
/// earlier pass could never re-match and recover — the recovery silently
/// depended on which share the fresh split put the element on. Full-set
/// disclosure to that peer is a deliberate, bounded privacy trade: the
/// peer already took part in the scan, and these loads happen at most
/// twice per scan (defence + third rescan, each over the ≤ 2000-block
/// window).
///
/// Returns no [`PolicyError`]: a one-peer load is exactly what this
/// exists for (the [`MIN_SCAN_PEERS`] privacy floor applies to disjoint
/// splits). Shares are padded with decoys up to
/// [`MIN_SCAN_FILTER_ELEMENTS`] so a small wallet's rescan filter stays
/// *full* like any other load (P3-A4-8), drawn unique and never equal to
/// a real element (same rule as [`partition`]). An empty `WatchSet`
/// yields a load with no shares.
#[must_use]
pub fn load_full<I: Clone, R: RandomSource>(
    set: &WatchSet,
    peers: &[I],
    rng: &mut R,
) -> ScanLoad<I> {
    if set.is_empty() {
        return ScanLoad {
            n_tweak: rng.next_u32(),
            shares: Vec::new(),
        };
    }
    let real = set.hash160s.len() + set.outpoints.len();
    let target = real.max(MIN_SCAN_FILTER_ELEMENTS as usize);
    let mut used: HashSet<[u8; 20]> = set.hash160s.iter().map(|h| *h.as_bytes()).collect();
    let mut decoys: Vec<Hash160> = Vec::new();
    while decoys.len() < target - real {
        let mut b = [0u8; 20];
        rng.fill_bytes(&mut b);
        if used.insert(b) {
            decoys.push(Hash160::from_stored(b));
        }
    }
    let shares = peers
        .iter()
        .map(|p| Share {
            peer: p.clone(),
            hash160s: set.hash160s.clone(),
            outpoints: set.outpoints.clone(),
            decoys: decoys.clone(),
        })
        .collect();
    ScanLoad {
        n_tweak: rng.next_u32(),
        shares,
    }
}

/// Whether a new load is due: every [`RELOAD_EVERY_BLOCKS`] scanned blocks,
/// and immediately on reconnect (PLAN §5.8).
#[must_use]
pub fn reload_due(blocks_since_load: u64, reconnected: bool) -> bool {
    reconnected || blocks_since_load >= RELOAD_EVERY_BLOCKS
}

/// Uniform integer in `0..n` via rejection sampling (no modulo bias — a
/// biased split would concentrate real elements on particular peers).
fn uniform<R: RandomSource>(rng: &mut R, n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let n64 = n as u64;
    let limit = u64::MAX - (u64::MAX % n64);
    loop {
        let v = ((rng.next_u32() as u64) << 32) | rng.next_u32() as u64;
        if v < limit {
            return (v % n64) as usize;
        }
    }
}
