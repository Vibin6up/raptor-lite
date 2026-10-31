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
            record_new_quorums(db, &state, &new_state)?;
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
}

/// Record quorums the new state gained over the old one (the diff's
/// `newQuorums`). Mined height stays NULL — `mnlistdiff` carries none
/// (PLAN §5.6); P3-A1-3 resolves it from the commitment transaction.
fn record_new_quorums(db: &Connection, old: &SmlState, new: &SmlState) -> Result<(), SmlError> {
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
    SmlStore::record_quorums(db, &added)
}
