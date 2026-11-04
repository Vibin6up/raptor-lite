//! The production [`SpvSide`] (P3-B4-6, PLAN §5.2/§4.3): a thin adapter
//! over [`rl_spv::live::LiveNet`]. rl-core may depend on rl-spv (PLAN
//! §4.3 layering, xtask deps-check) but not on rl-p2p, so all network
//! code lives in rl-spv and this file only forwards the five chain
//! phases.
//!
//! Scan is wired (P3-B4-7): [`LiveSide::scan`] runs a real BIP37 scan and
//! maps scanner events onto [`SpvEvent`]s. Mempool is wired (P3-B4-8):
//! [`LiveSide::mempool`] runs the one-shot mempool phase over the watch
//! scan kept (PLAN §5.9). `pump` and `extend_watch` stay empty until a
//! later live phase grows the watch while running.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rl_primitives::block::Block;
use rl_primitives::hash::Hash256;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;
use rl_spv::peers::Endpoint;
use rl_spv::scan::scanner::ScanEvent;
use rl_spv::sync::TcpSegmentFetcher;

use crate::api::CoreError;
use crate::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, HiddenFetchError, MempoolPhase, ScanBatch, ScanPhase,
    SpvError, SpvEvent, SpvSide,
};

/// The live SPV side: headers → SML → sporks → ChainLock → scan over real
/// peers ([`LiveNet`]). One instance per `Core` process; the runtime
/// (tokio + audit pool) is owned by the `LiveNet` and built in
/// [`LiveNet::new`].
pub struct LiveSide {
    net: LiveNet,
    /// The last `WatchSet` handed to [`LiveSide::scan`] — the live
    /// extension side (P3-B4-8) needs to know what is already watched.
    last_watch: Mutex<WatchSet>,
}

impl LiveSide {
    #[must_use]
    pub fn new(net: LiveNet) -> Self {
        Self {
            net,
            last_watch: Mutex::new(WatchSet::default()),
        }
    }

    /// The `WatchSet` most recently scanned (B4-8 hook; empty before the
    /// first scan).
    #[must_use]
    pub fn last_watch(&self) -> WatchSet {
        let g = self.last_watch.lock().unwrap_or_else(|p| p.into_inner());
        g.clone()
    }
}

fn phase(phase: &'static str, e: impl std::fmt::Display) -> SpvError {
    SpvError::Phase {
        phase,
        message: e.to_string(),
    }
}

impl SpvSide for LiveSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let t = self.net.headers().map_err(|e| phase("headers", e))?;
        Ok(HeaderPhase {
            tip: t.height,
            hash: t.hash,
            pow_verified_through: t.pow_verified_through,
            forked_at: t.forked_at,
            peers: t.peers,
            agreed: t.agreed,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.net.sml(tip).map_err(|e| phase("sml", e))
    }

    fn sporks(&self) -> Result<(), SpvError> {
        self.net.sporks().map_err(|e| phase("sporks", e))
    }

    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        let l = self.net.chainlock(tip).map_err(|e| phase("chainlock", e))?;
        Ok(ClPhase {
            chainlocked_height: l.height,
            live: l.live,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        // P4-A6-2: one-shot convenience over `scan_batch` — drive the
        // streaming scan to completion in a single call.
        let mut batch = self.scan_batch(watch, start)?;
        let mut events = Vec::new();
        let mut withheld = Vec::new();
        let mut scanned = batch.scanned;
        events.extend(batch.events);
        withheld.extend(batch.withheld);
        while !batch.done {
            batch = self.scan_batch(watch, batch.scanned + 1)?;
            scanned = batch.scanned;
            events.extend(batch.events);
            withheld.extend(batch.withheld);
        }
        Ok(ScanPhase {
            scanned,
            events,
            withheld,
        })
    }

    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        // Remember the last watch set (B4-8 needs it).
        {
            let mut g = self.last_watch.lock().unwrap_or_else(|p| p.into_inner());
            *g = watch.clone();
        }
        let sc = self
            .net
            .scan_batch(watch, start)
            .map_err(|e| phase("scan", e))?;
        // Progress ticks are scanner bookkeeping, not wallet facts.
        let events = sc
            .events
            .into_iter()
            .filter_map(|ev| match ev {
                ScanEvent::Tx {
                    tx,
                    height,
                    block_hash,
                } => Some(SpvEvent::ScanTx {
                    tx,
                    height,
                    block_hash,
                }),
                ScanEvent::Warning { message } => Some(SpvEvent::ScanWarning { message }),
                ScanEvent::Done => Some(SpvEvent::ScanDone),
                ScanEvent::Progress { .. } => None,
            })
            .collect();
        Ok(ScanBatch {
            scanned: sc.scanned,
            events,
            // P3-H7 (F20): the withheld payments ride through — the
            // runtime caps the persisted resume point below the lowest.
            withheld: sc.withheld,
            done: sc.done,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        // The one-shot (P3-B4-8): the watch is the one scan kept — this
        // phase runs after scan on the same wallet, and `pump`/`extend_watch`
        // stay empty until a later live phase grows it.
        let watch = self.last_watch();
        let events = self.net.mempool(&watch).map_err(|e| phase("mempool", e))?;
        // rl-spv's `Seen.peers` is the peer-index set; rl-core counts
        // distinct deliverers (2+ ⇒ Pending).
        let events = events
            .into_iter()
            .map(|ev| match ev {
                rl_spv::mempool::MempoolEvent::Seen { tx, peers } => SpvEvent::Seen {
                    tx,
                    peers: peers.len() as u32,
                },
                rl_spv::mempool::MempoolEvent::Locked { txid } => SpvEvent::Locked { txid },
                // The proven block's height/hash (P3-H1) — booked as-is,
                // never re-derived from the tip.
                rl_spv::mempool::MempoolEvent::Gone {
                    txid,
                    height,
                    block_hash,
                } => SpvEvent::Gone {
                    txid,
                    height,
                    block_hash,
                },
            })
            .collect();
        Ok(MempoolPhase { events })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        // The live side has no background feed yet (P3-B4-7+).
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        // Nothing to push until the scan side exists (P3-B4-7+).
        Ok(())
    }
}

/// Wire the production SPV side into the running core (P3-B4-6): read the
/// chain directory (`<data_dir>/<chain>`, exactly as `Core::start`
/// computes it) and the network from the runtime, build a [`LiveNet`]
/// over `endpoints` (an empty list means the embedded mainnet seeds),
/// and hand it to [`crate::spv::set_spv_side`].
///
/// Call after `Core::start`, next to `set_broadcaster`. A `LiveNet`
/// without usable endpoints (regtest without `--connect`) is an error —
/// the caller may log and continue sideless; sync commands then fail
/// with "no spv side wired".
///
/// P4-B1-F5 decision 3: the same endpoints also feed the hidden-tx
/// confirmation pass — the full-block fetcher is wired next to the side
/// ([`crate::spv::set_hidden_fetcher`]), so `ensure_spv` attaches it to
/// every runtime.
pub fn wire_live_side(endpoints: Vec<(String, u16)>) -> Result<(), CoreError> {
    let (chain, chain_dir) = crate::core::with_runtime(|rt| {
        let chain_dir = rt.cfg.data_dir.join(rt.cfg.network.name());
        Ok((rt.cfg.network, chain_dir))
    })?;
    let net = LiveNet::new(chain, &chain_dir, endpoints.clone())
        .map_err(|e| CoreError::Other(format!("live side: {e}")))?;
    crate::spv::set_spv_side(Arc::new(LiveSide::new(net)))?;
    let eps: Vec<Endpoint> = endpoints
        .into_iter()
        .map(|(host, port)| Endpoint { host, port })
        .collect();
    let magic = rl_primitives::network::Params::for_chain(chain).magic;
    crate::spv::set_hidden_fetcher(Arc::new(TcpHiddenFetcher::new(magic, eps)));
    Ok(())
}

/// P4-B1-F5 decision 3: the production [`HiddenBlockFetcher`]: one fresh
/// connection + handshake per height (F4's [`TcpSegmentFetcher`], which
/// costs one reconnect when a peer dies mid-block instead of wedging a
/// session), trying the wired endpoints in order.
///
/// A height no endpoint can serve fails with the last endpoint's error —
/// the catch-up pass leaves that height unfetched and retries it on the
/// next pass (a silent peer never aborts sync, decision 3).
pub struct TcpHiddenFetcher {
    inner: TcpSegmentFetcher,
    endpoints: Vec<Endpoint>,
}

impl TcpHiddenFetcher {
    /// Build the fetcher for the chain's message magic over `endpoints`.
    #[must_use]
    pub fn new(magic: [u8; 4], endpoints: Vec<Endpoint>) -> Self {
        Self {
            inner: TcpSegmentFetcher::new(magic),
            endpoints,
        }
    }
}

impl HiddenBlockFetcher for TcpHiddenFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        Box::pin(async move {
            let mut last = None;
            for ep in &self.endpoints {
                match self.inner.fetch_full_block(ep, hash).await {
                    Ok(block) => return Ok(block),
                    Err(e) => {
                        last = Some(HiddenFetchError {
                            endpoint: format!("{}:{}", ep.host, ep.port),
                            reason: e.to_string(),
                        });
                    }
                }
            }
            Err(last.unwrap_or_else(|| HiddenFetchError {
                endpoint: "<no endpoints>".to_string(),
                reason: "no endpoints wired".to_string(),
            }))
        })
    }
}
