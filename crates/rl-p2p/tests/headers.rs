//! `headers` payload wire-form tests (P2-A5-1).
//!
//! Core replies to `getheaders` with `vector<CBlock>` (`net_processing.cpp`:
//! "we must use CBlocks, as CBlockHeaders won't include the 0x00 nTx count at
//! the end"), so each entry is the 80-byte block header plus a compact-size
//! `nTx` that is always zero — 81 bytes per entry on the wire. Spec 10 gives
//! no wire form for `headers`; this pins Core's (see ERRATA).

use rl_p2p::{Command, Payload};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};

fn header(nonce: u32) -> BlockHeader {
    BlockHeader {
        version: 0x04,
        prev_block: BlockHash::ZERO,
        merkle_root: BlockHash::ZERO,
        time: 1_700_000_000 + nonce,
        bits: 0x1d00_ffff,
        nonce,
    }
}

/// A 2-entry reply round-trips byte-identically, and each entry is exactly
/// 81 bytes (80-byte header + 1-byte zero `nTx`).
#[test]
fn headers_roundtrip_is_byte_exact_with_ntx_trailer() {
    let hs = vec![header(1), header(2)];
    let bytes = Payload::Headers(hs.clone()).to_vec().unwrap();
    assert_eq!(bytes.len(), 1 + 2 * 81, "count byte + two 81-byte entries");
    assert_eq!(bytes[0], 2, "compact-size count");
    assert_eq!(bytes[81], 0, "entry 0 nTx trailer");
    assert_eq!(bytes[162], 0, "entry 1 nTx trailer");

    let cmd = Command::new("headers").unwrap();
    let p = Payload::decode(&cmd, &bytes).expect("CBlock-form headers must decode");
    assert_eq!(
        p.to_vec().unwrap(),
        bytes,
        "round-trip must be byte-identical"
    );
    match p {
        Payload::Headers(decoded) => assert_eq!(decoded, hs),
        other => panic!("expected Headers, got {other:?}"),
    }
}

/// A non-zero `nTx` in any entry is a protocol error (Core only ever sends
/// header-only blocks here) and names the offending entry.
#[test]
fn headers_rejects_nonzero_ntx_and_names_the_entry() {
    let mut bytes = Payload::Headers(vec![header(1), header(2)])
        .to_vec()
        .unwrap();
    bytes[81] = 1; // entry 0 trailer -> nTx = 1
    let cmd = Command::new("headers").unwrap();
    let err = Payload::decode(&cmd, &bytes).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("entry 0") && msg.contains("nTx = 1"),
        "error must name the entry and the bad value, got: {msg}"
    );
}

/// Bare 80-byte entries (no `nTx` trailer — the pre-fix assumption) must not
/// decode: the first entry's trailer is read out of the second header and is
/// never zero, and the trailing-bytes check guards the rest.
#[test]
fn headers_rejects_bare_80byte_entries() {
    let h1 = header(1);
    let h2 = header(2);
    let mut bytes = vec![2u8]; // count = 2
    let mut e = Encoder::new();
    h1.encode(&mut e).unwrap();
    h2.encode(&mut e).unwrap();
    bytes.extend_from_slice(&e.finish());
    assert_eq!(bytes.len(), 1 + 2 * 80);

    let cmd = Command::new("headers").unwrap();
    let err = Payload::decode(&cmd, &bytes).unwrap_err();
    assert!(
        !err.to_string().is_empty(),
        "bare 80-byte entries must fail"
    );
}
