//! SML sync (P3-A1-2) — PLAN §5.2 steps 4–5, §5.6.
//!
//! [`SmlSync`] walks from the last verified SML block to `tip − 8`
//! ([`FINALITY_DELAY`]): for each height it fetches the incremental
//! `mnlistdiff` through an [`MnListFetcher`] (a failed attempt moves to the
//! next peer), verifies and applies it with [`apply_diff`] against our
//! stored header at that height, then persists the result through
//! [`SmlStore`]. First run (no stored snapshot) uses base = zero — the full
//! list. A restart resumes from the latest snapshot with one incremental
//! diff per missing height — no full re-fetch.

use rl_bls::Quorum;
use rl_p2p::mn::MnListDiff;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rusqlite::Connection;

use super::fetch::{MnListFetcher, TcpMnListFetcher};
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

/// SML sync driver (PLAN §5.2 step 4). `F` defaults to
/// [`TcpMnListFetcher`]; tests substitute a stub [`MnListFetcher`].
pub struct SmlSync<F: MnListFetcher = TcpMnListFetcher> {
    fetcher: F,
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
        Self { fetcher }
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
    /// diff is verified against; `peers` are tried in round-robin per diff
    /// (a failed attempt moves to the next peer). Returns the number of
    /// diffs applied (0 when already up to date).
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
        let mut rr = 0usize;
        let mut applied = 0u32;
        loop {
            let next_h = state.height() as u64 + 1;
            if next_h > target {
                break;
            }
            let header = headers
                .header_at(next_h)
                .ok_or(SmlError::MissingHeader(next_h))?;
            let base = if state.height() == 0 {
                Hash256::ZERO
            } else {
                state.block_hash()
            };
            let diff = self.fetch_one(peers, &mut rr, base, header.hash()).await?;
            let new_state = apply_diff(&state, &diff, &header, next_h as u32)?;
            SmlStore::save(db, &new_state)?;
            record_new_quorums(db, &state, &new_state, next_h as u32)?;
            state = new_state;
            applied += 1;
        }
        Ok(applied)
    }

    /// Fetch one diff, trying each peer once in round-robin order from
    /// `rr` and remembering the last tried position for the next call.
    async fn fetch_one(
        &self,
        peers: &[Endpoint],
        rr: &mut usize,
        base: Hash256,
        block: Hash256,
    ) -> Result<MnListDiff, SmlError> {
        let start = *rr % peers.len();
        let mut last_err = None;
        for i in 0..peers.len() {
            let ep = &peers[(start + i) % peers.len()];
            match self.fetcher.fetch_diff(ep, base, block).await {
                Ok(m) => {
                    *rr = (start + i + 1) % peers.len();
                    return Ok(m);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or(SmlError::NoPeers))
    }

    /// Resolve the SML state at `height` (PLAN §5.6 — A2/A5 call this):
    ///
    /// - If a stored snapshot covers `height` (the latest row, or the newest
    ///   periodic row at or below it when the latest row is beyond it), the
    ///   nearest at-or-below state is returned as-is; no fetch, no
    ///   verification (`verified == false`, no wire bytes).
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
    /// The resolved state is never moved backwards: a target below the
    /// latest stored height is served from the nearest at-or-below
    /// snapshot, never re-fetched.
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
        let base = Self::base_at(db, height)?;
        if base.height() as u64 == height {
            return Ok((base, false));
        }
        let header = headers
            .header_at(height)
            .ok_or_else(|| SmlError::MissingHeader(height))?;
        let diff_base = if base.height() == 0 {
            Hash256::ZERO
        } else {
            base.block_hash()
        };
        let mut rr = 0usize;
        let diff = self
            .fetch_one(peers, &mut rr, diff_base, header.hash())
            .await?;
        let new_state = apply_diff(&base, &diff, &header, height as u32)?;
        record_new_quorums(db, &base, &new_state, height as u32)?;
        match SmlStore::load_latest(db)? {
            Some(latest) if latest.height() as u64 >= height => {} // never move back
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
    /// `mined_height` is the height of the diff that first listed the
    /// quorum, so it is an upper bound on the quorum's true mined height —
    /// never a sort key for the list. A quorum recorded before P3-A1-3
    /// (NULL row) reports 0 — the oldest possible height, so it is included
    /// in every `mined_height <= h` pool window.
    pub async fn quorums_at<H: SmlHeaderSource>(
        &self,
        db: &Connection,
        headers: &H,
        llmq_type: u8,
        height: u64,
        peers: &[Endpoint],
    ) -> Result<Vec<Quorum>, SmlError> {
        let (state, _) = self.state_at(db, headers, height, peers).await?;
        let mut out = Vec::with_capacity(state.quorums(llmq_type).len());
        for q in state.quorums(llmq_type) {
            let mined = SmlStore::quorum_mined_height(db, &q.quorum_hash, llmq_type)?;
            out.push(Quorum {
                mined_height: mined.unwrap_or(0),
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
        let base = if state.height() == 0 {
            Hash256::ZERO
        } else {
            state.block_hash()
        };
        let mut rr = 0usize;
        let diff = self.fetch_one(peers, &mut rr, base, header.hash()).await?;
        match apply_diff(state, &diff, &header, height as u32) {
            Ok(_) => Ok((true, true)),
            Err(SmlError::SmlRootMismatch { .. }) => Ok((false, false)),
            Err(SmlError::QuorumRootMismatch { .. }) => Ok((true, false)),
            Err(e) => Err(e),
        }
    }

    /// The base [`SmlState::state_at`] starts from: the latest stored
    /// snapshot when it is at or below `height` (its true height lives in
    /// the blob, not the row label), else the newest periodic row at or
    /// below `height`, else a fresh state (a zero-base full list).
    fn base_at(db: &Connection, height: u64) -> Result<SmlState, SmlError> {
        if let Some(latest) = SmlStore::load_latest(db)?
            && latest.height() as u64 <= height
        {
            return Ok(latest);
        }
        match SmlStore::load_newest_at_or_below(db, height as i64)? {
            Some(s) => Ok(s),
            None => Ok(SmlState::empty()),
        }
    }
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
