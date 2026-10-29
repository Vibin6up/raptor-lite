//! PoW verification policy engine (PLAN §5.5, ADR-0002 — card P2-A4).
//!
//! The PLAN §5.5 policy table as a real engine over the GhostRider
//! hasher:
//!
//! | Header | Verification |
//! |---|---|
//! | Pre-checkpoint | Linkage (P2-A2) + the DGW nBits check only, at the gate. Full PoW happens **once**, at gen-checkpoints build time (P2-A5-2) — not per header during sync. |
//! | Last `TIP_WINDOW` headers and every new header | **Always** full GhostRider PoW **synchronously**, before the header counts toward "synced". |
//! | Other post-checkpoint headers | **All** verified in the background (audit mode, [`pool::AuditPool`]), newest first. No sampling — ADR-0002's `SAMPLE = 1/32` stays dormant until its re-measure clause triggers. |
//!
//! The nBits (bad-diffbits) check runs on **every** header — pre- and
//! post-checkpoint, before any GhostRider gate — via P2-A3's
//! [`difficulty::next_work_required`] engine (Core's bad-diffbits rule:
//! `header.nBits == next_work_required(previous window)`).
//!
//! The hasher sits behind the [`PowHasher`] seam: production wraps
//! `rl_ghostrider::pow_hash` (ADR-0002 measured basis: 29.7 H/s
//! 1-thread); unit tests inject a fake shim (the real ~30 ms/hash path
//! is too slow for unit tests — the smoke test in `tests/pow_policy.rs`
//! runs the real `pow_hash` on three real headers to prove the seam is
//! honest).
//!
//! A failed verification bans the peer that served the header (via the
//! [`PeerBanHook`] trait — P2-A1 supplies the production implementation,
//! so this crate does not depend on it), the branch is dropped, and the
//! sync driver (P2-A5) resyncs from another peer.

use std::sync::Arc;
use std::time::Duration;

use rl_primitives::block::{BlockHeader, target_from_bits};
use rl_primitives::encoding::{Encodable, Encoder};
use ruint::Uint;

use crate::params::NetworkParams;
use crate::pow::difficulty::next_work_required;
use crate::pow::pool::{AuditItem, AuditPool, ItemResult};
use crate::pow::{CompactTarget, HeaderMeta};

type U256 = Uint<256, 4>;

/// Proof-of-work hash oracle seam (P2-A4).
///
/// Production wraps `rl_ghostrider::pow_hash`; tests inject a fake — the
/// policy wiring is what the unit tests prove, and the seam itself is
/// proven honest by the smoke test in `tests/pow_policy.rs` (real
/// `pow_hash` vs the Core-computed vectors).
pub trait PowHasher: Send + Sync {
    /// GhostRider PoW hash of the serialized 80-byte header, in
    /// **stored (little-endian, wire) order** — the bytes Core compares
    /// against `target(nBits)` (byte order per ADR-0002).
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32];
}

/// Peer ban-hook seam: a failed verification bans the serving peer.
/// P2-A1 supplies the production implementation (rl-p2p); A4 depends
/// only on this trait, defined here in `rl-spv`.
pub trait PeerBanHook: Send + Sync {
    /// Ban `peer` (an identifier, e.g. `ip:port`) for serving a header
    /// that failed GhostRider PoW at `height`.
    fn ban(&self, peer: &str, height: u64);
}

/// Core's `CheckProofOfWork` comparison (src/primitives/transaction.h
/// @ 458a069): the stored-order (LE) hash must be `<= target(nBits)`.
/// Degenerate nBits expand to a zero target and fail closed.
pub fn pow_within_target(hash: &[u8; 32], bits: u32) -> bool {
    U256::from_le_bytes(*hash) <= U256::from_be_bytes(target_from_bits(bits))
}

/// A header rejected at the synchronous gate, or a background failure
/// surfaced by [`PowPolicy::collect`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// bad-diffbits: `header.bits != next_work_required(parent window)`
    /// (A3's engine computes the expectation).
    #[error("height {height}: nBits 0x{actual:08x} != expected {expected} (bad-diffbits)")]
    BadNBits {
        /// Header height.
        height: u64,
        /// The header's actual nBits.
        actual: u32,
        /// The nBits A3's difficulty engine expects.
        expected: CompactTarget,
    },
    /// GhostRider PoW failed: `hash > target(nBits)`.
    #[error("height {height}: GhostRider PoW failed (bad proof-of-work)")]
    BadPoW {
        /// Header height.
        height: u64,
    },
    /// Serializing the header to its 80-byte PoW preimage failed.
    #[error("header serialization failed: {0}")]
    Serialize(String),
}

/// §5.5 classification of one header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderClass {
    /// Below the newest embedded checkpoint: the gate enforces linkage +
    /// the nBits (DGW) check only. Full PoW happens once, at
    /// gen-checkpoints build time (P2-A5-2). In paranoid mode this class
    /// becomes [`HeaderClass::Audit`] (the background pass covers it too).
    PreCheckpoint,
    /// Inside the tip window (last `TIP_WINDOW` headers) or a new header:
    /// full GhostRider PoW **synchronously**, before the header counts
    /// toward "synced".
    TipWindow,
    /// Post-checkpoint and outside the tip window: full GhostRider PoW in
    /// the **background** (audit mode, newest first) via
    /// [`pool::AuditPool`].
    Audit,
}

/// Gate inputs for one header.
#[derive(Debug, Clone, Copy)]
pub struct SyncContext<'a> {
    /// Policy parameters for this network (PLAN §5.13 —
    /// [`crate::params`]).
    pub params: &'a NetworkParams,
    /// Parent-chain window for the bad-diffbits check: up to 61
    /// preceding headers, oldest first, the direct parent last (the
    /// [`next_work_required`] contract). Empty at genesis.
    pub prior: &'a [HeaderMeta],
    /// Current best (tip) height — the reference for the tip-window
    /// test.
    pub tip_height: u64,
}

impl SyncContext<'_> {
    /// Height of the header being verified: parent height + 1 (P2-A2's
    /// linkage invariant), or 0 (genesis) with no parent.
    pub fn header_height(&self) -> u64 {
        self.prior.last().map_or(0, |m| m.height + 1)
    }
}

/// The §5.5 policy engine.
#[derive(Debug, Clone, Copy)]
pub struct PolicyEngine {
    /// Paranoid mode (off by default): audit mode verifies everything,
    /// including pre-checkpoint headers, in the background.
    paranoid: bool,
}

impl PolicyEngine {
    /// Build the engine; `paranoid` enables background pre-checkpoint
    /// coverage.
    pub const fn new(paranoid: bool) -> Self {
        Self { paranoid }
    }

    /// Whether paranoid mode is on.
    pub fn is_paranoid(&self) -> bool {
        self.paranoid
    }

    /// Classify a header (PLAN §5.5 rows 1–3 + the paranoid row).
    pub fn classify(&self, ctx: &SyncContext) -> HeaderClass {
        let height = ctx.header_height();
        if height < ctx.params.newest_checkpoint_height {
            return if self.paranoid {
                HeaderClass::Audit
            } else {
                HeaderClass::PreCheckpoint
            };
        }
        // "Last TIP_WINDOW headers": heights (tip − TIP_WINDOW + 1)..=tip.
        if height > ctx.tip_height.saturating_sub(ctx.params.tip_window) {
            HeaderClass::TipWindow
        } else {
            HeaderClass::Audit
        }
    }

    /// Synchronous gate — runs for **every** received header, before it
    /// counts toward "synced" (and before it enters the store):
    ///
    /// 1. **bad-diffbits** (every header, pre- and post-checkpoint,
    ///    before any GhostRider gate): `header.bits ==
    ///    next_work_required(parent window)` via P2-A3's engine.
    /// 2. **full GhostRider PoW** only when the header classifies as
    ///    [`HeaderClass::TipWindow`] (row 2).
    ///
    /// Returns the classification so the caller can enqueue
    /// [`HeaderClass::Audit`] headers onto [`pool::AuditPool`].
    pub fn verify_sync(
        &self,
        hasher: &dyn PowHasher,
        header: &BlockHeader,
        ctx: &SyncContext,
    ) -> Result<HeaderClass, PolicyError> {
        let height = ctx.header_height();

        // (1) nBits check — every header, before any GhostRider gate.
        let expected = next_work_required(ctx.prior, &ctx.params.pow);
        if header.bits != expected.0 {
            return Err(PolicyError::BadNBits {
                height,
                actual: header.bits,
                expected,
            });
        }

        // (2) GhostRider gate — the synchronous path is the tip window.
        let class = self.classify(ctx);
        if class == HeaderClass::TipWindow {
            let preimage = header_bytes(header)?;
            let h = hasher.pow_hash(&preimage);
            if !pow_within_target(&h, header.bits) {
                return Err(PolicyError::BadPoW { height });
            }
        }
        Ok(class)
    }

    /// Background verification of one header (row 3 / paranoid row) —
    /// what [`pool::AuditPool`] runs per item: the full GhostRider PoW.
    pub fn verify_background(
        &self,
        hasher: &dyn PowHasher,
        header: &[u8; 80],
        bits: u32,
        height: u64,
    ) -> Result<(), PolicyError> {
        let h = hasher.pow_hash(header);
        if pow_within_target(&h, bits) {
            Ok(())
        } else {
            Err(PolicyError::BadPoW { height })
        }
    }
}

/// Serialize a header to its 80-byte wire form (the PoW preimage).
pub fn header_bytes(header: &BlockHeader) -> Result<[u8; 80], PolicyError> {
    let mut enc = Encoder::new();
    header
        .encode(&mut enc)
        .map_err(|e| PolicyError::Serialize(e.to_string()))?;
    let bytes = enc.finish();
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| PolicyError::Serialize(format!("expected 80 header bytes, got {len}")))
}

/// One header that failed background verification (the ban hook has
/// already fired for it).
#[derive(Debug, Clone)]
pub struct AuditFailure {
    /// The height that failed PoW.
    pub height: u64,
    /// The peer that served it (already banned).
    pub peer: String,
}

/// A drained batch outcome; empty `failures` means the batch is fully
/// clean.
#[derive(Debug, Clone)]
pub struct AuditOutcome {
    /// Batch id (as passed to [`PowPolicy::audit`]).
    pub id: u64,
    /// Failed headers (bans already fired). Non-empty ⇒ drop the branch
    /// and resync from another peer (the driver's job — P2-A5).
    pub failures: Vec<AuditFailure>,
}

/// The full §5.5 policy: the synchronous gate + the background audit
/// pool + the ban hook. The sync driver (P2-A5) consumes this object.
#[derive(Clone)]
pub struct PowPolicy {
    engine: PolicyEngine,
    pool: Arc<AuditPool>,
    ban: Arc<dyn PeerBanHook>,
}

impl PowPolicy {
    /// Assemble the policy from its three seams.
    pub fn new(engine: PolicyEngine, pool: AuditPool, ban: Arc<dyn PeerBanHook>) -> Self {
        Self {
            engine,
            pool: Arc::new(pool),
            ban,
        }
    }

    /// Synchronous gate for an arriving header (rows 1–2). An error means
    /// reject: before "synced", before the store.
    pub fn verify_sync(
        &self,
        header: &BlockHeader,
        ctx: &SyncContext,
    ) -> Result<HeaderClass, PolicyError> {
        self.engine.verify_sync(self.pool.hasher(), header, ctx)
    }

    /// Enqueue a batch of headers for background verification (row 3 /
    /// paranoid); verified newest-first.
    pub fn audit(&self, id: u64, items: Vec<AuditItem>) -> bool {
        self.pool.audit(id, items)
    }

    /// Fork drop / reorg: cancel pending audits for the orphaned height
    /// range (orphaned branches are abandoned — their results are never
    /// accepted).
    pub fn drop_range(&self, lo: u64, hi: u64) -> usize {
        self.pool.drop_range(lo, hi)
    }

    /// Wait for pending audits to settle; `None` waits indefinitely.
    /// Returns `false` if `timeout` elapsed first.
    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        self.pool.wait_idle_timeout(timeout)
    }

    /// Drain every settled batch. For each header that failed PoW the
    /// ban hook fires exactly once (outcomes are drained, not polled).
    /// Non-empty `failures` means: drop the branch, resync from another
    /// peer (P2-A5).
    pub fn collect(&self) -> Vec<AuditOutcome> {
        let mut outcomes = Vec::new();
        for batch in self.pool.drain_completed() {
            let failures: Vec<AuditFailure> = batch
                .items
                .into_iter()
                .filter(|it| it.result == ItemResult::BadPoW)
                .map(|it| {
                    self.ban.ban(&it.item.peer, it.item.height);
                    AuditFailure {
                        height: it.item.height,
                        peer: it.item.peer,
                    }
                })
                .collect();
            if !failures.is_empty() {
                outcomes.push(AuditOutcome {
                    id: batch.id,
                    failures,
                });
            }
        }
        outcomes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pow::PowParams;

    struct ZeroHasher;
    impl PowHasher for ZeroHasher {
        fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
            [0u8; 32]
        }
    }

    fn max_hasher() -> impl PowHasher {
        struct MaxHasher;
        impl PowHasher for MaxHasher {
            fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
                [0xffu8; 32]
            }
        }
        MaxHasher
    }

    #[test]
    fn pow_boundary_is_inclusive_and_stored_order() {
        // target(0x2000ffff) = 0x00ffff * 2^232 (BE bytes).
        let be = target_from_bits(0x2000_ffff);
        assert_eq!(&be[..3], [0x00, 0xff, 0xff]);
        let mut le = [0u8; 32];
        le.copy_from_slice(&be);
        le.reverse(); // stored (LE) order

        // hash == target: passes (`<=`, Core's comparison).
        assert!(pow_within_target(&le, 0x2000_ffff));
        // hash == target + 1: fails.
        let mut bumped = le;
        for b in bumped.iter_mut() {
            if *b == 0xff {
                *b = 0;
            } else {
                *b += 1;
                break;
            }
        }
        assert!(!pow_within_target(&bumped, 0x2000_ffff));
        // Zero hash passes; the max hash fails; a degenerate nBits
        // (zero target) fails closed even for the zero hash… except the
        // zero hash itself, which is `0 <= 0`.
        assert!(pow_within_target(&[0u8; 32], 0x0000_0000));
        assert!(!pow_within_target(&[0xff; 32], 0x0000_0000));
        assert!(!pow_within_target(&[0xff; 32], 0x2000_ffff));
    }

    #[test]
    fn sync_gate_runs_pow_only_for_tip_window() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        // Prior window of 61 headers carrying one constant nBits.
        let w: Vec<HeaderMeta> = (tip - 61..tip)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect();
        let expected_bits = next_work_required(&w, &PowParams::MAINNET).0;

        let hdr = BlockHeader {
            version: 2,
            prev_block: rl_primitives::hash::Hash256::from_stored([9u8; 32]),
            merkle_root: rl_primitives::hash::Hash256::from_stored([10u8; 32]),
            time: (tip * 120) as u32,
            bits: expected_bits,
            nonce: 1,
        };
        let ctx = SyncContext {
            params: &params,
            prior: &w,
            tip_height: tip,
        };

        // Tip-window header: the gate runs the full PoW (zero hash passes).
        let engine = PolicyEngine::new(false);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::TipWindow
        );
        // Same header with a failing hash: rejected before "synced".
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr, &ctx).unwrap_err(),
            PolicyError::BadPoW { height: h } if h == tip
        ));

        // A pre-checkpoint header: nBits enforced, no GhostRider call at
        // all (even a max-hashing oracle is never invoked).
        let h_pre = 1_000u64;
        let w_pre: Vec<HeaderMeta> = (h_pre - 61..h_pre)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect();
        let bits_pre = next_work_required(&w_pre, &PowParams::MAINNET).0;
        let hdr_pre = BlockHeader {
            version: 2,
            prev_block: rl_primitives::hash::Hash256::from_stored([11u8; 32]),
            merkle_root: rl_primitives::hash::Hash256::from_stored([12u8; 32]),
            time: (h_pre * 120) as u32,
            bits: bits_pre,
            nonce: 1,
        };
        let ctx_pre = SyncContext {
            params: &params,
            prior: &w_pre,
            tip_height: tip,
        };
        assert_eq!(
            engine
                .verify_sync(&max_hasher(), &hdr_pre, &ctx_pre)
                .unwrap(),
            HeaderClass::PreCheckpoint
        );

        // Bad nBits is rejected on a pre-checkpoint header too — before
        // any GhostRider gate.
        let mut hdr_bad = hdr_pre;
        hdr_bad.bits = bits_pre ^ 1;
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr_bad, &ctx_pre).unwrap_err(),
            PolicyError::BadNBits { height: h, .. } if h == h_pre
        ));
    }

    fn ctx_for<'a>(
        params: &'a NetworkParams,
        prior: &'a [HeaderMeta],
        tip: u64,
    ) -> SyncContext<'a> {
        SyncContext {
            params,
            prior,
            tip_height: tip,
        }
    }

    #[test]
    fn tip_window_edges() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let engine = PolicyEngine::new(false);
        // Window start: tip − 720 + 1 = 1_399_281 is in-window;
        // tip − 720 = 1_399_280 is not (→ Audit, post-checkpoint).
        let in_w = (1_399_281 - 61..1_399_281)
            .map(|h| HeaderMeta {
                height: h,
                time: h as u32,
                bits: 0x1d00_ffff,
            })
            .collect::<Vec<_>>();
        let out_w = (1_399_280 - 61..1_399_280)
            .map(|h| HeaderMeta {
                height: h,
                time: h as u32,
                bits: 0x1d00_ffff,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            engine.classify(&ctx_for(&params, &in_w, tip)),
            HeaderClass::TipWindow
        );
        assert_eq!(
            engine.classify(&ctx_for(&params, &out_w, tip)),
            HeaderClass::Audit
        );
    }
}
