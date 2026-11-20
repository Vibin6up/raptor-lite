//! Fuzz target: `cid` — CID parsing (`Cid::parse`, finding 017 item 3)
//! on ARBITRARY bytes: a CID is whatever a server's asset metadata says.
//!
//! Invariant: parse is total — a typed `CidError` or a parsed CID, never
//! a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_services::Cid;

fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = Cid::parse(&s);
});
