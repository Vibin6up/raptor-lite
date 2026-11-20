//! Fuzz target: `electrum_reply` — the Electrum JSON reply decoders on
//! ARBITRARY bytes (finding 017 item 3): a reply is whatever an untrusted
//! server sends.
//!
//! Invariant: every decoder is total — a typed `String` error or a
//! decoded value, never a panic — across the whole JSON surface (null,
//! wrong shapes, deep nesting, huge arrays).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let v: serde_json::Value = match serde_json::from_slice(data) {
        Ok(v) => v,
        Err(_) => return, // not even JSON: the transport layer rejects it
    };
    let _ = rl_electrum::parse_version_result(&v);
    let _ = rl_electrum::decode_status(&v);
    let _ = rl_electrum::decode_hex_string(&v);
    let _ = rl_electrum::decode_history_result(&v);
    let _ = rl_electrum::decode_listunspent(&v);
    let _ = rl_electrum::decode_merkle_result(&v);
    let _ = rl_electrum::decode_header_proof(&v, 0);
});
