//! Scan privacy policy (P3-A4-2; PLAN §5.8) — pure functions on top of the
//! BIP37 [`crate::bloom::BloomFilter`].
//!
//! The wallet's watch set is split across **at least two** scan peers so no
//! single peer ever sees the full element set:
//!
//! - [`crate::bloom::policy::WatchSet`] — the elements to watch: the hash160 of each watched
//!   pubkey plus our unspent outpoints (`txid ‖ vout`, wire bytes, 36 bytes),
//!   plus each watched key's serialized pubkey (P6-X157: a spend in blocks
//!   already in flight matches by its scriptSig's pubkey).
//!   rl-spv never sees rl-wallet; rl-core fills this in later.
//! - [`crate::bloom::policy::partition`] — assigns each real element to exactly one of the given
//!   peers — the peer whose index is HMAC-SHA256(wallet partition key, element) mod
//!   the peer count ([`crate::bloom::policy::share_of`], P4-A2-3: stable across
//!   loads and runs) — and pads every share with random decoy hash160s, so all
//!   shares carry the same element count and no two shares ever carry the same
//!   full element set (reals are disjoint by construction; decoys are drawn
//!   globally unique).
//! - [`crate::bloom::policy::load`] — one full load: a partition plus a **fresh random nTweak**,
//!   i.e. every load differs from the last even for an unchanged watch set
//!   (only the nTweak and the decoys are random per load; the element split
//!   itself is stable under a fixed partition key, P4-A2-3).
//! - [`crate::bloom::policy::reload_due`] — a reload is due every [`crate::bloom::policy::RELOAD_EVERY_BLOCKS`] (500)
//!   scanned blocks and on reconnect.
//!
//! All randomness is caller-supplied ([`crate::bloom::policy::RandomSource`]), so the functions
//! are pure and deterministic under a seeded rng.
//!
//! False-positive budget: [`crate::bloom::policy::DEFAULT_FP_RATE`] (2 %) is a **per-transaction**
//! target — PLAN §5.8 wants well under one extra delivered tx per block.
//! Core tests every item of a tx (txid, prevouts, every script push) against
//! every peer's filter, and we union what the peers relay, so each filter is
//! sized at the much lower per-element rate from
//! [`crate::bloom::policy::per_element_fp_rate`] (P3-A4-8 measurement: a typical Raptoreum tx has
//! ~[`crate::bloom::policy::TYPICAL_ITEMS_PER_TX`] items). Every share is padded with decoys to at
//! least [`crate::bloom::policy::MIN_SCAN_FILTER_ELEMENTS`] and its filter is then *full* from the
//! first load — an under-filled filter realizes far below the design rate
//! (P3-A4-8: sized-but-empty headroom starved the realized rate to ~0.04 %
//! per tx, destroying the privacy cover; a tiny filter cannot reach the low
//! rate at all).

use bitcoin::hashes::hmac::{Hmac, HmacEngine};
use bitcoin::hashes::sha256::Hash as Sha256;
use bitcoin::hashes::{Hash, HashEngine};
use rand::TryRng;
use rl_primitives::Hash160;
use rl_primitives::hash::hash160;
use rl_primitives::tx::OutPoint;
use std::collections::{BTreeSet, HashMap, HashSet};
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

/// How many seconds a peer that owes heights may go without advancing a
/// requested range before it loses that range to the surviving peers
/// (PLAN §5.3). A peer that keeps the session alive (trickling bytes)
/// never hits the read timeout, so its range would sit with it forever
/// without this rule.
pub const STALL_SECS: u32 = 10;

/// P6-X167: a stall retirement within this many blocks of the one that
/// raised a scan session's stall limit is the same stretch of heavy
/// blocks, and doubles the limit again. The rc3l restore met full ~2 MB
/// blocks at mainnet ~921,550-922,000: a peer whose filter matched many
/// of their ~70 KB txs needed more than [`STALL_SECS`] for one block, was
/// retired at 921,706, and the peers that replaced it were retired again
/// at 921,710. 50 blocks holds both, and a stall far from them starts over.
pub const STALL_NEAR: u64 = 50;

/// P6-X167: the most a scan session's stall limit grows to (see
/// [`STALL_NEAR`]). Three stalls on one stretch take it from
/// [`STALL_SECS`] over 20 s and 40 s to 60 s: a peer that serves a heavy
/// block in under a minute gets through, and one that has truly gone
/// quiet there still loses its range within a minute.
pub const STALL_MAX_SECS: u32 = 60;

/// P6-X167: once a scan session's contiguous frontier is this many blocks
/// past the stall that raised its limit, the limit drops back to
/// [`STALL_SECS`]. The rc3l stretch was ~450 blocks long; past it the
/// blocks are nearly empty again, and a peer that falls silent there is
/// retired after 10 s, as before.
pub const STALL_RESET: u64 = 500;

/// The share, in percent, of a peer's still-unconfirmed heights that
/// [`MIN_SCAN_PEERS`] other live peers (the only other one, with two)
/// must each have confirmed before the peer counts as lagging the group
/// (P6-A2o, P6-X107, PLAN §5.3 companion). 75 rather
/// than 100: a batch three-quarters confirmed by the others is
/// finished, and the peer still owing confirmations is behind the
/// group, not mid round-trip — while a slow-but-honest tail (the last
/// few heights the group itself is still confirming) does not protect
/// a peer whose own confirmations have effectively stopped.
pub const LAG_SHARE_PERCENT: u32 = 75;

/// How long a peer may stay lagging the group — the remaining live
/// peers have confirmed the open share of its batches and it has not
/// caught up — before it loses its range to the survivors, in the same
/// shape as [`STALL_SECS`] (P6-A2o, PLAN §5.3 companion). The dribble
/// hole: a peer that confirms once every ~8 s resets its 10 s
/// total-silence clock on every confirmation and never reaches
/// `STALL_SECS`, so its unconfirmed mask bits hold each batch open until
/// the caller's wall-clock guard kills the sync (evidence: P6-A2l). 30 s
/// is long enough that a peer mid round-trip in a uniformly slow cohort
/// never counts as lagging — a healthy group confirms a 500-block batch
/// in seconds, and an evenly slow group never gets ahead of each other —
/// and short next to the 600 s sync guard that previously absorbed the
/// dribble.
pub const LAG_SECS: u32 = 30;

/// The elements this wallet watches (PLAN §5.8):
///
/// - `hash160s` — the hash160 of each watched pubkey (20 bytes each);
/// - `outpoints` — our unspent outpoints; each contributes its wire bytes
///   (`txid ‖ vout`: 32-byte txid + 4-byte little-endian vout, 36 bytes);
/// - `pubkeys` — each watched key's serialized public key (P6-X157), 33
///   bytes compressed or 65 bytes uncompressed, exactly the form the key's
///   address hashes (so `hash160(pubkey)` is one of `hash160s`).
///
/// Why the pubkeys (P6-X157, owner decision 12-01): a coin found in block N
/// has its outpoint in the filters only from the next reload, and the
/// batches already in flight were requested under the old filter. A P2PKH
/// spend's input carries the outpoint and a scriptSig of sig + pubkey; Core's
/// matcher (`CBloomFilter::IsRelevantAndUpdate`, src/bloom.cpp @458a069)
/// tests every scriptSig push, so with the pubkey in a filter the spend
/// matches whatever the outpoint's state, and the scan books it in the same
/// pass as the coin.
///
/// rl-spv never sees rl-wallet; rl-core fills this in later.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchSet {
    /// Hash160 of each watched pubkey.
    pub hash160s: Vec<Hash160>,
    /// Our unspent outpoints (`txid ‖ vout`, wire bytes) — the client-side
    /// match set; it keeps EVERY coin, keyed or not.
    pub outpoints: Vec<OutPoint>,
    /// Each watched key's serialized pubkey (33 or 65 bytes, the form its
    /// address hashes; P6-X157).
    pub pubkeys: Vec<Vec<u8>>,
    /// The outpoints the filters may leave out (P6-X168): a coin paid to a
    /// P2PKH address whose pubkey is in `pubkeys` in this build. Its spend
    /// pushes that pubkey in its scriptSig and Core's matcher
    /// (`CBloomFilter::IsRelevantAndUpdate`) tests every scriptSig push, so
    /// the filters catch the spend without the outpoint element. Why the
    /// skip exists: BIP37 caps a filter at 36,000 bytes
    /// ([`BloomFilter::MAX_BLOOM_FILTER_SIZE`]); a 128k-coin restore puts
    /// ~32k outpoints per share, the cap hands k=5 and a ~1.4 % per-element
    /// false-positive rate (~70 % of median txs, ~99 % of mean txs
    /// delivered as noise) instead of the 2 % budget — while the spends the
    /// outpoints were for are already delivered by the pubkeys (rc3l run,
    /// the owner's big-wallet restore; the owner, 12-02). Always a subset
    /// of `outpoints`. Only the scan loads skip them; the mempool split
    /// keeps them on two holders (P6-X168-R C2). Defaults to empty, so
    /// every existing constructor and test keeps today's behaviour.
    pub keyed: HashSet<OutPoint>,
}

impl WatchSet {
    /// Total number of elements (hash160s + outpoints + pubkeys).
    #[must_use]
    pub fn len(&self) -> usize {
        self.hash160s.len() + self.outpoints.len() + self.pubkeys.len()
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
    /// Real pubkey elements assigned to this peer (P6-X157): never the
    /// peer that holds the same key's hash160 ([`pubkey_share_of`]).
    pub pubkeys: Vec<Vec<u8>>,
    /// Random decoy hash160s — never equal to any real element of the
    /// watch set, and unique across all shares of the load.
    pub decoys: Vec<Hash160>,
}

impl<I> Share<I> {
    /// Number of real elements in this share (hash160s + outpoints +
    /// pubkeys; the decoys not counted).
    #[must_use]
    pub fn real_count(&self) -> usize {
        self.hash160s.len() + self.outpoints.len() + self.pubkeys.len()
    }

    /// Number of filter elements in this share (reals + decoys).
    #[must_use]
    pub fn element_count(&self) -> usize {
        self.real_count() + self.decoys.len()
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
        for p in &self.pubkeys {
            filter.insert(p);
        }
        for d in &self.decoys {
            filter.insert(d.as_bytes());
        }
    }
}

/// Wire bytes of an outpoint: 32-byte txid (stored order) + 4-byte LE vout —
/// the exact layout `rl_primitives::tx::OutPoint::encode` writes (spec 04).
pub(crate) fn outpoint_bytes(o: &OutPoint) -> [u8; 36] {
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

/// The per-wallet partition key (P4-A2-3, Fable F24): 32 random bytes made
/// once per wallet and stored in the wallet DB settings under
/// `bloom_partition_key` (rl-spv reads it out of `<chain>/wallets/<name>.sqlite`;
/// see [`crate::live`]). It is **not a secret** — it only decorrelates the
/// element split across wallets and, more importantly, makes every element's
/// share a stable function of the wallet, so a persistent peer that sees the
/// wallet's filters over many reloads and runs never learns more than its
/// 1/n share (a random re-partition per load would hand it the whole set
/// within a few syncs).
pub type PartitionKey = [u8; 32];

/// The index (mod `n`) of the peer that carries `element` under `key`
/// (P4-A2-3, Fable F24): the first 8 bytes of
/// HMAC-SHA256(`key`, `element`) read little-endian, reduced mod `n`.
///
/// The same `(key, element, n)` always yields the same index — stable across
/// loads, runs and process restarts, while different wallets (different keys)
/// see different splits. With at most 4 scan peers the reduction bias of the
/// 64-bit digest is ≤ 2⁻⁵⁶, far below any meaningful skew (the old rejection
/// sample guarded a biased *uniform draw*; here the digest is the uniform
/// source).
#[must_use]
pub fn share_of(key: &PartitionKey, element: &[u8], n: usize) -> usize {
    debug_assert!(n > 0, "share_of needs at least one peer");
    let mut engine = HmacEngine::<Sha256>::new(key);
    HashEngine::input(&mut engine, element);
    let digest = <Hmac<Sha256> as Hash>::from_engine(engine).to_byte_array();
    let v = u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    (v % n as u64) as usize
}

/// Whether `len` is a serialized pubkey's length (33 compressed, 65
/// uncompressed). The other filter elements are 20 (hash160) and 36
/// (outpoint) bytes, so the length alone tells a pubkey apart.
#[must_use]
pub fn is_pubkey_len(len: usize) -> bool {
    len == 33 || len == 65
}

/// The index (mod `n`) of the peer that carries the pubkey element `pubkey`
/// (P6-X157, owner decision 12-01): the peer AFTER the one that carries the
/// same key's hash160, `(share_of(key, hash160(pubkey), n) + 1) % n`. A key's
/// pubkey and its hash160 never sit in one filter (n ≥ 2 always, see
/// [`MIN_SCAN_PEERS`]). Like [`share_of`] it depends only on `(key, element,
/// n)`, so the split is stable across loads and runs (P4-A2-3). The pubkey's
/// hash160 is the key's watched hash160 (the address hashes exactly this
/// serialization), so no pairing has to be carried.
#[must_use]
pub fn pubkey_share_of(key: &PartitionKey, pubkey: &[u8], n: usize) -> usize {
    (share_of(key, &hash160(pubkey), n) + 1) % n
}

/// The scan-load holder index of any filter element by its bytes: a pubkey
/// (33 or 65 bytes) goes to [`pubkey_share_of`], a hash160 or an outpoint to
/// [`share_of`]. The scanner's mid-scan `filteradd`s and the audit's holder
/// lookup use it, so they place every element exactly where [`partition`]
/// does.
#[must_use]
pub fn element_share_of(key: &PartitionKey, element: &[u8], n: usize) -> usize {
    if is_pubkey_len(element.len()) {
        pubkey_share_of(key, element, n)
    } else {
        share_of(key, element, n)
    }
}

/// The audit pass's re-salt (P4F-14, finding 023, option 2):
/// HMAC-SHA256(`key`, `"rl-spv-audit-v1"`) — derived from the session
/// partition key, so the audit pass's split differs from the main
/// pass's for the same elements (a match the first answer withheld
/// surfaces in the re-check) while staying stable across sessions of
/// the same wallet.
#[must_use]
pub fn audit_key(key: &PartitionKey) -> PartitionKey {
    let mut engine = HmacEngine::<Sha256>::new(key);
    HashEngine::input(&mut engine, b"rl-spv-audit-v1");
    <Hmac<Sha256> as Hash>::from_engine(engine).to_byte_array()
}

/// The canonical rank of an endpoint under `key` (P4F-14, finding 022):
/// HMAC-SHA256(`key`, `"rl-spv-ep-v1" ‖ endpoint`). The connected
/// scan/mempool peers are ordered by this BEFORE partitioning, so a peer's
/// share becomes a function of its **identity** (its endpoint), not of its
/// slot position in a per-run randomly ordered connect list (F24 half-fixed:
/// the split is keyed per element, but the element→position→peer mapping
/// rotated on every connect, so a persistent peer collected every share
/// across runs — coupon-collector, ≈ n·H(n) sessions for n peers).
#[must_use]
pub fn endpoint_rank(key: &PartitionKey, endpoint: &str) -> [u8; 32] {
    let mut engine = HmacEngine::<Sha256>::new(key);
    HashEngine::input(&mut engine, b"rl-spv-ep-v1");
    HashEngine::input(&mut engine, endpoint.as_bytes());
    <Hmac<Sha256> as Hash>::from_engine(engine).to_byte_array()
}

/// Sort `endpoints` into canonical order under `key` (P4F-14, finding
/// 022): return the original indices sorted by [`endpoint_rank`]. The same
/// SET of endpoints always maps to the same positions — a peer's share
/// changes only when the peer set changes (a death re-partition, which
/// PLAN §5.8 already accepts). The per-run shuffle that decides WHICH
/// peers connect stays upstream of this; only the position mapping is
/// canonicalised.
#[must_use]
pub fn canonical_order(key: &PartitionKey, endpoints: &[String]) -> Vec<usize> {
    let ranks: Vec<([u8; 32], usize)> = endpoints
        .iter()
        .enumerate()
        .map(|(i, ep)| (endpoint_rank(key, ep), i))
        .collect();
    let mut ranked = ranks;
    ranked.sort();
    ranked.into_iter().map(|(_, i)| i).collect()
}

/// Split `set`'s elements across the given scan peers (PLAN §5.8).
///
/// - Requires at least [`MIN_SCAN_PEERS`] peers ([`PolicyError::TooFewPeers`]
///   otherwise).
/// - Each real element lands in **exactly one** share: the peer whose index
///   is [`share_of`](HMAC of the partition key over the element). The split
///   is therefore **stable** for a fixed `key` and peer count — a reload or a
///   fresh process run re-derives the very same shares (P4-A2-3, Fable F24).
/// - A pubkey (P6-X157) lands on the peer after its key's hash160
///   ([`pubkey_share_of`]), so no filter holds both forms of one key. With
///   two peers both then hold one form of each key (a pubkey's holder can
///   hash it): accepted, the spends must be caught (owner decision 12-01).
/// - A keyed outpoint (P6-X168, [`WatchSet::keyed`]) lands in **no** share:
///   its spend is caught by the key's pubkey (which this load does carry),
///   so the element stays out of every scan filter. The share count, the
///   decoy padding, the HMAC split and the pubkey rule are unchanged —
///   they simply see fewer real elements. The mempool split
///   ([`mempool_load_in`]) keeps every outpoint on its two holders.
/// - Every share is padded with random decoy hash160s up to the fullest
///   share's real-element count, so all shares carry the same element count
///   and the real/decoy ratio is not observable from size.
/// - Decoys are drawn globally unique and never equal to any real element,
///   so no two shares ever carry the same full element set.
/// - An empty `WatchSet` produces no shares (nothing to load).
///
/// `rng` supplies the per-load randomness only: the decoys. The element
/// assignment itself is keyed, not drawn.
pub fn partition<I: Clone, R: RandomSource>(
    set: &WatchSet,
    peers: &[I],
    key: &PartitionKey,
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
            pubkeys: Vec::new(),
            decoys: Vec::new(),
        })
        .collect();

    // Assign each real element to exactly one peer — the peer whose share the
    // HMAC gives it (stable under a fixed key, P4-A2-3).
    for h in &set.hash160s {
        shares[share_of(key, h.as_bytes(), n)].hash160s.push(*h);
    }
    for o in &set.outpoints {
        // P6-X168: a keyed outpoint's spend is caught by its pubkey (in a
        // share of this load), so the element never enters a filter — that
        // is what keeps a 128k-coin watch under the 36,000-byte cap.
        if set.keyed.contains(o) {
            continue;
        }
        let bytes = outpoint_bytes(o);
        shares[share_of(key, &bytes, n)].outpoints.push(*o);
    }
    // P6-X157: each pubkey on the peer after its hash160's (privacy: a peer
    // never holds both forms of one key).
    for p in &set.pubkeys {
        shares[pubkey_share_of(key, p, n)].pubkeys.push(p.clone());
    }

    // Common element count = the fullest share's real elements, raised to
    // [`MIN_SCAN_FILTER_ELEMENTS`] so a small wallet's filters stay large
    // enough to realize the per-transaction budget (P3-A4-8).
    let target: usize = shares
        .iter()
        .map(Share::real_count)
        .max()
        .unwrap_or(0)
        .max(MIN_SCAN_FILTER_ELEMENTS as usize);

    // Decoys: globally unique, never equal to any real hash160 element (a
    // 20-byte decoy can never equal a 36-byte outpoint or a 33/65-byte
    // pubkey; a filter does not show element lengths, so decoys stay
    // hash160-sized).
    let mut used: HashSet<[u8; 20]> = set.hash160s.iter().map(|h| *h.as_bytes()).collect();
    for s in &mut shares {
        while s.element_count() < target {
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
/// no shares. The split is stable under the given `key` (P4-A2-3); only the
/// tweak and the decoys change between loads.
pub fn load<I: Clone, R: RandomSource>(
    set: &WatchSet,
    peers: &[I],
    key: &PartitionKey,
    rng: &mut R,
) -> Result<ScanLoad<I>, PolicyError> {
    let shares = partition(set, peers, key, rng)?;
    Ok(ScanLoad {
        n_tweak: rng.next_u32(),
        shares,
    })
}

/// The mempool filter split (PLAN §5.9, P3-B4-8): the shape of
/// [`partition`] EXCEPT that with more than two peers every element lands
/// on exactly TWO peers — the peer whose index is [`share_of`] of the
/// element and its successor mod the peer count (P4F-14, finding 022: both
/// positions derive from the element's HMAC, not from the element's index
/// in the watch vector, so under the callers' canonical peer ordering a
/// peer's relay pair is a function of its identity, stable across
/// reconnects) — because a tx only counts as `Pending` once TWO
/// independent relays have been seen (a §5.8 one-peer split can never
/// satisfy that). With EXACTLY two peers the pair would be both peers —
/// each filter holding the whole set — so each element instead lands on
/// its single stable share (the same HMAC split as the scan load,
/// P4-A2-3, Fable F26). Decoy padding and the fresh `nTweak` follow the
/// scan load.
///
/// Every peer counts as its own /16 here, so the second holder is the
/// successor; [`mempool_load_in`] takes the peers' /16 keys (P6-V43).
pub fn mempool_load<R: RandomSource>(
    watch: &WatchSet,
    n: usize,
    key: &PartitionKey,
    rng: &mut R,
) -> ScanLoad<usize> {
    let networks: Vec<u64> = (0..n as u64).collect();
    mempool_load_in(watch, &networks, key, rng)
}

/// P6-V43 (finding 049): the offset `k` of the mempool split's second
/// holder — an element whose [`share_of`] is `p` also lands on peer
/// `(p + k) % n`. `networks` holds each peer's /16 key in the canonical
/// peer order (the watcher's `with_peer_networks` keys). The watcher counts
/// a second relay only from a different /16, so `k` is the offset that puts
/// the most pairs in different /16s, the smallest such `k` on a tie (every
/// /16 distinct, or all one /16, keeps the successor, `k = 1`).
///
/// A fixed offset keeps the privacy split whole: every peer still holds
/// exactly two of the `n` shares, so no peer sees more of the watch set
/// than with the successor pair, and none sees all of it. Where that bound
/// leaves no fully diverse choice (three peers, two in one /16: the odd
/// peer would have to hold every element) some pairs stay in one /16.
#[must_use]
pub fn mempool_pair_offset(networks: &[u64]) -> usize {
    let n = networks.len();
    let mut best = (0usize, 1usize);
    for k in 1..n {
        let diverse = (0..n)
            .filter(|&p| networks[p] != networks[(p + k) % n])
            .count();
        if diverse > best.0 {
            best = (diverse, k);
        }
    }
    best.1
}

/// [`mempool_load`] over peers whose /16 keys are `networks` (canonical
/// peer order, one key per peer): with more than two peers each element's
/// second holder is [`mempool_pair_offset`] away from its [`share_of`] peer,
/// so its two holders sit in different /16s when the cohort allows (P6-V43,
/// finding 049). Two peers keep the one-share split (each element on ONE
/// peer, so no peer sees the whole watch set); a payment they relay stays
/// `Unverified` until a block, and [`mempool_relay_partners`] lets the
/// watcher say so.
pub fn mempool_load_in<R: RandomSource>(
    watch: &WatchSet,
    networks: &[u64],
    key: &PartitionKey,
    rng: &mut R,
) -> ScanLoad<usize> {
    let n = networks.len();
    debug_assert!(n >= MIN_SCAN_PEERS, "mempool_load needs at least two peers");
    let k = mempool_pair_offset(networks);
    let mut shares: Vec<Share<usize>> = (0..n)
        .map(|i| Share {
            peer: i,
            hash160s: Vec::new(),
            outpoints: Vec::new(),
            pubkeys: Vec::new(),
            decoys: Vec::new(),
        })
        .collect();
    for pk in &watch.pubkeys {
        shares[mempool_pubkey_holder(key, pk, n, k)]
            .pubkeys
            .push(pk.clone());
    }
    for h in &watch.hash160s {
        if n == 2 {
            shares[share_of(key, h.as_bytes(), n)].hash160s.push(*h);
        } else {
            let p = share_of(key, h.as_bytes(), n);
            shares[p].hash160s.push(*h);
            shares[(p + k) % n].hash160s.push(*h);
        }
    }
    for o in &watch.outpoints {
        // P6-X168-R C2: keyed outpoints stay in the mempool filters. Their
        // pubkey sits on one mempool peer only, so without the outpoint a
        // spend (a no-change send from another device) would reach the
        // wallet through one relay and never get a second. The cap the
        // skip fixes is a scan-load problem ([`partition`]).
        if n == 2 {
            let bytes = outpoint_bytes(o);
            shares[share_of(key, &bytes, n)].outpoints.push(*o);
        } else {
            let bytes = outpoint_bytes(o);
            let p = share_of(key, &bytes, n);
            shares[p].outpoints.push(*o);
            shares[(p + k) % n].outpoints.push(*o);
        }
    }
    // Common element count = the fullest share's real elements, raised to
    // [`MIN_SCAN_FILTER_ELEMENTS`] so the per-transaction budget holds
    // (P3-A4-8), exactly like [`partition`].
    let target: usize = shares
        .iter()
        .map(Share::real_count)
        .max()
        .unwrap_or(0)
        .max(MIN_SCAN_FILTER_ELEMENTS as usize);
    let mut used: HashSet<[u8; 20]> = watch.hash160s.iter().map(|h| *h.as_bytes()).collect();
    for s in &mut shares {
        while s.element_count() < target {
            let mut b = [0u8; 20];
            rng.fill_bytes(&mut b);
            if used.insert(b) {
                s.decoys.push(Hash160::from_stored(b));
            }
        }
    }
    ScanLoad {
        n_tweak: rng.next_u32(),
        shares,
    }
}

/// P6-X157: the mempool peer that carries a key's pubkey. The key's hash160
/// sits on `p = share_of(hash160)` alone with two peers, and on `p` and
/// `(p + k) % n` with more ([`mempool_load_in`]); the pubkey goes to the
/// first peer after `p` that holds neither copy of the hash160. With more
/// than two peers that is a third peer. With two it is the other peer, so
/// both peers then hold one form of every key (a pubkey's holder can hash
/// it to the address). That is placed anyway (owner decision 12-01): the
/// spends of the key's coins must be caught. Like the hash160's holders it
/// is a function of `(key, element, peer set)`, stable across loads
/// (P4-A2-3).
fn mempool_pubkey_holder(key: &PartitionKey, pubkey: &[u8], n: usize, k: usize) -> usize {
    let p = share_of(key, &hash160(pubkey), n);
    let second = if n == 2 { p } else { (p + k) % n };
    (1..n)
        .map(|j| (p + j) % n)
        .find(|&q| q != p && q != second)
        // No peer free of the hash160 (the split above never leaves none):
        // the pubkey goes next to its hash160 rather than nowhere, because
        // spends must be caught, and that peer already knows the key.
        .unwrap_or((p + 1) % n)
}

/// P6-V43 (finding 049): for each share of a mempool load (share index =
/// the watcher's peer index), the other shares that hold at least one of
/// the same REAL elements, ascending (decoys are no one's items). A tx
/// first delivered by peer `p` can only be relayed again by `p`'s partners,
/// so when none of them can make a second relay count (none at all, which
/// is the two-peer split, or all in `p`'s /16) the watcher flags the
/// delivery as the only one possible
/// ([`crate::mempool::watch::MempoolWatcher::with_relay_partners`]).
#[must_use]
pub fn mempool_relay_partners(load: &ScanLoad<usize>) -> Vec<Vec<usize>> {
    let n = load.shares.len();
    let mut by_hash: HashMap<[u8; 20], Vec<usize>> = HashMap::new();
    let mut by_outpoint: HashMap<[u8; 36], Vec<usize>> = HashMap::new();
    let mut by_pubkey: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (i, s) in load.shares.iter().enumerate() {
        for h in &s.hash160s {
            by_hash.entry(*h.as_bytes()).or_default().push(i);
        }
        for o in &s.outpoints {
            by_outpoint.entry(outpoint_bytes(o)).or_default().push(i);
        }
        for p in &s.pubkeys {
            by_pubkey.entry(p.as_slice()).or_default().push(i);
        }
    }
    let mut partners: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    for holders in by_hash
        .values()
        .chain(by_outpoint.values())
        .chain(by_pubkey.values())
    {
        for &a in holders {
            for &b in holders {
                if a != b {
                    partners[a].insert(b);
                }
            }
        }
    }
    partners
        .into_iter()
        .map(|s| s.into_iter().collect())
        .collect()
}

/// Whether a new load is due: every [`RELOAD_EVERY_BLOCKS`] scanned blocks,
/// and immediately on reconnect (PLAN §5.8).
#[must_use]
pub fn reload_due(blocks_since_load: u64, reconnected: bool) -> bool {
    reconnected || blocks_since_load >= RELOAD_EVERY_BLOCKS
}

#[cfg(test)]
mod x157_tests {
    //! P6-X157: the watched keys' pubkeys in the scan and mempool filters.

    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rl_primitives::hash::Hash256;

    const KEY: PartitionKey = [0x5a; 32];

    /// `n` keys (every fourth one uncompressed, 65 bytes) with their
    /// hash160s in the same order, plus `outs` outpoints.
    fn keyed_set(n: u8, outs: u8) -> WatchSet {
        let pubkeys: Vec<Vec<u8>> = (0..n)
            .map(|i| match i % 4 {
                3 => [vec![0x04], vec![i; 64]].concat(),
                _ => [vec![0x02 | (i & 1)], vec![i; 32]].concat(),
            })
            .collect();
        WatchSet {
            hash160s: pubkeys
                .iter()
                .map(|p| Hash160::from_stored(hash160(p)))
                .collect(),
            outpoints: (0..outs)
                .map(|i| OutPoint {
                    txid: Hash256::from_stored([i; 32]),
                    vout: u32::from(i),
                })
                .collect(),
            pubkeys,
            // P6-X157's tests exercise today's split: nothing keyed.
            keyed: HashSet::new(),
        }
    }

    fn holders(shares: &[Share<usize>], hit: impl Fn(&Share<usize>) -> bool) -> Vec<usize> {
        shares.iter().filter(|s| hit(s)).map(|s| s.peer).collect()
    }

    /// The pubkeys count in the set, in every share's real and element
    /// counts and so in the filter's size, and each one is in its share's
    /// filter.
    #[test]
    fn x157_pubkeys_are_counted_and_sized() {
        let set = keyed_set(60, 10);
        assert_eq!(set.len(), 130, "hash160s + outpoints + pubkeys");
        let peers = [0usize, 1, 2];
        let load = load(&set, &peers, &KEY, &mut StdRng::seed_from_u64(1)).unwrap();
        let reals: usize = load.shares.iter().map(Share::real_count).sum();
        assert_eq!(reals, set.len(), "every real element in exactly one share");
        let placed: usize = load.shares.iter().map(|s| s.pubkeys.len()).sum();
        assert_eq!(placed, 60, "every pubkey placed once");
        let fullest = load.shares.iter().map(Share::real_count).max().unwrap();
        assert!(
            fullest > MIN_SCAN_FILTER_ELEMENTS as usize,
            "past the padding"
        );
        for s in &load.shares {
            assert_eq!(
                s.element_count(),
                fullest,
                "padded to the fullest share, pubkeys counted"
            );
        }
        let filters = load.filters();
        for (s, f) in load.shares.iter().zip(&filters) {
            let sized = BloomFilter::new(
                s.element_count() as u32,
                per_element_fp_rate(peers.len()),
                load.n_tweak,
                BLOOM_UPDATE_NONE,
            );
            assert_eq!(
                f.data().len(),
                sized.data().len(),
                "sized for the reals incl. pubkeys"
            );
            for p in &s.pubkeys {
                assert!(f.contains(p), "a placed pubkey is in its peer's filter");
            }
        }
    }

    /// A key's pubkey never shares a peer with its hash160: it sits on the
    /// next peer, for every peer count.
    #[test]
    fn x157_pubkey_sits_on_the_peer_after_its_hash160() {
        let set = keyed_set(40, 0);
        for n in 2..=4usize {
            let peers: Vec<usize> = (0..n).collect();
            let shares = partition(&set, &peers, &KEY, &mut StdRng::seed_from_u64(2)).unwrap();
            for (h, p) in set.hash160s.iter().zip(&set.pubkeys) {
                let hs = holders(&shares, |s| s.hash160s.contains(h));
                let ps = holders(&shares, |s| s.pubkeys.contains(p));
                assert_eq!(hs.len(), 1, "n={n}");
                assert_eq!(ps, vec![(hs[0] + 1) % n], "n={n}: the next peer");
                assert_eq!(ps[0], pubkey_share_of(&KEY, p, n));
                assert_eq!(ps[0], element_share_of(&KEY, p, n));
            }
        }
    }

    /// The pubkey split is a function of the key: two loads with different
    /// randomness carry the same real elements on the same peers (only the
    /// tweak and the decoys move).
    #[test]
    fn x157_pubkey_split_is_stable_across_loads() {
        let set = keyed_set(30, 5);
        let peers = [0usize, 1, 2, 3];
        let a = load(&set, &peers, &KEY, &mut StdRng::seed_from_u64(3)).unwrap();
        let b = load(&set, &peers, &KEY, &mut StdRng::seed_from_u64(4)).unwrap();
        assert_ne!(a.n_tweak, b.n_tweak);
        for (x, y) in a.shares.iter().zip(&b.shares) {
            assert_eq!(x.pubkeys, y.pubkeys);
            assert_eq!(x.hash160s, y.hash160s);
            assert_eq!(x.outpoints, y.outpoints);
        }
        let m1 = mempool_load(&set, 3, &KEY, &mut StdRng::seed_from_u64(5));
        let m2 = mempool_load(&set, 3, &KEY, &mut StdRng::seed_from_u64(6));
        for (x, y) in m1.shares.iter().zip(&m2.shares) {
            assert_eq!(x.pubkeys, y.pubkeys);
        }
    }

    /// The mempool split: each pubkey on exactly one peer, never one that
    /// holds a copy of its hash160 (one copy with two peers, two with more,
    /// any /16 mix), and it counts in the shares' sizes.
    #[test]
    fn x157_mempool_pubkey_avoids_both_hash160_copies() {
        let set = keyed_set(40, 4);
        let cohorts: [&[u64]; 5] = [
            &[1, 2],
            &[1, 2, 3],
            &[1, 1, 2],
            &[1, 2, 3, 4],
            &[7, 7, 8, 8, 9],
        ];
        for nets in cohorts {
            let load = mempool_load_in(&set, nets, &KEY, &mut StdRng::seed_from_u64(7));
            for (h, p) in set.hash160s.iter().zip(&set.pubkeys) {
                let hs = holders(&load.shares, |s| s.hash160s.contains(h));
                let ps = holders(&load.shares, |s| s.pubkeys.contains(p));
                assert_eq!(hs.len(), if nets.len() == 2 { 1 } else { 2 }, "{nets:?}");
                assert_eq!(ps.len(), 1, "{nets:?}: one holder");
                assert!(!hs.contains(&ps[0]), "{nets:?}: not beside its hash160");
            }
            let fullest = load.shares.iter().map(Share::real_count).max().unwrap();
            for s in &load.shares {
                assert_eq!(
                    s.element_count(),
                    fullest.max(MIN_SCAN_FILTER_ELEMENTS as usize)
                );
            }
        }
    }
}

#[cfg(test)]
mod x168_tests {
    //! P6-X168: the filters leave out the outpoints the pubkeys already catch.

    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rl_primitives::hash::Hash256;

    const KEY: PartitionKey = [0x5c; 32];

    /// One synthetic 33-byte pubkey for index `i` (distinct for every `i`).
    fn pk(i: u32) -> Vec<u8> {
        let mut b = [0u8; 32];
        b[..4].copy_from_slice(&i.to_le_bytes());
        [vec![0x02], b.to_vec()].concat()
    }

    /// A coin (outpoint) paid to the address of key `i`, distinct for every
    /// `i`.
    fn coin(i: u32) -> OutPoint {
        let mut t = [0u8; 32];
        t[..4].copy_from_slice(&i.to_le_bytes());
        t[4] = 0x68; // never a test txid
        OutPoint {
            txid: Hash256::from_stored(t),
            vout: i,
        }
    }

    /// `n` keys with their hash160s in order plus `outs` coins, coin `i` paid
    /// to key `(i % n)`'s address (a wallet of `n` keys holding `outs` coins).
    fn wallet(n: u32, outs: u32) -> (Vec<Hash160>, Vec<Vec<u8>>, Vec<OutPoint>) {
        let pubkeys: Vec<Vec<u8>> = (0..n).map(pk).collect();
        let hash160s: Vec<Hash160> = pubkeys
            .iter()
            .map(|p| Hash160::from_stored(hash160(p)))
            .collect();
        let outpoints: Vec<OutPoint> = (0..outs).map(coin).collect();
        (hash160s, pubkeys, outpoints)
    }

    fn set(
        hash160s: Vec<Hash160>,
        outpoints: Vec<OutPoint>,
        pubkeys: Vec<Vec<u8>>,
        keyed: HashSet<OutPoint>,
    ) -> WatchSet {
        WatchSet {
            hash160s,
            outpoints,
            pubkeys,
            keyed,
        }
    }

    /// The split: 1,000 P2PKH coins all keyed give scan shares with 0
    /// outpoints and the same hash160s and pubkeys as the unkeyed split; a
    /// mixed set puts only the unkeyed outpoints in the filters. Same three
    /// cases for the mempool split.
    #[test]
    fn x168_keyed_outpoints_stay_out_of_the_split() {
        let (h, pks, coins) = wallet(1000, 1000);
        let all = coins.iter().copied().collect::<HashSet<_>>();
        let half: HashSet<OutPoint> = coins.iter().take(500).copied().collect();
        let unkeyed_half: HashSet<OutPoint> = coins.iter().skip(500).copied().collect();

        let keyed = set(h.clone(), coins.clone(), pks.clone(), all.clone());
        let unkeyed = set(h.clone(), coins.clone(), pks.clone(), HashSet::new());
        let mixed = set(h, coins, pks, half);
        let peers: Vec<usize> = (0..4).collect();

        // --- scan split ---
        let a = partition(&keyed, &peers, &KEY, &mut StdRng::seed_from_u64(1)).unwrap();
        let b = partition(&unkeyed, &peers, &KEY, &mut StdRng::seed_from_u64(1)).unwrap();
        let placed: usize = b.iter().map(|s| s.outpoints.len()).sum();
        assert_eq!(placed, 1000, "unkeyed: every coin in exactly one share");
        for (x, y) in a.iter().zip(&b) {
            assert!(x.outpoints.is_empty(), "keyed: a share holds no outpoint");
            assert_eq!(x.hash160s, y.hash160s, "same hash160s as before");
            assert_eq!(x.pubkeys, y.pubkeys, "same pubkeys as before");
            assert_eq!(
                x.real_count(),
                y.real_count() - y.outpoints.len(),
                "fewer reals"
            );
        }
        let c = partition(&mixed, &peers, &KEY, &mut StdRng::seed_from_u64(2)).unwrap();
        let got: HashSet<OutPoint> = c.iter().flat_map(|s| s.outpoints.iter()).copied().collect();
        assert_eq!(
            got, unkeyed_half,
            "only the unkeyed outpoints in the filters"
        );

        // --- mempool split (two holders per element with >2 peers) ---
        let m1 = mempool_load(&keyed, 4, &KEY, &mut StdRng::seed_from_u64(3));
        let m2 = mempool_load(&unkeyed, 4, &KEY, &mut StdRng::seed_from_u64(3));
        let placed: usize = m2.shares.iter().map(|s| s.outpoints.len()).sum();
        assert_eq!(placed, 2000, "unkeyed: each coin on its two holders");
        // P6-X168-R C2: keyed coins keep both mempool holders.
        for (x, y) in m1.shares.iter().zip(&m2.shares) {
            assert_eq!(x.outpoints, y.outpoints, "keyed: same mempool outpoints");
            assert_eq!(x.hash160s, y.hash160s);
            assert_eq!(x.pubkeys, y.pubkeys);
        }
        let m3 = mempool_load(&mixed, 4, &KEY, &mut StdRng::seed_from_u64(4));
        let got: HashSet<OutPoint> = m3
            .shares
            .iter()
            .flat_map(|s| s.outpoints.iter())
            .copied()
            .collect();
        assert_eq!(got, all, "a mixed set keeps every mempool outpoint");
        // Two peers keep the one-share split; keyed coins stay there too.
        let (h2, pks2, coins2) = wallet(1000, 1000);
        let all2 = coins2.iter().copied().collect::<HashSet<_>>();
        let keyed2 = set(h2, coins2, pks2, all2);
        let m4 = mempool_load(&keyed2, 2, &KEY, &mut StdRng::seed_from_u64(5));
        let placed2: usize = m4.shares.iter().map(|s| s.outpoints.len()).sum();
        assert_eq!(placed2, 1000, "keyed: the two-peer split keeps them too");
    }

    /// The cap: a watch of 130,000 keyed coins over 2,000 keyed addresses
    /// (hash160 + pubkey each) on 4 peers — every share's filter fits under
    /// the 36,000-byte cap at `per_element_fp_rate(4)`; the same set unkeyed
    /// does not. Sized through the existing sizing code, not hand math.
    #[test]
    fn x168_a_130k_coin_watch_stays_under_the_bip37_cap() {
        let (h, pks, coins) = wallet(2000, 130_000);
        let all = coins.iter().copied().collect::<HashSet<_>>();
        let keyed = set(h.clone(), coins.clone(), pks.clone(), all);
        let unkeyed = set(h, coins, pks, HashSet::new());
        let peers: Vec<usize> = (0..4).collect();

        let a = load(&keyed, &peers, &KEY, &mut StdRng::seed_from_u64(9)).unwrap();
        let fa: Vec<BloomFilter> = a.filters();
        for (i, f) in fa.iter().enumerate() {
            assert!(
                f.data().len() < BloomFilter::MAX_BLOOM_FILTER_SIZE as usize,
                "keyed share {i} is {len} bytes",
                len = f.data().len()
            );
        }

        let b = load(&unkeyed, &peers, &KEY, &mut StdRng::seed_from_u64(9)).unwrap();
        let fb: Vec<BloomFilter> = b.filters();
        for (i, f) in fb.iter().enumerate() {
            assert_eq!(
                f.data().len(),
                BloomFilter::MAX_BLOOM_FILTER_SIZE as usize,
                "unkeyed share {i} hits the cap ({len} bytes)",
                len = f.data().len()
            );
        }
    }
}
