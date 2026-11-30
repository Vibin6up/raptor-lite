#![deny(unsafe_code)]
// Slint 1.18.1's generated module (pulled in below from `ui/app.slint`) emits `unwrap()`/
// `expect()` in its glue, and the generated file's own `#![allow]` covers only the
// clippy::all/pedantic/nursery groups — not the workspace's denied restriction lints
// (clippy::unwrap_used / clippy::expect_used, PLAN §9.6). So the `#[allow]` for exactly
// those two lints sits on the `generated` module that wraps the include: `include_modules!`
// is a single `include!` of one generated file (slint 1.18.1, lib.rs:369), so the allow
// lands on that module and nowhere else. Hand-written code in this crate stays under the
// workspace deny and must not use unwrap/expect; xtask's token scan keeps policing the
// word as well.
//! raptor-lite GUI: Slint views + Rust view-models (PLAN §4.2, §7).
//!
//! `deny`, not `forbid`: Slint's generated code opts out for its own glue, which `forbid`
//! refuses (E0453). Hand-written code here still may not use it: xtask's token scan
//! bans the word in every rl-gui file, build.rs may only call `slint_build`, and `include!()`
//! is not allowed (PLAN §9.6, S0b, the owner, 11-09).
//!
//! `slint::include_modules!()` inside the `generated` module pulls in the module generated
//! from `ui/app.slint`; `pub use generated::*` re-exposes the `App` window component and
//! the `Theme` global (`rl_gui::App`, `rl_gui::Theme`). The `main.rs` binary keeps its S0b
//! `forbid` attribute — it writes none itself (P5-B0-1).

#[allow(clippy::unwrap_used, clippy::expect_used)]
mod generated {
    slint::include_modules!();
}
pub use generated::*;

/// One bootstrap for the binary and the tests (Fable 030): driver, handle,
/// app, view models, event pump, 200 ms tick and close handler behind one
/// function (`bootstrap` → [`bootstrap::RunningApp`]).
pub mod bootstrap;
/// Clipboard abstraction (pattern 25): screens copy through this trait, tests use a fake.
pub mod clipboard;
/// `gui.toml` (PLAN §4.6): loaded in `main` before the driver starts.
pub mod config;
/// Every `Core` call on the runtime, panics caught, results via
/// `invoke_from_event_loop` (PLAN §7.4).
pub mod core_handle;
/// Event coalescing (≤ 10 flushes/s; Warning and TxChanged never collapsed).
pub mod events;
/// P6-L0: languages — the Rust side of the translation mechanism (`tr` /
/// `tr_args`, the `.po` parser, the live language switch).
pub mod i18n;
/// PNG decoding into Slint pixel buffers (pattern 18), run off the UI thread.
pub mod pixels;
/// QR encoding into Slint pixel buffers (P5-B0-5, decision 2), run off the UI thread.
pub mod qr;
/// View models (PLAN §7 rule 1): router, toasts, lock, one stub per screen.
pub mod vm;
/// The window chrome (P6-M16): Windows' own title bar, its move/resize seam and close path.
pub mod window;
