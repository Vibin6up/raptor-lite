//! ChainLock (CLSig) acceptance, pinning and live-mode detection
//! (spec 09-llmq-finality §3.9, PLAN §5.7 — card P3-A2-1).
//!
//! A clsig is accepted only when, in order:
//! 1. our header at `nHeight` exists and its hash equals `blockHash`
//!    (raptor-lite checks the header BEFORE the height; Core's
//!    quorums_chainlocks.cpp:105 checks height, then signature, then header);
//! 2. `nHeight >= SIGN_HEIGHT_OFFSET` (8) — Core rejects `startBlockHeight < 0`;
//! 3. the §3.9 pool — `quorums_at(llmq_type, nHeight − 8)` — holds at most
//!    `signingActiveQuorumCount` quorums. Core scores the newest `maxCount`
//!    of whatever exists and signs with fewer when fewer were mined (the
//!    regtest harness forms exactly one quorum and its ChainLocks verify
//!    there); raptor-lite errors only when MORE quorums are available than
//!    Core would score (the A2-1 pinned direction);
//! 4. the scored selected quorum (`select_signing_quorum`) verifies the BLS
//!    signature over `BuildSignHash(llmqType, quorumHash, requestId, blockHash)`;
//! 5. `nHeight` is at least the last accepted ChainLock height.
//!
//! On acceptance the block is pinned ([`HeaderChain::pin`]), stored in the
//! `chainlocks` table (v1 columns, no migration) and a
//! [`ChainEvent::Finalized`] event is produced for the caller to emit.
//!
//! Live state (PLAN §5.7 step 4): live only while the best verified ChainLock
//! is within `cl_live_window` (24) blocks of our tip; otherwise report
//! "not live (last at height N)" and never wait or warn.

use std::time::{SystemTime, UNIX_EPOCH};

use rl_p2p::finality::Clsig;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::events::ChainEvent;
use rl_primitives::hash::Hash256;
use rusqlite::params;
use thiserror::Error;

use crate::chain::{ChainError, HeaderChain};
use crate::params::{ChainlockLlmq, NetworkParams};
use crate::sml::{MnListFetcher, SmlError, SmlHeaderSource, SmlSync, TcpMnListFetcher};
use crate::store::{Store, StoreError};

/// Best-ChainLock fetch over a live peer (PLAN §5.2 step 6).
pub mod fetch;
pub use fetch::{ClsigFetchError, fetch_best_clsig};

/// Errors from ChainLock acceptance.
#[derive(Debug, Error)]
pub enum ChainLockError {
    /// No header at `n_height` in the provided source.
    #[error("no header at height {n_height}")]
    UnknownHeader { n_height: u64 },
    /// A header exists at `n_height` but its hash differs from the clsig's.
    #[error("header at height {n_height} mismatches the clsig block hash")]
    HeaderMismatch { n_height: u64 },
    /// clsig height below the sign-height offset (8) or negative.
    #[error("clsig height {n_height} is below the sign-height offset 8")]
    HeightTooLow { n_height: i32 },
    /// The §3.9 pool holds more quorums than Core would score
    /// (`signingActiveQuorumCount`); undersized pools verify as-is, matching
    /// Core, which signs with whatever exists.
    #[error("active llmq-{llmq_type} pool is {got}, max {want} (signingActiveQuorumCount)")]
    PoolSize {
        llmq_type: u8,
        got: usize,
        want: usize,
    },
    /// No quorum of the type was mined at or below `n_height - 8`.
    #[error("no llmq-{llmq_type} quorum selected for clsig height {n_height}")]
    NoQuorumSelected { llmq_type: u8, n_height: u32 },
    /// The selected quorum's BLS signature failed verification.
    #[error("BLS quorum signature does not verify")]
    BadSignature,
    /// clsig height below the last accepted ChainLock height.
    #[error("clsig height {n_height} is below the last accepted chain-lock height {last}")]
    LowerHeight { n_height: u32, last: u32 },
    /// Fetching/verifying the SML quorum history failed.
    #[error("SML quorum history at height {height}: {source}")]
    QuorumHistory {
        height: u64,
        #[source]
        source: SmlError,
    },
    /// Pinning the accepted block failed.
    #[error("pinning the accepted block: {source}")]
    Pin {
        #[source]
        source: ChainError,
    },
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("sqlite: {0}")]
    Sql(#[from] rusqlite::Error),
}

/// A fully accepted ChainLock: pin and table row are in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedChainLock {
    /// The locked block's hash.
    pub block_hash: Hash256,
    /// clsig `nHeight`.
    pub height: u32,
    /// The quorum that signed, by its `quorumHash` (internal byte order).
    pub quorum_hash: [u8; 32],
    /// Event to emit once the block reaches the tip (spec 09 §3.9).
    pub event: ChainEvent,
}

/// Live-mode report (PLAN §5.7 step 4): never wait, never warn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    /// The best verified ChainLock is within `cl_live_window` of the tip.
    Live,
    /// Outside the window (or no ChainLock has ever been accepted).
    NotLive { last_height: u32 },
}

/// [`SmlHeaderSource`] over our own [`HeaderChain`] (best-chain indexing —
/// `HeaderChain` has no `header_at`).
#[derive(Debug)]
pub struct ChainHeaderSource<'a> {
    chain: &'a HeaderChain,
}

impl<'a> ChainHeaderSource<'a> {
    pub fn new(chain: &'a HeaderChain) -> Self {
        Self { chain }
    }
}

impl SmlHeaderSource for ChainHeaderSource<'_> {
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        let chain = self.chain.best_chain(); // tip first
        let tip = *chain.first()?;
        let tip_height = self.chain.node(tip)?.height?;
        // F19: a chain seeded from checkpoints starts above height 0 (every
        // new mainnet wallet), so `height` may sit below the chain base. A
        // checked subtraction plus a bounds-checked index return None there
        // instead of panicking on an out-of-range element.
        let offset = tip_height.checked_sub(height)?;
        let hash = *chain.get(offset as usize)?;
        self.chain.header(hash).copied()
    }
}

/// ChainLock acceptance state (PLAN §5.7 steps 3–4).
///
/// Owns the [`HeaderChain`] (pinning), the [`Store`] (`chainlocks` table and
/// SML state) and an [`SmlSync`] used to fetch the §3.9 quorum pool on
/// demand.
pub struct ChainLockGuard<F: MnListFetcher = TcpMnListFetcher> {
    llmq: ChainlockLlmq,
    live_window: u32,
    store: Store,
    headers: HeaderChain,
    sml: SmlSync<F>,
    /// Height of the last accepted ChainLock (0 if none).
    last_accepted: u32,
}

impl<F: MnListFetcher> std::fmt::Debug for ChainLockGuard<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainLockGuard")
            .field("llmq", &self.llmq)
            .field("live_window", &self.live_window)
            .field("last_accepted", &self.last_accepted)
            .finish_non_exhaustive()
    }
}

impl<F: MnListFetcher> ChainLockGuard<F> {
    /// Build over an explicit [`SmlSync`] (tests inject a stub fetcher).
    pub fn with_sync(
        net: &NetworkParams,
        store: Store,
        headers: HeaderChain,
        sml: SmlSync<F>,
    ) -> Result<Self, ChainLockError> {
        let last_accepted = last_accepted_height(&store)?;
        Ok(Self {
            llmq: net.chainlock_llmq(),
            live_window: net.cl_live_window,
            store,
            headers,
            sml,
            last_accepted,
        })
    }

    /// Convenience for production: TCP SML fetcher for the network's magic.
    pub fn new(
        net: &NetworkParams,
        magic: [u8; 4],
        store: Store,
        headers: HeaderChain,
    ) -> Result<ChainLockGuard<TcpMnListFetcher>, ChainLockError> {
        ChainLockGuard::with_sync(net, store, headers, SmlSync::new(magic))
    }

    /// Height of the last accepted ChainLock (0 if none).
    pub fn last_accepted(&self) -> u32 {
        self.last_accepted
    }

    /// PLAN §5.7 step 4: live only while the best verified ChainLock is
    /// within `cl_live_window` blocks of the tip.
    pub fn is_live(&self, tip_height: u64) -> bool {
        matches!(self.live_status(tip_height), LiveStatus::Live)
    }

    /// The live report behind [`Self::is_live`] ("not live (last at height N)").
    pub fn live_status(&self, tip_height: u64) -> LiveStatus {
        if self.last_accepted == 0 {
            return LiveStatus::NotLive { last_height: 0 };
        }
        let gap = tip_height.saturating_sub(self.last_accepted as u64);
        if gap <= u64::from(self.live_window) {
            LiveStatus::Live
        } else {
            LiveStatus::NotLive {
                last_height: self.last_accepted,
            }
        }
    }

    /// Accept a clsig (spec 09 §3.9), in the check order documented above.
    ///
    /// `headers` must serve the clsig height (acceptance) and the heights the
    /// SML fetch verifies (the diff block heights); `peers` is the SML fetch
    /// peer list.
    pub async fn check<H: SmlHeaderSource>(
        &mut self,
        clsig: &Clsig,
        headers: &H,
        peers: &[Endpoint],
    ) -> Result<AcceptedChainLock, ChainLockError> {
        let n_height = clsig.height;
        // 1. Our header exists and matches (before any height arithmetic).
        if n_height < 0 {
            return Err(ChainLockError::HeightTooLow { n_height });
        }
        let height = n_height as u64;
        let header = headers
            .header_at(height)
            .ok_or(ChainLockError::UnknownHeader { n_height: height })?;
        if header.hash() != clsig.block_hash {
            return Err(ChainLockError::HeaderMismatch { n_height: height });
        }
        // 2. Sign-height offset (Core: startBlockHeight = nHeight - 8 >= 0).
        if n_height < rl_bls::SIGN_HEIGHT_OFFSET as i32 {
            return Err(ChainLockError::HeightTooLow { n_height });
        }
        // 3. §3.9 pool: quorums_at(type, nHeight - 8). An undersized pool is
        // fine — Core scores the newest maxCount of whatever exists and signs
        // with fewer when fewer were mined (the regtest harness forms exactly
        // one quorum, and its ChainLocks verify against Core); only an
        // oversized pool exceeds what Core would ever score.
        let start = height - u64::from(rl_bls::SIGN_HEIGHT_OFFSET);
        let db = self.store.db();
        let quorums = self
            .sml
            .quorums_at(db, headers, self.llmq.llmq_type, start, peers)
            .await
            .map_err(|source| ChainLockError::QuorumHistory {
                height: start,
                source,
            })?;
        if quorums.len() > self.llmq.signing_pool {
            return Err(ChainLockError::PoolSize {
                llmq_type: self.llmq.llmq_type,
                got: quorums.len(),
                want: self.llmq.signing_pool,
            });
        }
        // 4. Scored selection + BLS verify (score EVERY pool entry; never take
        // from the front — P3-A1-R contract).
        let height32 = n_height as u32;
        let request_id = rl_bls::chainlock_request_id(height32);
        let Some(quorum) = rl_bls::select_signing_quorum(
            self.llmq.llmq_type,
            height32,
            &request_id,
            &quorums,
            self.llmq.signing_pool,
        ) else {
            return Err(ChainLockError::NoQuorumSelected {
                llmq_type: self.llmq.llmq_type,
                n_height: height32,
            });
        };
        let sign_hash = rl_bls::build_sign_hash(
            self.llmq.llmq_type,
            &quorum.quorum_hash,
            &request_id,
            clsig.block_hash.as_bytes(),
        );
        if !rl_bls::verify_legacy(&quorum.public_key, &sign_hash, &clsig.signature) {
            return Err(ChainLockError::BadSignature);
        }
        // 5. Monotonic height against the last accepted ChainLock.
        if height32 < self.last_accepted {
            return Err(ChainLockError::LowerHeight {
                n_height: height32,
                last: self.last_accepted,
            });
        }
        // 6. Pin + store + event.
        self.headers
            .pin(clsig.block_hash)
            .map_err(|source| ChainLockError::Pin { source })?;
        let received_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        db.execute(
            "INSERT OR REPLACE INTO chainlocks \
                 (block_hash, height, quorum_hash, sig, received_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                clsig.block_hash.as_bytes(),
                i64::from(n_height),
                quorum.quorum_hash,
                clsig.signature,
                received_at,
            ],
        )?;
        self.last_accepted = height32;
        Ok(AcceptedChainLock {
            block_hash: clsig.block_hash,
            height: height32,
            quorum_hash: quorum.quorum_hash,
            event: ChainEvent::Finalized(clsig.block_hash),
        })
    }
}

/// Highest `chainlocks.height` (0 when the table is empty).
///
/// Public (P3-B4-10): the live side's fork probe refuses a peer-agreed
/// fork below this height ("never past a ChainLock", PLAN §5.10).
pub fn last_accepted_height(store: &Store) -> Result<u32, ChainLockError> {
    let height = store
        .db()
        .query_row("SELECT MAX(height) FROM chainlocks", (), |r| {
            r.get::<_, Option<i64>>(0)
        })?;
    Ok(u32::try_from(height.unwrap_or(0)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

    use super::*;
    use crate::store::error::U256;
    use rl_primitives::block::BlockHash;

    fn hdr(prev: BlockHash, nonce: u32) -> BlockHeader {
        BlockHeader {
            version: 2,
            prev_block: prev,
            merkle_root: Hash256::of(&[nonce as u8]),
            time: 1,
            bits: 0x207fffff,
            nonce,
        }
    }

    /// A chain that starts above height 0 (F19): base anchor at 100 with two
    /// headers on top — the shape of every new mainnet wallet, which seeds
    /// from checkpoints rather than genesis.
    fn chain_above_base() -> (HeaderChain, BlockHeader, BlockHeader) {
        let mut chain = HeaderChain::with_minimum(0, U256::ZERO);
        let base = Hash256::of(b"chain-base");
        chain.seed_anchor(100, base, U256::from(1_000)).unwrap();
        let h101 = hdr(base, 1);
        let h101_hash = h101.hash();
        chain.connect(&h101).unwrap();
        let h102 = hdr(h101_hash, 2);
        chain.connect(&h102).unwrap();
        (chain, h101, h102)
    }

    #[test]
    fn header_at_returns_headers_within_the_chain() {
        let (chain, h101, h102) = chain_above_base();
        let src = ChainHeaderSource::new(&chain);
        assert_eq!(src.header_at(102), Some(h102));
        assert_eq!(src.header_at(101), Some(h101));
    }

    #[test]
    fn header_at_below_the_chain_base_returns_none() {
        // F19: previously panicked (index out of range) — e.g. a clsig
        // naming height 50 on a chain that starts at 100.
        let (chain, _, _) = chain_above_base();
        let src = ChainHeaderSource::new(&chain);
        assert_eq!(src.header_at(50), None);
        assert_eq!(src.header_at(0), None);
    }

    #[test]
    fn header_at_at_and_above_the_tip_returns_none() {
        let (chain, _, _) = chain_above_base();
        let src = ChainHeaderSource::new(&chain);
        // 100 is the base anchor: no stored header there.
        assert_eq!(src.header_at(100), None);
        assert_eq!(src.header_at(103), None);
    }
}
