//! Sync driver, tip agreement and progress (P2-A5-1).
//!
//! PLAN §5.13 (tip agreement), §5.5 (background audits via A4), §4.6
//! (segmented downloads).
//!
//! [`SyncDriver`] composes:
//! * A1 — `PeerManager` (scoring, bans, address book:
//!   [`crate::peers::SqliteAddressStore`]) and the transport/handshake layer;
//! * A3 — `HeaderChain` (best-chain tracking);
//! * A4 — `PowPolicy` (nBits gate + GhostRider PoW, with sync-vs-background
//!   classification per ADR-0002);
//! * A2 — `Store`/`HeadersDat` (header persistence) and the `peers` table.
//!
//! **Tip-height semantics (operator note, 2026-10-29).** The
//! `SyncContext.tip_height` passed to A4 must be the best-known *network*
//! height: the agreed tip once tip agreement succeeds (§5.13), otherwise the
//! *lowest* height announced by handshaked peers. It must never be the local
//! store's `tip_height()` — during initial sync every arriving header sits
//! at local tip + 1, so every post-checkpoint header (typically tens of
//! thousands) would classify as TipWindow and be hashed synchronously
//! instead of only the last 720, breaking the background-audit design
//! (PLAN §5.5) and the sync budget (§2.3). Erring low only costs speed;
//! erring high would let the real last 720 headers skip the synchronous
//! check before "synced".

mod driver;
mod fetch;
mod progress;
mod tip_agreement;

pub use driver::{
    GhostRiderHasher, PendingBan, PendingBans, RunRequest, SegmentFetcher, SyncDriver, SyncError,
    SyncMode, SyncReport,
};
pub use fetch::TcpSegmentFetcher;
pub use progress::{SyncPhase, SyncProgress};
pub use tip_agreement::{MIN_TIP_PEERS, PeerTip, TipAgreement, TipDecision};
