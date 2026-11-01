//! Mempool watcher, `isdlock` verification and InstantSend live mode
//! (P3-A5-1..A5-2; PLAN §5.9).
//!
//! P3-A5-1 provides the `isdlock` verification core ([`islock`]);
//! P3-A5-2 delivers the mempool watcher ([`watch`]) on top of it: after a
//! `filterload`, `mempool` goes to each NODE_BLOOM peer, a tx seen from
//! one peer is `Unverified` until a second peer, a verified lock or a
//! block upgrades it, and [`watch::MempoolEvent`]s report
//! `Seen` / `Locked` ("Instant", only for a verified lock) / `Gone`
//! (mined into a verified merkleblock). With spork 2 inactive, InstantSend
//! is off and nothing waits.

pub mod islock;
pub mod watch;
pub use islock::{
    IsdLockCheck, IsdLockChecker, IsdLockError, IsdLockPreVerifyError, preverify_isdlock,
};
pub use watch::{LockVerifier, MempoolError, MempoolEvent, MempoolWatcher, TxConfirmState};
