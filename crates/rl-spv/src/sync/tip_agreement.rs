//! Tip agreement (PLAN §5.13).
//!
//! "Synced" requires ≥ [`MIN_TIP_PEERS`] handshaked peers on ≥ 2 distinct /16
//! networks whose announced tips sit within 2 blocks of our best chain
//! (the eligibility band, both directions — a peer more than 2 blocks behind
//! is stale, possibly on an abandoned fork, and never counts). Unanimity is
//! judged over the **eligible** tips only (P4F-10, Fable F018): a stale peer
//! no longer blocks the verdict, and eligible peers spread by ≤ 2 blocks
//! agree. A peer leading the band by more than 2 blocks is dissent: it
//! announces a tip the eligible peers cannot confirm, so the run raises a
//! warning and fetches headers from 2 more peers (and follows most work if
//! the served headers are real — linkage, gate and audit cover that path).
//!
//! The download *target* comes from a quorum, not the maximum (P4F-10,
//! Fable F015): the highest height announced by ≥ 2 peers in distinct /16
//! groups — PLAN §5.13's own quorum — falling back to the median of the
//! announced heights (lower middle). A lone outlier above the target (a
//! peer announcing an inflated unauthenticated `starting_height`) is ignored
//! for the target, and its peer is demoted for the run (the driver moves it
//! to the back of the serve order; see [`TipDecision::demoted`]).

use std::collections::{BTreeMap, BTreeSet};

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
    /// The *agreed* height — `Some` only when `synced` (≥ `min_peers`
    /// eligible peers within 2 blocks of the local tip, on ≥ 2 distinct /16
    /// networks, with no peer leading the band by more than 2). This is the
    /// network tip fed to `SyncContext.tip_height` (operator note 2026-10-29);
    /// `None` means "no agreed height yet".
    pub consensus: Option<u64>,
    /// Download target (P4F-10): the highest *quorum* height — announced by
    /// ≥ 2 peers in distinct /16 groups; otherwise the median of all
    /// announced heights (lower middle); our own tip when nothing was
    /// announced. The driver downloads towards it even before an agreement
    /// exists — during initial sync every peer sits far above the checkpoint
    /// base, so this is what lets the run reach the tip while `synced` stays
    /// false. A lone outlier above the target never pulls it (Fable F015).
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
    /// Peers that announced a height **above** the target (P4F-10, Fable
    /// F015): any such height is necessarily non-quorum (else it *would* be
    /// the target), so these are lone outliers — or same-/16 cohorts of
    /// them. The driver demotes them for the run (moves them to the back of
    /// the serve order); they are unbanned — a peer that actually *serves*
    /// a longer branch is still followed through linkage/gate/audit.
    pub demoted: Vec<Endpoint>,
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
    /// distinct /16 networks (P4F-10: judged over the eligible tips only —
    /// a stale peer does not block, eligible tips spread by ≤ 2 blocks
    /// agree; a peer more than 2 ahead of the local tip is dissent). On
    /// dissent we warn, keep the quorum `target`, and request headers from
    /// 2 more peers (§5.13). While no tip is near ours (cold sync) there is
    /// nothing to cross-check yet — the download loop does the work and we
    /// re-decide once close to the tip.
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

        // P4F-10 (Fable F015): the target comes from a quorum, not the
        // maximum. Group the announcements by height; a height is
        // quorum-backed when ≥ 2 peers in *distinct* /16 groups announce
        // it (PLAN §5.13's own quorum). The target is the highest quorum
        // height; with none, the median of the distinct announced heights
        // (lower middle), so a lone inflated outlier cannot pull it; with
        // no tips at all, our own tip.
        let mut by_height: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for t in tips {
            by_height
                .entry(t.height)
                .or_default()
                .insert(sixteen_key(&t.endpoint.host));
        }
        let quorum_target = by_height
            .iter()
            .rfind(|(_, g)| g.len() >= 2)
            .map(|(h, _)| *h);
        let heights: Vec<u64> = by_height.keys().copied().collect(); // sorted asc
        // P4F-I (P4F-20): `(len - 1)` underflows on an empty tip list
        // (panic in debug/test builds, a wrapped index in release) — the
        // median of no heights is none, so the target stays the
        // caller's own tip.
        let median = heights
            .len()
            .checked_sub(1)
            .and_then(|i| heights.get(i / 2))
            .copied();
        let target = quorum_target.or(median).unwrap_or(local_tip);

        // P4F-10 (Fable F018): unanimity over the eligible (±2 band) tips
        // only. A stale peer (more than 2 behind) is excluded; eligible
        // peers spread by at most 2 blocks agree (block propagation inside
        // the band). A peer *ahead* of the band by more than 2 is dissent —
        // it announces a tip the eligible peers cannot confirm.
        let eligible_spread = if eligible.is_empty() {
            0 // no eligible tips — `synced` fails below
        } else {
            let (lo, hi) = eligible.iter().fold((u64::MAX, 0u64), |(lo, hi), t| {
                (lo.min(t.height), hi.max(t.height))
            });
            hi.saturating_sub(lo)
        };
        let spread_ok = eligible_spread <= 2;
        let leading_dissent = tips.iter().any(|t| t.height > high);

        let synced = spread_ok
            && !leading_dissent
            && !eligible.is_empty()
            && eligible.len() >= self.min_peers
            && groups.len() >= 2;
        let consensus = if synced { Some(target) } else { None };

        // P4F-10 (Fable F015): every peer announcing above the target is a
        // lone outlier (or same-/16 cohort) — demoted for the run.
        let demoted: Vec<Endpoint> = tips
            .iter()
            .filter(|t| t.height > target)
            .map(|t| t.endpoint.clone())
            .collect();

        // Disagreement handling (§5.13): eligible tips exist and dissent —
        // they disagree among themselves by more than the band tolerance,
        // or a peer leads the band by more than 2 → warn, keep the quorum
        // target, fetch from 2 more peers. While no tip is near ours (cold
        // sync) there is nothing to cross-check yet — the download loop
        // does the work and we re-decide once close to the tip.
        let near_tip = !eligible.is_empty();
        let mut warnings = Vec::new();
        let extra_fetch_peers = if near_tip && (!spread_ok || leading_dissent) {
            let heights: BTreeSet<u64> = tips.iter().map(|t| t.height).collect();
            let why = if leading_dissent {
                format!("a peer leads the band by more than 2 (tip spread {eligible_spread})")
            } else {
                format!("eligible tips spread by {eligible_spread} > 2")
            };
            warnings.push(format!(
                "tip disagreement: peers report heights {heights:?}; {why}; \
                 following the quorum target ({target}), fetching from 2 more peers"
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
            demoted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TipAgreement;

    #[test]
    fn empty_tip_list_keeps_the_local_tip() {
        // P4F-I (P4F-20): with no tips announced the old `(len - 1) / 2`
        // underflowed here; the median of zero heights is none — the
        // target stays the caller's own tip and no consensus forms.
        let d = TipAgreement::default().decide(&[], 100);
        assert_eq!(d.target, 100, "no tips: target stays the local tip");
        assert_eq!(d.consensus, None, "no tips: no consensus");
        assert!(!d.synced, "no tips: nothing is synced");
    }
}
