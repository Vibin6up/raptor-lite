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
//! are pure and deterministic under a seeded rng. The default false-positive
//! rate is [`DEFAULT_FP_RATE`] (2 %).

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

/// Default false-positive rate for scan filters (PLAN §5.8): 2 %.
pub const DEFAULT_FP_RATE: f64 = 0.02;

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
    /// false-positive rate: every real element and decoy is inserted
    /// (Raptor Lite uses `BLOOM_UPDATE_NONE`, PLAN §5.8).
    #[must_use]
    pub fn filter(&self, n_tweak: u32, fp_rate: f64) -> BloomFilter {
        let mut f = BloomFilter::new(
            self.element_count() as u32,
            fp_rate,
            n_tweak,
            BLOOM_UPDATE_NONE,
        );
        for h in &self.hash160s {
            f.insert(h.as_bytes());
        }
        for o in &self.outpoints {
            f.insert(&outpoint_bytes(o));
        }
        for d in &self.decoys {
            f.insert(d.as_bytes());
        }
        f
    }

    /// [`filter`](Self::filter) at [`DEFAULT_FP_RATE`].
    #[must_use]
    pub fn filter_default(&self, n_tweak: u32) -> BloomFilter {
        self.filter(n_tweak, DEFAULT_FP_RATE)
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
    /// Each share's filter at [`DEFAULT_FP_RATE`], one per peer.
    #[must_use]
    pub fn filters(&self) -> Vec<BloomFilter> {
        self.shares
            .iter()
            .map(|s| s.filter_default(self.n_tweak))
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

    // Common element count = the fullest share's real elements.
    let target: usize = shares
        .iter()
        .map(|s| s.hash160s.len() + s.outpoints.len())
        .max()
        .unwrap_or(0);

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
