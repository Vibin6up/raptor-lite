//! Fuzz target: `dumpwallet` — random byte soup (and mutated real dump
//! files, via the fuzzer's corpus mutation) must yield **either a parse
//! result or a typed error — never a panic**.
//!
//! Both entry points are exercised per input: the structural parser
//! ([`parse_dumpwallet`]) and, when the structure is valid, the full
//! importer ([`import_dump`]) — WIF decode, `# addr=` verification, HD
//! cross-checks, key ingest — all of which must fail typed as well.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::network::Params;
use rl_wallet::import::{import_dump, parse_dumpwallet};

fuzz_target!(|data: &[u8]| {
    // 1) Structural parse: every byte soup lands in exactly one arm.
    match parse_dumpwallet(data) {
        Ok(_file) => {}
        Err(_typed) => {} // malformed line / bad timestamp / … with line number
    }

    // 2) A structurally valid dump must also import typed (no panic in
    //    base58 check, checksum compare, WIF decode, address verify, HD
    //    cross-check or pseudo-account ingest).
    if parse_dumpwallet(data).is_ok() {
        let _ = import_dump(data, &Params::MAINNET);
    }
});
