//! P6-G30: stop-on-drop guard for the process-wide Core slot, for this
//! binary's `CoreHandle` tests.
//!
//! The Core is a process-wide slot (`core is already started`): a test
//! that panics before its explicit `handle.stop()` leaves the slot held,
//! and every later Core-starting test in this binary fails on the start.
//! The guard holds a clone of the test's handle and stops the Core in
//! `Drop` (a synchronous, bounded stop — `CoreHandle::stop` drains the
//! command queue and joins the command/lane threads within their 5 s
//! bound, then `LiveDriver::stop`), so a panic stops the Core on the
//! unwind path. Same guard as `ui_scrollbars_settings.rs`'s `StopOnDrop`.
//!
//! Each test keeps its explicit `handle.stop()` at the end: the slots
//! are then already taken, and the guard clone's `stop` is a no-op.

use rl_gui::core_handle::CoreHandle;

/// Stops the process-wide Core slot even when an assertion fails, so a
/// red run of a Core test cannot cascade into "core is already started"
/// in the next Core test of this binary.
pub struct StopOnDrop(Option<CoreHandle>);

impl StopOnDrop {
    /// Hold a clone of the test's handle; the `Drop` stops the Core.
    pub fn new(handle: &CoreHandle) -> Self {
        Self(Some(handle.clone()))
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.stop();
        }
    }
}
