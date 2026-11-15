//! `version` payload codec tests (spec 10 §3.10; Core `CNetMsgVersion`).
//!
//! Wire layout per Raptoreum Core (`net_processing.cpp`): `PushNodeVersion`
//! (send, always emits all 11 fields) and the `msg_version` receive path
//! (mandatory `version|services|time|addrMe`, then an optional chain —
//! `addrFrom+nonce` as one unit, subVersion, startingHeight, relay,
//! mnauthChallenge, smartnode flag — each read only if bytes remain).
//! Every form Core accepts must round-trip byte-identically.
//!
//! CAddress is **30 bytes** on the wire (Core `protocol.h` `CAddress`
//! serialization: `nTime u32 | nServices u64 | CService(16 B IP + 2 B BE
//! port)` — 4+8+18). The P1-A3-R repro comment padded 28 B per address
//! (4+8+16 = 28; the +2 for the port was dropped). The 174,199 B mainnet
//! mnlistdiff round-trip already pins the 18-byte CService, and the card
//! says to keep `session::Address`, so the repro is carried over with two
//! one-token fixes, both in the synthetic frame (not the codec under test):
//! (a) `[0u8; 28]` → `[0u8; 30]` per address, (b) varstr prefix 4 → 3 for
//! the 3-byte "RTM" (a 4-byte prefix shifts every later field, putting the
//! 0xAB challenge byte in the relay slot where a bool codec must
//! normalize it to 0/1 — the frame could then never round-trip). With
//! these fixes the pre-fix failure is exactly the reviewer's stated one:
//! "33 trailing byte(s) after version payload" (32-byte challenge + 1-byte
//! flag). Every other line is verbatim from review comment 106
//! (whitespace normalized by the gate's cargo fmt).

use rl_p2p::{Command, Payload, Version};
use rl_primitives::encoding::{Encodable, Encoder};

/// Build a full 11-field Core frame; `mn_auth` is the 32-byte challenge.
fn core_11_fields(sub_version: &str, mn_auth: [u8; 32], smartnode: u8) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&70220i32.to_le_bytes()); // version
    p.extend_from_slice(&0u64.to_le_bytes()); // services
    p.extend_from_slice(&1i64.to_le_bytes()); // time
    p.extend(&[0u8; 30]); // addrYou: CAddress = 4+8+16+2 = 30
    p.extend(&[0u8; 30]); // addrMe
    p.extend_from_slice(&123u64.to_le_bytes()); // nonce
    p.push(sub_version.len() as u8);
    p.extend_from_slice(sub_version.as_bytes()); // subVersion varstr
    p.extend_from_slice(&100i32.to_le_bytes()); // starting height
    p.push(1); // relay
    p.extend_from_slice(&mn_auth); // mnauthChallenge (uint256)
    p.push(smartnode); // m_smartnode_connection (bool)
    p
}

fn decode_round_trip(p: &[u8]) -> (Version, Vec<u8>) {
    let cmd = match Command::new("version") {
        Ok(c) => c,
        Err(e) => panic!("version command: {e:?}"),
    };
    let v = match Payload::decode(&cmd, p) {
        Ok(Payload::Version(v)) => v,
        Ok(other) => panic!("version payload decoded to {other:?}"),
        Err(e) => panic!("version frame must decode: {e}"),
    };
    let mut enc = Encoder::new();
    if let Err(e) = v.encode(&mut enc) {
        panic!("version encode: {e}");
    }
    (v, enc.finish())
}

#[test]
fn version_core_11_fields() {
    let mut p = Vec::new();
    p.extend_from_slice(&70220i32.to_le_bytes()); // version
    p.extend_from_slice(&0u64.to_le_bytes()); // services
    p.extend_from_slice(&1i64.to_le_bytes()); // time
    p.extend(&[0u8; 30]); // addrYou: CAddress = 4+8+16+2
    p.extend(&[0u8; 30]); // addrMe
    p.extend_from_slice(&123u64.to_le_bytes()); // nonce
    p.push(3);
    p.extend_from_slice(b"RTM"); // subVersion varstr
    p.extend_from_slice(&100i32.to_le_bytes()); // starting height
    p.push(1); // relay
    p.extend(&[0xABu8; 32]); // mnauthChallenge (uint256)
    p.push(0); // m_smartnode_connection (bool)
    let cmd = Command::new("version").unwrap();
    let p2 = Payload::decode(&cmd, &p).expect("Core 11-field version must decode");
    assert_eq!(p2.to_vec().unwrap(), p); // byte-identical round-trip
}

#[test]
fn version_core_11_fields_smartnode_set() {
    // Same 11-field frame with the smartnode flag = 1; also check the
    // decoded field values, not just byte identity.
    let p = core_11_fields("RTM", [0xAB; 32], 1);
    let (v, p2) = decode_round_trip(&p);
    assert_eq!(p2, p);
    assert_eq!(v.version, 70220);
    assert_eq!(v.services, 0);
    assert_eq!(v.timestamp, 1);
    assert_eq!(v.nonce, Some(123));
    assert_eq!(v.sub_version.as_deref(), Some("RTM"));
    assert_eq!(v.starting_height, Some(100));
    assert_eq!(v.relay, Some(true));
    let mn_auth = v.mn_auth_challenge.expect("mnauthChallenge present");
    assert_eq!(*mn_auth.as_bytes(), [0xAB; 32]);
    assert_eq!(v.smartnode_connection, Some(true));
}

#[test]
fn version_200_byte_subversion_literal_c8() {
    // A 200-byte subVersion decodes from the literal length byte `C8`
    // (200 <= 252 stays in Core's 1-byte compact-size form) and re-encodes
    // byte-identically — our old varint wrote `FD C8 00` for this and
    // refused to read `C8` back (P3-A4-4D).
    let p = core_11_fields(&"x".repeat(200), [0u8; 32], 0);
    // Prefix sits at 4+8+8+30+30+8 = 88.
    assert_eq!(p[88], 0xC8);
    let (v, p2) = decode_round_trip(&p);
    assert_eq!(p2, p);
    assert_eq!(v.sub_version.as_deref().unwrap().len(), 200);
}

#[test]
fn version_truncated_10_fields() {
    // Core's receive chain stops at any absent field: mnauthChallenge
    // present, smartnode bool absent — decodes, round-trips.
    let full = core_11_fields("RTM", [0xAB; 32], 0);
    let p = &full[..full.len() - 1];
    let (v, p2) = decode_round_trip(p);
    assert_eq!(p2, p);
    assert!(v.mn_auth_challenge.is_some());
    assert_eq!(v.smartnode_connection, None);
}

#[test]
fn version_legacy_9_fields() {
    // Pre-Raptoreum 9-field (Bitcoin-style) form: everything after relay is
    // absent. Must still decode and round-trip unchanged.
    let mut p = Vec::new();
    p.extend_from_slice(&70220i32.to_le_bytes()); // version
    p.extend_from_slice(&0u64.to_le_bytes()); // services
    p.extend_from_slice(&1i64.to_le_bytes()); // time
    p.extend(&[0u8; 30]); // addrMe
    p.extend(&[0u8; 30]); // addrFrom
    p.extend_from_slice(&123u64.to_le_bytes()); // nonce
    p.push(3);
    p.extend_from_slice(b"RTM"); // subVersion varstr
    p.extend_from_slice(&100i32.to_le_bytes()); // starting height
    p.push(1); // relay
    let (v, p2) = decode_round_trip(&p);
    assert_eq!(p2, p);
    assert_eq!(v.addr_from, Some(Default::default()));
    assert_eq!(v.nonce, Some(123));
    assert_eq!(v.sub_version.as_deref(), Some("RTM"));
    assert_eq!(v.starting_height, Some(100));
    assert_eq!(v.relay, Some(true));
    assert_eq!(v.mn_auth_challenge, None);
    assert_eq!(v.smartnode_connection, None);
}
