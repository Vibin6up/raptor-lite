//! SML sync (P3-A1-2) — PLAN §5.2 steps 4–5, §5.6.
//!
//! [`SmlSync`] walks from the last verified SML block to `tip − 8`
//! ([`FINALITY_DELAY`]): for each height it fetches the incremental
//! `mnlistdiff` through an [`MnListFetcher`], verifies and applies it with
//! [`apply_diff`] against our stored header at that height, then persists
//! the result through [`SmlStore`]. First run (no stored snapshot) uses
//! base = zero — the full list. A restart resumes from the latest snapshot
//! with one incremental diff per missing height — no full re-fetch.
//!
//! P5-FX-017a: one attempt is robust against a single bad peer or base —
//! peers are rotated (each attempt starts at the next peer, and a reply
//! that fails verification is tried against the next peer in the same
//! attempt), the base falls back down a ladder (latest stored snapshot →
//! newest stored snapshot at or below → zero base, stepped down after two
//! failures from two distinct peers) and every fetch has one overall
//! deadline (60 s diff / 120 s full list) plus a stop-flag check. The
//! rotation and ladder position persist in the store's `meta` table, so
//! the driver's 5 s retries (fresh [`SmlSync`] each time) continue where
//! the previous attempt left off.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rl_bls::Quorum;
use rl_p2p::mn::MnListDiff;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rusqlite::Connection;

use crate::store::Store;

use super::fetch::{DIFF_DEADLINE, MnListFetcher, TcpMnListFetcher, ZERO_BASE_DEADLINE};
use super::store::SmlStore;
use super::{SmlError, SmlState, StoredQuorum, apply_diff};

/// Tip finality buffer: diffs are fetched only up to `tip − 8`
/// (PLAN §5.2 step 4).
pub const FINALITY_DELAY: u64 = 8;

/// A source of stored block headers to cross-check diffs against
/// (PLAN §5.6: each diff is verified with [`apply_diff`] against our stored
/// header at that height).
pub trait SmlHeaderSource: Send {
    /// The stored header at `height`, or `None` when the header sync has not
    /// reached that height yet.
    fn header_at(&self, height: u64) -> Option<BlockHeader>;
}

/// Convenience source over `(height, header)` pairs sorted by ascending
/// height (tests and lightweight callers).
#[derive(Debug)]
pub struct SliceHeaders<'a> {
    pairs: &'a [(u64, BlockHeader)],
}

impl<'a> SliceHeaders<'a> {
    #[must_use]
    pub fn new(pairs: &'a [(u64, BlockHeader)]) -> Self {
        Self { pairs }
    }
}

impl SmlHeaderSource for SliceHeaders<'_> {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.pairs
            .iter()
            .find(|(h, _)| *h == height)
            .map(|(_, h)| *h)
    }
}

/// P6-X25 (X18-R note 2): our stored header at the latest SML row's height,
/// when that row sits below `below` — the pair a sparse caller adds to its
/// [`SliceHeaders`] (the live SML phase's single `(target, header)`, the
/// ChainLock window `nHeight − 8 ..= nHeight`), so that
/// [`SmlSync::state_at`] can test the row against our chain. Without it
/// the P6-X18 chain check cannot disprove a row whose header the source
/// lacks: a latest row left on a replaced block below the target stays the
/// diff base, Core refuses a base off its chain, and every round fails
/// (closed) until a caller with full headers saves forward.
///
/// `None` when no row is stored, the row is the empty state, it is at or
/// above `below` (never a diff base for `below`; at `below` the caller's own
/// pair checks it), or we hold no header there (below the store's base). A
/// row that cannot be read is also `None`: `state_at` reads it next and
/// reports that error itself.
pub fn latest_row_header(store: &mut Store, below: u64) -> Option<(u64, BlockHeader)> {
    let height = u64::from(SmlStore::load_latest(store.db()).ok()??.height());
    if height == 0 || height >= below {
        return None;
    }
    store.read_header(height).map(|header| (height, header))
}

/// SML sync driver (PLAN §5.2 step 4). `F` defaults to
/// [`TcpMnListFetcher`]; tests substitute a stub [`MnListFetcher`].
pub struct SmlSync<F: MnListFetcher = TcpMnListFetcher> {
    fetcher: F,
    /// P5-FX-017a item 3: the overall deadline for one diff fetch (any
    /// non-zero base) — [`DIFF_DEADLINE`] by default.
    diff_deadline: Duration,
    /// Overall deadline for one zero-base fetch (the full list) —
    /// [`ZERO_BASE_DEADLINE`] by default.
    zero_base_deadline: Duration,
}

impl SmlSync<TcpMnListFetcher> {
    /// Production constructor (direct TCP, default timeouts).
    #[must_use]
    pub fn new(magic: [u8; 4]) -> Self {
        Self::with_fetcher(TcpMnListFetcher::new(magic))
    }
}

impl<F: MnListFetcher> SmlSync<F> {
    /// Build a sync over any [`MnListFetcher`].
    #[must_use]
    pub fn with_fetcher(fetcher: F) -> Self {
        Self {
            fetcher,
            diff_deadline: DIFF_DEADLINE,
            zero_base_deadline: ZERO_BASE_DEADLINE,
        }
    }

    /// Override the overall per-fetch deadlines (P5-FX-017a item 3; tests
    /// shorten them — production uses [`DIFF_DEADLINE`] /
    /// [`ZERO_BASE_DEADLINE`]).
    #[must_use]
    pub fn with_fetch_deadlines(mut self, diff: Duration, zero_base: Duration) -> Self {
        self.diff_deadline = diff;
        self.zero_base_deadline = zero_base;
        self
    }

    /// Total wire bytes seen so far (0 for test stubs).
    pub fn bytes_fetched(&self) -> u64 {
        self.fetcher.bytes_fetched()
    }

    /// Sync the SML state up to `tip_height − [`FINALITY_DELAY`]`.
    ///
    /// `db` is the open store connection (`Store::db()`); the state is
    /// loaded from the latest snapshot ([`SmlStore::load_latest`]) — a
    /// fresh state on first run. `headers` supplies the stored headers each
    /// diff is verified against; `peers` are tried in rotation order per
    /// diff — each attempt starts at the next peer (P5-FX-017a item 1), and
    /// a reply that fails verification moves to the next peer in the same
    /// attempt. When a base cannot be extended, the base falls back down
    /// the ladder (item 2). Returns the number of diffs applied (0 when
    /// already up to date).
    pub async fn run<H: SmlHeaderSource>(
        &self,
        db: &Connection,
        headers: &H,
        tip_height: u64,
        peers: &[Endpoint],
    ) -> Result<u32, SmlError> {
        if peers.is_empty() {
            return Err(SmlError::NoPeers);
        }
        let mut state = match SmlStore::load_latest(db)? {
            Some(s) => s,
            None => SmlState::empty(),
        };
        let target = tip_height.saturating_sub(FINALITY_DELAY);
        if state.height() as u64 >= target {
            return Ok(0);
        }
        let mut cursors = SmlCursors::load(db)?;
        let mut applied = 0u32;
        loop {
            let next_h = state.height() as u64 + 1;
            if next_h > target {
                break;
            }
            let header = headers
                .header_at(next_h)
                .ok_or(SmlError::MissingHeader(next_h))?;
            // The base ladder for this height (item 2): rung 0 is the
            // just-applied state (the latest stored snapshot — equal on a
            // restart resume), then the newest stored snapshot at or
            // below the height, then the zero base (full list).
            let ladders = ladder_bases(db, next_h)?;
            let mut rung = cursors.ladder.min(ladders.len() - 1);
            let mut outcome: Option<(SmlState, SmlState)> = None;
            let mut last_err: Option<SmlError> = None;
            while rung < ladders.len() && outcome.is_none() {
                let base = &ladders[rung];
                match self
                    .try_peers(peers, &mut cursors, base, &header, next_h as u32)
                    .await
                {
                    Ok(st) => outcome = Some((st, base.clone())),
                    Err(e) => {
                        last_err = Some(e);
                        // Step the ladder down only after two failures on
                        // this base from two distinct peers; otherwise the
                        // next attempt retries this base from the rotated
                        // peer.
                        if cursors.distinct_failures(base) >= SmlCursors::STEP_DOWN_AT {
                            rung += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            match outcome {
                Some((st, base)) => {
                    SmlStore::save(db, &st)?;
                    record_new_quorums(db, &base, &st, next_h as u32)?;
                    state = st;
                    applied += 1;
                    // A success resets the ladder and the failure record.
                    cursors.ladder = 0;
                    cursors.failures.clear();
                    cursors.save(db)?;
                }
                None => {
                    cursors.save(db)?;
                    return Err(last_err.unwrap_or(SmlError::NoPeers));
                }
            }
        }
        Ok(applied)
    }

    /// One peer's fetch, bounded by the overall deadline and raced
    /// against the startup stop flag (P5-FX-017a item 3): a peer that
    /// keeps the link alive (pings) can no longer hold a fetch past
    /// `deadline`, and a stop request ends it within one poll tick.
    async fn fetch_bounded(
        &self,
        endpoint: &Endpoint,
        base: Hash256,
        block: Hash256,
        deadline: Duration,
    ) -> Result<MnListDiff, SmlError> {
        let who = addr_str(endpoint);
        let fut = self.fetcher.fetch_diff(endpoint, base, block);
        tokio::select! {
            res = tokio::time::timeout(deadline, fut) => res
                .map_err(|_| SmlError::Wire {
                    endpoint: who,
                    reason: format!("fetch deadline ({deadline:?}) exceeded"),
                })?,
            _ = stop_signal() => Err(SmlError::Wire {
                endpoint: who,
                reason: "stop requested mid-fetch".to_string(),
            }),
        }
    }

    /// Try each peer once in rotation order from `cursors.rr` (P5-FX-017a
    /// item 1): fetch the diff from `base` to `header.hash()` (bounded by
    /// the per-fetch deadline) and verify it with [`apply_diff`] against
    /// the header. A reply that fails verification is recorded against
    /// that endpoint and the next peer is asked in the SAME attempt — one
    /// bad peer no longer ends the attempt. On success the rotation moves
    /// past the answering peer; on total failure it moves past the
    /// starting peer, so the next attempt starts at the next peer.
    /// `cursors.failures` records which endpoints failed for this base so
    /// the caller can step the base ladder down (item 2).
    async fn try_peers(
        &self,
        peers: &[Endpoint],
        cursors: &mut SmlCursors,
        base: &SmlState,
        header: &BlockHeader,
        height: u32,
    ) -> Result<SmlState, SmlError> {
        let start = cursors.rr % peers.len();
        let deadline = if base.block_hash() == Hash256::ZERO {
            self.zero_base_deadline
        } else {
            self.diff_deadline
        };
        let diff_base = if base.height() == 0 {
            Hash256::ZERO
        } else {
            base.block_hash()
        };
        let key = SmlCursors::base_key(base);
        let mut last_err: Option<SmlError> = None;
        let mut failed: BTreeSet<String> = BTreeSet::new();
        for i in 0..peers.len() {
            let ep = &peers[(start + i) % peers.len()];
            match self
                .fetch_bounded(ep, diff_base, header.hash(), deadline)
                .await
            {
                Ok(diff) => match apply_diff(base, &diff, header, height) {
                    Ok(state) => {
                        cursors.rr = (start + i + 1) % peers.len();
                        return Ok(state);
                    }
                    Err(e) => last_err = Some(e),
                },
                Err(e) => last_err = Some(e),
            }
            failed.insert(addr_str(ep));
        }
        cursors.failures.entry(key).or_default().extend(failed);
        cursors.rr = (start + 1) % peers.len();
        Err(last_err.unwrap_or(SmlError::NoPeers))
    }

    /// Resolve the SML state at `height` (PLAN §5.6 — A2/A5 call this).
    /// Our stored header at `height` is required on every path
    /// ([`SmlError::MissingHeader`] otherwise).
    ///
    /// - If a stored snapshot sits at EXACTLY `height` (the latest row, or
    ///   the newest periodic row at or below it when the latest row is
    ///   beyond it) and its block hash equals our header's hash, it is
    ///   returned as-is: no fetch, no re-verification (`verified == false`,
    ///   no wire bytes). It was verified against that same block when it
    ///   was saved.
    /// - Otherwise exactly one jump diff
    ///   `getmnlistd(nearest stored base, block(height))` is fetched
    ///   (round-robin over `peers`), verified against the stored header at
    ///   `height` (`apply_diff` — both root checks), applied, and returned
    ///   (`verified == true`). New quorums are recorded with `height` as
    ///   their mined height (upper bound: the diff may span many blocks),
    ///   and the resulting state is saved as a forward snapshot (the
    ///   sliding latest row and the periodic cadence behave as in
    ///   [`SmlSync::run`]) so a later run resumes from it.
    ///
    /// The returned state is always the state of OUR block at `height`,
    /// never a nearby height's: [`SmlSync::quorums_at`] caps each quorum's
    /// mined height at `height` (P6-X16), which is Core's pool only because
    /// the state holds exactly the quorums mined on our chain by `height`.
    /// So a covering snapshot below `height` is only ever a diff base, and
    /// a stored snapshot whose block hash differs from our header at its
    /// height (saved on a block a reorg replaced — P6-X18) is skipped as if
    /// it were absent: the fetch then starts from an older snapshot that
    /// is on our chain, or from the full list (zero base). Skipped periodic
    /// rows are left in the store, not deleted; a skipped latest row is
    /// replaced by the state this call fetches (below).
    ///
    /// The latest row is never moved backwards past a row on our chain: a
    /// state fetched for a target below the latest stored height is
    /// returned, not saved — unless the latest row is known to be off our
    /// chain (P6-X25), which the fetched state then replaces.
    pub async fn state_at<H: SmlHeaderSource>(
        &self,
        db: &Connection,
        headers: &H,
        height: u64,
        peers: &[Endpoint],
    ) -> Result<(SmlState, bool), SmlError> {
        if peers.is_empty() {
            return Err(SmlError::NoPeers);
        }
        let header = headers
            .header_at(height)
            .ok_or_else(|| SmlError::MissingHeader(height))?;
        let mut base = Self::base_at(db, headers, height)?;
        if base.height() as u64 == height {
            // P6-X25 (X18-R note 4): served only against the header THIS
            // call holds, not a second `header_at` answer. Height 0 is the
            // fresh state (no block hash to compare, nothing to fetch: the
            // genesis block carries no list), served as before — the live
            // SML phase asks for it while the tip is below FINALITY_DELAY.
            if height == 0 || base.block_hash() == header.hash() {
                return Ok((base, false));
            }
            // Only a source that answered two ways for one height gets
            // here: the row is neither served nor offered as a diff base.
            base = SmlState::empty();
        }
        let mut cursors = SmlCursors::load(db)?;
        let new_state = match self
            .try_peers(peers, &mut cursors, &base, &header, height as u32)
            .await
        {
            Ok(st) => {
                // A success resets the ladder and the failure record.
                cursors.ladder = 0;
                cursors.failures.clear();
                cursors.save(db)?;
                st
            }
            Err(e) => {
                cursors.save(db)?;
                return Err(e);
            }
        };
        record_new_quorums(db, &base, &new_state, height as u32)?;
        // The latest row never moves back past a row on our chain. A row
        // known to be off it (P6-X25, X18-R note 1) is replaced whatever its
        // height, so the next call at that height needs no fetch.
        match SmlStore::load_latest(db)? {
            Some(latest) if latest.height() as u64 >= height && on_our_chain(&latest, headers) => {}
            _ => SmlStore::save(db, &new_state)?,
        }
        Ok((new_state, true))
    }

    /// The active LLMQ commitments of `llmq_type` mined at or before
    /// `height` (PLAN §5.6 — A2/A5 call this): [`SmlSync::state_at`] for the
    /// state, then each commitment's mined height resolved from the
    /// `quorums` table.
    ///
    /// This is Core's active set at that height, which Core caps at
    /// `signingActiveQuorumCount` — the §3.9 pool as it stands. Callers
    /// score every entry and never take from the front: the order is the
    /// wire order (stored hash bytes ascending within the type) and carries
    /// no recency.
    ///
    /// `mined_height` is an upper bound on the quorum's true mined height —
    /// never a sort key for the list: the height of the diff that first
    /// listed the quorum, capped at `height` (P6-X16). The cap is what makes
    /// the pool Core's: every quorum in the verified state at `height` was
    /// mined at or before `height` (Core builds that set with
    /// `GetMinedCommitmentsUntilBlock`, the same call `ScanQuorums` makes
    /// inside `SelectQuorumForSigning`), while the recorded height can be
    /// LATER than `height` — a wallet that first synced the list at block
    /// 885 records every quorum at 885, and a later look back at block 855
    /// (isdlock pass 2, a ChainLock's `nHeight - 8`) would otherwise drop
    /// them from the `mined_height <= h` pool window, leaving a smaller pool
    /// than Core scores. A quorum recorded before P3-A1-3 (NULL row)
    /// reports 0 — the oldest possible height, so it is included in every
    /// window.
    pub async fn quorums_at<H: SmlHeaderSource>(
        &self,
        db: &Connection,
        headers: &H,
        llmq_type: u8,
        height: u64,
        peers: &[Endpoint],
    ) -> Result<Vec<Quorum>, SmlError> {
        let (state, _) = self.state_at(db, headers, height, peers).await?;
        // `state_at` returns the state of our block AT `height` (or fails;
        // P6-X18 checks a stored one's hash), so membership proves "mined at
        // or before `height`".
        let cap = u32::try_from(height).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(state.quorums(llmq_type).len());
        for q in state.quorums(llmq_type) {
            let mined = SmlStore::quorum_mined_height(db, &q.quorum_hash, llmq_type)?;
            out.push(Quorum {
                mined_height: mined.unwrap_or(0).min(cap),
                ..q
            });
        }
        Ok(out)
    }

    /// Actively verify both coinbase roots for `state` at `height`: fetch a
    /// diff from `state`'s base block (zero for a fresh state) to
    /// `block(height)` and run [`apply_diff`]. Returns
    /// `(mn_root_ok, quorum_root_ok)`:
    ///
    /// - `Ok((true, true))` — both roots verify;
    /// - `Ok((false, false))` — the smartnode-list Merkle root mismatched
    ///   (the quorum check does not run after that failure, so both are
    ///   reported false);
    /// - `Ok((true, false))` — the list root verifies but the quorum
    ///   commitment set root mismatched.
    ///
    /// Any other verification failure (wire, base mismatch, PMT shape,
    /// …) is returned as `Err`. Used by `sml_probe` for a snapshot the
    /// run did not itself fetch.
    pub async fn verify_against<H: SmlHeaderSource>(
        &self,
        headers: &H,
        state: &SmlState,
        height: u64,
        peers: &[Endpoint],
    ) -> Result<(bool, bool), SmlError> {
        if peers.is_empty() {
            return Err(SmlError::NoPeers);
        }
        let header = headers
            .header_at(height)
            .ok_or_else(|| SmlError::MissingHeader(height))?;
        let diff_base = if state.height() == 0 {
            Hash256::ZERO
        } else {
            state.block_hash()
        };
        let deadline = if state.height() == 0 {
            self.zero_base_deadline
        } else {
            self.diff_deadline
        };
        // P5-FX-017a item 1: a verification failure moves to the next
        // peer in the same call; wire/deadline/stop errors already do.
        // (No db handle here, so the rotation position is not persisted —
        // the caller's next state_at/run continues the rotation.)
        let mut last_err: Option<SmlError> = None;
        for ep in peers {
            match self
                .fetch_bounded(ep, diff_base, header.hash(), deadline)
                .await
            {
                Ok(diff) => {
                    return match apply_diff(state, &diff, &header, height as u32) {
                        Ok(_) => Ok((true, true)),
                        Err(SmlError::SmlRootMismatch { .. }) => Ok((false, false)),
                        Err(SmlError::QuorumRootMismatch { .. }) => Ok((true, false)),
                        Err(e) => Err(e),
                    };
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or(SmlError::NoPeers))
    }

    /// The base [`SmlSync::state_at`] starts from: the latest stored
    /// snapshot when it is at or below `height` (its true height lives in
    /// the blob, not the row label), else the newest periodic row at or
    /// below `height`, else a fresh state (a zero-base full list). A row
    /// that is not on our chain ([`on_our_chain`]) is skipped (P6-X18).
    fn base_at<H: SmlHeaderSource>(
        db: &Connection,
        headers: &H,
        height: u64,
    ) -> Result<SmlState, SmlError> {
        if let Some(latest) = SmlStore::load_latest(db)?
            && latest.height() as u64 <= height
            && on_our_chain(&latest, headers)
        {
            return Ok(latest);
        }
        match SmlStore::load_newest_at_or_below(db, height as i64)? {
            Some(s) if on_our_chain(&s, headers) => Ok(s),
            _ => Ok(SmlState::empty()),
        }
    }
}

/// P6-X18: whether a stored snapshot is the state of OUR block at its
/// height — its block hash equals our header's there. After a reorg, a
/// snapshot saved on the replaced block holds the other fork's quorums.
///
/// A header the source does not hold (a sparse source such as the live
/// SML phase's single `(target, header)` pair, or a height below a
/// checkpoint-seeded chain) cannot disprove it, so the row stays usable as
/// a diff base: [`apply_diff`] verifies the result against our header at
/// the target height whatever the base, and Core refuses a base off its
/// active chain. The sparse callers therefore add the latest row's own
/// header ([`latest_row_header`], P6-X25). [`SmlSync::state_at`] serves a
/// snapshot without a fetch only after comparing it with the header it
/// holds for the asked height.
fn on_our_chain<H: SmlHeaderSource>(state: &SmlState, headers: &H) -> bool {
    state.height() == 0
        || headers
            .header_at(u64::from(state.height()))
            .is_none_or(|h| h.hash() == state.block_hash())
}

/// P5-FX-017a items 1–2: the sync cursors that make one *attempt* cheap
/// but a *sequence* of attempts robust — persisted in the store's `meta`
/// table so the driver's 5 s retries (each on a fresh [`SmlSync`])
/// continue where the previous attempt left off.
///
/// * `rr` — the peer the NEXT attempt starts at (the last attempt ended
///   having tried from here, so it moves one slot forward; the index is
///   clamped against the current book when used).
/// * `ladder` — the rung of the base fallback ladder the next attempt
///   starts at (0 = the latest stored snapshot — the normal case).
/// * `failures` — per base, the distinct endpoints that already failed
///   for it (keyed by `base_key`); two distinct failures drop that base.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct SmlCursors {
    rr: usize,
    ladder: usize,
    failures: BTreeMap<String, BTreeSet<String>>,
}

impl SmlCursors {
    /// Two distinct peers failing on the same base drops the base.
    const STEP_DOWN_AT: usize = 2;
    /// The `meta` key holding the serialized cursors.
    const META_KEY: &'static str = "sml.cursors.v1";

    /// Serialize a base to its failure-map key (zero base → `"0"`).
    fn base_key(base: &SmlState) -> String {
        if base.height() == 0 {
            "0".to_string()
        } else {
            base.block_hash().to_string()
        }
    }

    /// How many DISTINCT endpoints already failed for `base`.
    fn distinct_failures(&self, base: &SmlState) -> usize {
        self.failures
            .get(&Self::base_key(base))
            .map_or(0, BTreeSet::len)
    }

    fn load(db: &Connection) -> Result<Self, SmlError> {
        let raw: Option<String> = db
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                rusqlite::params![Self::META_KEY],
                |row| row.get::<_, String>(0),
            )
            .ok();
        Ok(match raw {
            Some(raw) => serde_json::from_slice(raw.as_bytes()).unwrap_or_else(|e| {
                eprintln!("sml: corrupt cursors ({e}); resetting");
                Self::default()
            }),
            None => Self::default(),
        })
    }

    fn save(&self, db: &Connection) -> Result<(), SmlError> {
        let raw = serde_json::to_vec(self)
            .map_err(|e| SmlError::CorruptState(format!("cursors serialize: {e}")))?;
        db.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![Self::META_KEY, raw],
        )
        .map(|_| ())
        .map_err(SmlError::Db)
    }
}

/// The base fallback ladder for fetching the diff at `height` (P5-FX-017a
/// item 2):
///
/// 0. the latest stored snapshot — the state the caller will extend
///    (equal to `state` in [`SmlSync::run`] — the zero state on a first run),
/// 1. the newest stored snapshot at or below `height`
///    ([`SmlStore::load_newest_at_or_below`]) — when the latest
///    snapshot's chain of diffs breaks, an older stored snapshot may still
///    be extendable,
/// 2. the zero base (the full list) — always extendable to anything.
///
/// Duplicates collapse to one rung: when the latest stored snapshot IS
/// the newest at or below (the normal case) the ladder is just rungs 0 and
/// 2.
fn ladder_bases(db: &Connection, height: u64) -> Result<Vec<SmlState>, SmlError> {
    let mut out: Vec<SmlState> = Vec::with_capacity(3);
    if let Some(s) = SmlStore::load_latest(db)? {
        out.push(s);
    }
    if let Some(s) = SmlStore::load_newest_at_or_below(db, height as i64)?
        && !out.iter().any(|x| x.block_hash() == s.block_hash())
    {
        out.push(s);
    }
    out.push(SmlState::empty());
    Ok(out)
}

/// Polls the startup stop flag ([`crate::scan::scanner::stop_requested`])
/// every 50 ms until it is set. The flag is thread-local: rl-core's
/// driver publishes it on the startup thread before running the phase,
/// and this future runs on that same thread (`block_on` drives futures on
/// the calling thread), so the poll sees the value the driver published.
async fn stop_signal() {
    loop {
        if crate::scan::scanner::stop_requested() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn addr_str(ep: &Endpoint) -> String {
    format!("{}:{}", ep.host, ep.port)
}

/// Record quorums the new state gained over the old one (the diff's
/// `newQuorums`) with their resolved mined height (`mnlistdiff` carries none
/// — PLAN §5.6): `mined_height` is the terminal height of the diff being
/// applied (exact for per-block application, an upper bound for jump diffs).
fn record_new_quorums(
    db: &Connection,
    old: &SmlState,
    new: &SmlState,
    mined_height: u32,
) -> Result<(), SmlError> {
    let mut added: Vec<(u8, &StoredQuorum)> = Vec::new();
    for (llmq_type, list) in &new.quorums {
        let known = old
            .quorums
            .get(llmq_type)
            .map(|v| {
                v.iter()
                    .map(|q| q.quorum_hash)
                    .collect::<std::collections::BTreeSet<_>>()
            })
            .unwrap_or_default();
        for q in list {
            if !known.contains(&q.quorum_hash) {
                added.push((*llmq_type, q));
            }
        }
    }
    SmlStore::record_quorums(db, &added, mined_height)
}
