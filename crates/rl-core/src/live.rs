//! The production [`SpvSide`] (P3-B4-6, PLAN §5.2/§4.3): a thin adapter
//! over [`rl_spv::live::LiveNet`]. rl-core may depend on rl-spv (PLAN
//! §4.3 layering, xtask deps-check) but not on rl-p2p, so all network
//! code lives in rl-spv and this file only forwards the four chain
//! phases.
//!
//! Scan/mempool are not wired yet (P3-B4-7+): they answer
//! [`SpvError::Phase`] "not wired yet", `pump` returns empty, and
//! `extend_watch` is a no-op until the scan side lands.

use std::sync::Arc;

use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;

use crate::api::CoreError;
use crate::spv::{ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide};

/// The live SPV side: headers → SML → sporks → ChainLock over real peers
/// ([`LiveNet`]). One instance per `Core` process; the runtime (tokio +
/// audit pool) is owned by the `LiveNet` and built in [`LiveNet::new`].
pub struct LiveSide {
    net: LiveNet,
}

impl LiveSide {
    #[must_use]
    pub fn new(net: LiveNet) -> Self {
        Self { net }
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

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Err(SpvError::Phase {
            phase: "scan",
            message: "not wired yet".into(),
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
