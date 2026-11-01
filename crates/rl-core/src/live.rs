//! The production [`SpvSide`] (P3-B4-6, PLAN §5.2/§4.3): a thin adapter
//! over [`rl_spv::live::LiveNet`]. rl-core may depend on rl-spv (PLAN
//! §4.3 layering, xtask deps-check) but not on rl-p2p, so all network
//! code lives in rl-spv and this file only forwards the five chain
//! phases.
//!
//! Scan is wired (P3-B4-7): [`LiveSide::scan`] runs a real BIP37 scan and
//! maps scanner events onto [`SpvEvent`]s. Mempool is not wired yet
//! (P3-B4-8): it answers [`SpvError::Phase`] "not wired yet" and `pump`
//! returns empty until it lands.

use std::sync::{Arc, Mutex};

use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;
use rl_spv::scan::scanner::ScanEvent;

use crate::api::CoreError;
use crate::spv::{ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide};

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
        // Remember the last watch set (B4-8 needs it).
        {
            let mut g = self.last_watch.lock().unwrap_or_else(|p| p.into_inner());
            *g = watch.clone();
        }
        let sc = self.net.scan(watch, start).map_err(|e| phase("scan", e))?;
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
        Ok(ScanPhase {
            scanned: sc.scanned,
            events,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Err(SpvError::Phase {
            phase: "mempool",
            message: "not wired yet".into(),
        })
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
pub fn wire_live_side(endpoints: Vec<(String, u16)>) -> Result<(), CoreError> {
    let (chain, chain_dir) = crate::core::with_runtime(|rt| {
        let chain_dir = rt.cfg.data_dir.join(rt.cfg.network.name());
        Ok((rt.cfg.network, chain_dir))
    })?;
    let net = LiveNet::new(chain, &chain_dir, endpoints)
        .map_err(|e| CoreError::Other(format!("live side: {e}")))?;
    crate::spv::set_spv_side(Arc::new(LiveSide::new(net)))
}
