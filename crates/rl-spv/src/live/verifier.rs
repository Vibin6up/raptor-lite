//! The production lock verifier for the live mempool phase (P3-B4-8): a
//! synchronous [`LockVerifier`] over A5-1's async [`IsdLockChecker`].
//! P3-A5-2's regtest test kept its own copy of this shape; this module is
//! the lifted one, shared by `LiveNet::mempool` and the live tests.
//!
//! It owns every input (SML engine, store, header pairs, peer list) so it
//! can be `'static` (the watcher stores a `Box<dyn LockVerifier>`); each
//! check builds a temporary checker and runs it on its own single-threaded
//! runtime (the SML jump-diff fetch is the only async work).

use std::sync::{Arc, RwLock};

use rl_p2p::IsdLock;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;

use crate::mempool::watch::LockVerifier;
use crate::mempool::{IsdLockCheck, IsdLockChecker, IsdLockError};
use crate::params::InstantSendLlmq;
use crate::sml::{SliceHeaders, SmlSync, TcpMnListFetcher};
use crate::store::Store;

/// The `(height, header)` pairs the SML header source reads, shared
/// through an `Arc` so the caller can extend the view after a block is
/// mined (a lock arriving after a block verifies against the CURRENT
/// chain tip — its quorum history fetch needs the new headers). The
/// one-shot live mempool phase never extends; the live test does.
pub type HeaderPairs = Arc<RwLock<Vec<(u64, BlockHeader)>>>;

/// A synchronous [`LockVerifier`] bound to one network's InstantSend
/// llmq, one open store and one header view — the full §3.9 check for
/// every `isdlock` the watcher receives.
pub struct IsdLockVerifier {
    sml: SmlSync<TcpMnListFetcher>,
    store: Store,
    is_llmq: InstantSendLlmq,
    headers: HeaderPairs,
    peers: Vec<Endpoint>,
    runtime: tokio::runtime::Runtime,
}

impl IsdLockVerifier {
    /// Build the verifier over `store` (kept open — its `db()` connection
    /// serves the SML quorum-history reads), the `headers` pairs (read as
    /// the quorum-state header source) and the SML fetch `peers` (a jump
    /// diff is fetched only when no stored snapshot covers the sign
    /// height — the wallet runs the SML phase before the mempool one, so
    /// this is normally a stored fast path). Fails only if the per-check
    /// runtime cannot be built.
    pub fn new(
        magic: [u8; 4],
        store: Store,
        is_llmq: InstantSendLlmq,
        headers: HeaderPairs,
        peers: Vec<Endpoint>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            sml: SmlSync::with_fetcher(
                TcpMnListFetcher::new(magic).with_read_timeout(super::SML_READ_TIMEOUT),
            ),
            store,
            is_llmq,
            headers,
            peers,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
    }

    /// The shared header view (a live test extends it after mining; the
    /// production one-shot keeps it fixed for the whole call).
    #[must_use]
    pub fn headers(&self) -> HeaderPairs {
        Arc::clone(&self.headers)
    }
}

impl LockVerifier for IsdLockVerifier {
    fn verify(
        &self,
        isd: &IsdLock,
        cycle_height: u64,
        tip: u64,
    ) -> Result<IsdLockCheck, IsdLockError> {
        // The read guard is held across the async check: the current-thread
        // runtime cannot re-enter this closure, and a concurrent pair
        // extension is simply blocked until the check completes.
        let guard = self.headers.read().unwrap_or_else(|e| e.into_inner());
        let slice = SliceHeaders::new(&guard);
        let checker = IsdLockChecker {
            is_llmq: self.is_llmq,
            sml: &self.sml,
            db: self.store.db(),
            headers: &slice,
            peers: &self.peers,
        };
        self.runtime.block_on(checker.check(isd, cycle_height, tip))
    }

    fn dkg_interval(&self) -> u32 {
        self.is_llmq.dkg_interval
    }
}
