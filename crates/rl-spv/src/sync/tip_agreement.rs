//! Tip agreement (PLAN §5.13).
//!
//! "Synced" requires ≥ [`MIN_TIP_PEERS`] handshaked peers on ≥ 2 distinct /16
//! networks whose announced tips are on our best chain or within 2 blocks
//! ahead of it. On disagreement we follow most work (the maximum announced
//! height), raise a warning, and request headers from 2 more peers.

use std::collections::BTreeSet;

use rl_p2p::peer::manager::sixteen_key;
use rl_p2p::peer::transport::Endpoint;

/// Minimum agreeing peers required to declare "synced" (PLAN §5.13).
pub const MIN_TIP_PEERS: usize = 3;

/// A tip announced by a handshaked peer (its `version.starting_height`).
#[derive(Debug, Clone, PartialEq)]
pub struct PeerTip {
    /// The announcing peer.
    pub endpoint: Endpoint,
    /// Announced block height (0 = peer at genesis).
    pub height: u64,
}

/// Result of one tip-agreement pass.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TipDecision {
    /// The *agreed* height — `Some` only when `synced` (§5.13: every
    /// handshaked peer announces the same height, at least `min_peers` of
    /// them sit within 2 blocks of the local tip, on ≥ 2 distinct /16
    /// networks). This is the network tip fed to `SyncContext.tip_height`
    /// (operator note 2026-10-29); `None` means "no agreed height yet".
    pub consensus: Option<u64>,
    /// Download target ("follow most work", §5.13): the maximum of *all*
    /// announced tips; our own tip when nothing was announced. The driver
    /// downloads towards it even before an agreement exists — during
    /// initial sync every peer sits far above the checkpoint base, so this
    /// is what lets the run reach the tip while `synced` stays false.
    pub target: u64,
    /// True when the §5.13 "synced" criteria are met (see `consensus`).
    pub synced: bool,
    /// Human-readable warnings (disagreements, ...).
    pub warnings: Vec<String>,
    /// Additional fetches to request after a disagreement (2, per §5.13).
    pub extra_fetch_peers: usize,
    /// Tips within 2 blocks of the local tip (the §5.13 eligibility filter).
    pub eligible: Vec<PeerTip>,
    /// Distinct /16 networks among eligible peers.
    pub sixteen_groups: u64,
}

/// The §5.13 tip-agreement rule.
#[derive(Debug, Clone, Copy)]
pub struct TipAgreement {
    min_peers: usize,
}

impl Default for TipAgreement {
    fn default() -> Self {
        Self::new(MIN_TIP_PEERS)
    }
}

impl TipAgreement {
    /// Agreement requiring at least `min_peers` agreeing peers.
    pub fn new(min_peers: usize) -> Self {
        Self { min_peers }
    }

    /// Decide from tips announced by handshaked peers.
    ///
    /// Eligibility (§5.13): a tip counts when it is on our best chain or
    /// within 2 blocks of it. Heights arrive without hashes, so "on our
    /// best chain" is approximated by the same 2-block band in both
    /// directions — a peer more than 2 blocks behind is stale (possibly on
    /// an abandoned fork) and never counts toward "synced". `local_tip`
    /// is our last committed height (the checkpoint base on a cold start).
    ///
    /// `synced` additionally requires the agreeing peers to span ≥ 2
    /// distinct /16 networks. On disagreement (a tip within our band while
    /// the announced heights differ) we follow most work (`target`), raise
    /// a warning, and request headers from 2 more peers (§5.13).
    pub fn decide(&self, tips: &[PeerTip], local_tip: u64) -> TipDecision {
        let low = local_tip.saturating_sub(2);
        let high = local_tip.saturating_add(2);
        let eligible: Vec<PeerTip> = tips
            .iter()
            .filter(|t| t.height >= low && t.height <= high)
            .cloned()
            .collect();
        let groups: BTreeSet<u64> = eligible
            .iter()
            .map(|t| sixteen_key(&t.endpoint.host))
            .collect();
        let all_heights: BTreeSet<u64> = tips.iter().map(|t| t.height).collect();
        let unanimous = all_heights.len() <= 1;
        let target = all_heights.iter().max().copied().unwrap_or(local_tip);

        let synced = unanimous
            && !eligible.is_empty()
            && eligible.len() >= self.min_peers
            && groups.len() >= 2;
        let consensus = if synced { Some(target) } else { None };

        // Disagreement handling (§5.13): some peer sits within our 2-block
        // band while the announced heights differ → follow most work,
        // warn, fetch from 2 more peers. While no tip is near ours (cold
        // sync) there is nothing to cross-check yet — the download loop
        // does the work and we re-decide once close to the tip.
        let near_tip = !eligible.is_empty();
        let mut warnings = Vec::new();
        let extra_fetch_peers = if near_tip && !unanimous {
            warnings.push(format!(
                "tip disagreement: peers report heights {all_heights:?}; \
                 following most work ({target}), fetching from 2 more peers"
            ));
            2
        } else {
            0
        };

        TipDecision {
            consensus,
            target,
            synced,
            warnings,
            extra_fetch_peers,
            eligible,
            sixteen_groups: groups.len() as u64,
        }
    }
}
