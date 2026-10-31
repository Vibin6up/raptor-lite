//! Mempool watcher, `isdlock` verification and InstantSend live mode
//! (P3-A5-1..A5-2; PLAN §5.9).
//!
//! P3-A5-1 provides the `isdlock` verification core ([`islock`]); the
//! mempool watcher itself lands in P3-A5-2 on top of it.

pub mod islock;
pub use islock::{
    IsdLockCheck, IsdLockChecker, IsdLockError, IsdLockPreVerifyError, preverify_isdlock,
};
