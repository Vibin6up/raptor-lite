//! P6-G30: stop-on-drop guard for the process-wide Core slot.
//!
//! The Core is a process-wide slot (`core is already started`): a test
//! that panics before its explicit `driver.stop(core)` leaves the slot
//! held, and every later Core-starting test in this binary fails on the
//! start. The guard holds the started pair and stops it in `Drop` — a
//! synchronous, bounded stop (bounded joins + `Core::shutdown`), the
//! same semantics as the two pre-existing guards (`CoreStop` in
//! `tests/restore_regtest.rs`, `StopOnDrop` in rl-gui's
//! `ui_scrollbars_settings.rs`) — so a panic stops the Core on the
//! unwind path.
//!
//! Each test keeps its explicit `guard.stop()` where it checks what stop
//! does (the bounded stop is timed there); the `Drop` then no-ops on an
//! already-empty guard.
//!
//! `take_parts`/`rearm` serve `LiveDriver::restart`: the held pair goes
//! into the restart call, and the outcome pair (new, kept, or restored)
//! comes back held BEFORE the next assertion, so the slot is never left
//! unguarded between the old stop and the new start.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure

use rl_core::api::Core;
use rl_core::driver::LiveDriver;

/// Holds a started `(Core, LiveDriver)` pair and stops it on EVERY exit
/// path, including panics.
pub struct CoreStop {
    core: Option<Core>,
    drv: Option<LiveDriver>,
}

impl CoreStop {
    /// Hold an already-started pair (from `LiveDriver::start` /
    /// `start_with_clock`).
    pub fn new(core: Core, drv: LiveDriver) -> Self {
        Self {
            core: Some(core),
            drv: Some(drv),
        }
    }

    /// The held Core (borrowed — the pair stays guarded).
    pub fn core(&self) -> &Core {
        self.core.as_ref().expect("core already stopped")
    }

    /// The held driver (borrowed — the pair stays guarded).
    pub fn drv(&self) -> &LiveDriver {
        self.drv.as_ref().expect("drv already stopped")
    }

    /// Explicit clean stop (bounded joins + WAL flush); the `Drop` then
    /// finds an empty guard and no-ops.
    pub fn stop(mut self) {
        if let (Some(core), Some(drv)) = (self.core.take(), self.drv.take()) {
            drv.stop(core);
        }
    }

    /// Hand the held pair to a `LiveDriver::restart` call: re-arm with
    /// [`CoreStop::rearm`] (or close with [`CoreStop::stop`]) BEFORE the
    /// next assertion — while the parts are out, a panic would leave the
    /// slot behind.
    pub fn take_parts(&mut self) -> (Core, LiveDriver) {
        (
            self.core.take().expect("core already stopped"),
            self.drv.take().expect("drv already stopped"),
        )
    }

    /// Take the restart's outcome pair back (new, kept, or restored) so
    /// it is guarded again before the next assertion.
    pub fn rearm(&mut self, core: Core, drv: LiveDriver) {
        assert!(
            self.core.is_none() && self.drv.is_none(),
            "the guard already holds a pair"
        );
        self.core = Some(core);
        self.drv = Some(drv);
    }
}

impl Drop for CoreStop {
    fn drop(&mut self) {
        let (core, drv) = (self.core.take(), self.drv.take());
        let (Some(core), Some(drv)) = (core, drv) else {
            return; // stop() already ran
        };
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drv.stop(core);
        }))
        .is_ok();
        eprintln!(
            "driver it: CoreStop: stop-on-drop {} (panic path)",
            if ok { "ok" } else { "FAILED" }
        );
    }
}
