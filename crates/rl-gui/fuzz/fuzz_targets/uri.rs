//! Fuzz target: `uri` — the GUI payment-URI parser (`vm::send::uri::parse`,
//! finding 017 item 3) on ARBITRARY bytes: a URI is clipboard text or a
//! link the user opens — bytes, not a validated string.
//!
//! P6-V30: the link's structure is read by `PaymentUri::parse_link`, which
//! `rl-primitives`' `uri` target fuzzes; this one adds the form's rules on
//! top (address for the network, amount above zero, trimming).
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
