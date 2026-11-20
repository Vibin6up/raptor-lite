//! Fuzz target: `uri` — the GUI payment-URI parser (`vm::send::uri::parse`,
//! finding 017 item 3) on ARBITRARY bytes: a URI is clipboard text or a
//! link the user opens — bytes, not a validated string.
//!
//! (`rl-primitives` already fuzzes `PaymentUri::parse`; this one is the
//! parser users actually reach in the send flow.)
//!
//! Invariant: parse is total — a `String` error or parsed parts, never a
//! panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_gui::vm::send::uri;
use rl_primitives::network::Params;

fuzz_target!(|data: &[u8]| {
    // The URI is text; map arbitrary bytes to a (possibly lossy) string
    // so non-UTF-8 soup exercises the parser too.
    let s = String::from_utf8_lossy(data);
    let _ = uri::parse(&s, &Params::MAINNET);
});
