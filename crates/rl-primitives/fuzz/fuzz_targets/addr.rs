//! Fuzz target: `addr` — arbitrary byte strings (interpreted lossily as
//! text) through [`Address::parse`] and [`wif_parse`] on both networks
//! (Fable 004, P6-FIN: the URI target never parses the address part, and a
//! property test cannot find the one 6-character string that used to panic).
//!
//! Invariant: both parsers are total over arbitrary input — typed error or
//! success, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::address::{wif_parse, Address};
use rl_primitives::network::Params;

fuzz_target!(|data: &[u8]| {
    // Arbitrary bytes mapped to (possibly lossy) text: non-UTF-8 soup
    // exercises the rejection paths too.
    let s = String::from_utf8_lossy(data);
    for params in [&Params::MAINNET, &Params::REGTEST] {
        let _ = Address::parse(&s, params);
        let _ = wif_parse(&s, params);
    }
});
