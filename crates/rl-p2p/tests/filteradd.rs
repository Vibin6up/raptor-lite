//! Byte-exact wire-form pins for `filteradd`, `reject` and `spork`
//! (P3-A4-4D).
//!
//! Two Core facts these pin:
//!
//! 1. `filteradd` carries ONE element — Core reads a single
//!    `vector<unsigned char>` (`vRecv >> vData`) with no count
//!    (net_processing.cpp, `NetMsgType::FILTERADD`). A count-prefixed
//!    list made Core insert only the first length byte and drop the rest.
//!    Elements over `MAX_SCRIPT_ELEMENT_SIZE` (520) get the sender banned
//!    (Misbehaving 100); `TcpScanPeer::add_elements` refuses to send one.
//! 2. Compact-size's 1-byte form extends to `0xFC` (252): `0x80..=0xFC`
//!    are bare lengths, `0xFD/0xFE/0xFF` are discriminators. A
//!    round trip would NOT catch a `0x80`-boundary varint bug (both
//!    sides share it) — the literal bytes are pinned instead.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rl_p2p::{FilterAdd, Reject, Spork};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};

/// Encode `f` into its wire bytes.
fn enc(f: &impl Encodable) -> Vec<u8> {
    let mut e = Encoder::new();
    f.encode(&mut e).unwrap();
    e.finish()
}

/// A 36-byte outpoint element (32-byte txid + 4-byte vout index) encodes
/// to the literal `24 <36 bytes>` — one compact-size length byte, no
/// count.
#[test]
fn filteradd_single_element_is_bare_cs_bytes() {
    let data: Vec<u8> = (0..36u32).map(|i| (i * 7 % 251) as u8).collect();
    let add = FilterAdd { data: data.clone() };
    let b = enc(&add);
    assert_eq!(b[0], 0x24, "36-byte element: 1-byte length form");
    assert_eq!(&b[1..], &data[..]);
    assert_eq!(b.len(), 37);

    // The literal decodes back to the same element.
    let d = FilterAdd::decode(&mut Decoder::new(&b)).unwrap();
    assert_eq!(d.data, data);
    // Re-encode: byte-identical.
    assert_eq!(enc(&d), b);
}

/// A 20-byte hash160 element (the scanner's watched-output form) is
/// `14 <20 bytes>`.
#[test]
fn filteradd_20_byte_element() {
    let data = vec![0xAB; 20];
    let add = FilterAdd { data: data.clone() };
    let b = enc(&add);
    assert_eq!(&b[..3], &[0x14, 0xAB, 0xAB]);
    assert_eq!(b.len(), 21);
    let d = FilterAdd::decode(&mut Decoder::new(&b)).unwrap();
    assert_eq!(d.data, data);
}

/// The compact-size boundary and Core's 520-byte ban line: 252 stays one
/// byte (`FC`), 253 widens (`FD FD 00`), 520 encodes (`FD F4 02`). The
/// codec itself is a pure wire mapping (the frozen `Encoder` never
/// fails), so 521 still encodes as a canonical frame — the ban policy
/// (Core Misbehaves 100 on `MAX_SCRIPT_ELEMENT_SIZE` overruns) is enforced
/// where frames are produced: `TcpScanPeer::add_elements` rejects the
/// element with a typed `PeerError` before anything is sent.
#[test]
fn filteradd_520_boundary() {
    let b = enc(&FilterAdd {
        data: vec![0x11; 252],
    });
    assert_eq!(b[0], 0xFC);
    assert_eq!(b.len(), 253);

    let b = enc(&FilterAdd {
        data: vec![0x22; 253],
    });
    assert_eq!(&b[..3], &[0xFD, 0xFD, 0x00]);
    assert_eq!(b.len(), 256);

    let b = enc(&FilterAdd {
        data: vec![0x33; 520],
    });
    // 520 = 0x0208 → u16 LE `08 02`.
    assert_eq!(&b[..3], &[0xFD, 0x08, 0x02]);
    assert_eq!(b.len(), 523);

    // 521: canonical widened form on the wire; `add_elements` refuses to
    // send it (see its `PeerError`), so a peer never sees this frame.
    let b = enc(&FilterAdd {
        data: vec![0x44; 521],
    });
    assert_eq!(&b[..3], &[0xFD, 0x09, 0x02]);
    assert_eq!(b.len(), 524);
}

/// A `reject` with a 200-byte reason carries the literal length byte
/// `C8` (200 <= 252 → 1-byte compact-size form) — and a hand-built
/// `C8` frame decodes. Layout is Core's 3-field reject (P3-W1): varstr
/// message, u8 code, varstr reason — no hash for non-tx/block commands.
#[test]
fn reject_long_reason_literal_c8() {
    let reason = "r".repeat(200);
    let r = Reject {
        message: "getdata".to_string(),
        code: 0x12,
        reason,
        hash: None,
    };
    let b = enc(&r);
    // Layout: cs(7) "getdata" | u8 code | C8 <200>.
    assert_eq!(&b[..8], &[7, b'g', b'e', b't', b'd', b'a', b't', b'a']);
    assert_eq!(b[8], 0x12, "rejection code byte");
    assert_eq!(b[9], 0xC8, "200-byte reason: 1-byte length form");
    assert_eq!(b.len(), 8 + 1 + 1 + 200);

    // A literal C8-prefixed frame decodes (our old 0x80-boundary varint
    // reader rejected 0xC8 as an invalid prefix).
    let mut p = Vec::new();
    p.extend_from_slice(b"\x07getdata");
    p.push(0x12);
    p.push(0xC8);
    p.extend(std::iter::repeat_n(b'e', 200)); // valid UTF-8 reason body
    let d = Reject::decode(&mut Decoder::new(&p)).unwrap();
    assert_eq!(d.reason.len(), 200);
    assert_eq!(d.message, "getdata");
    assert_eq!(d.code, 0x12);
    assert!(d.hash.is_none(), "no hash outside tx/block");
}

/// `spork` signatures use the same canonical compact size: a 96-byte BLS
/// signature is the 1-byte form `60`, a 200-byte one is `C8` — never the
/// non-canonical `FD xx 00` our old varint emitted for 128..=252.
#[test]
fn spork_signature_literal_forms() {
    let sig96 = vec![0xAB; 96];
    let s = Spork {
        spork_id: 100,
        value: 1,
        time_signed: 2,
        signature: sig96.clone(),
    };
    let b = enc(&s);
    // 4 (id) + 8 (value) + 8 (time) + 1 (length) + 96.
    assert_eq!(b[20], 0x60, "96-byte signature: 1-byte length form");
    assert_eq!(b.len(), 117);
    let d = Spork::decode(&mut Decoder::new(&b)).unwrap();
    assert_eq!(d.signature, sig96);

    // 200-byte signature: literal C8, both directions.
    let sig200 = vec![0xCD; 200];
    let s = Spork {
        spork_id: 101,
        value: -1,
        time_signed: 3,
        signature: sig200.clone(),
    };
    let b = enc(&s);
    assert_eq!(b[20], 0xC8, "200-byte signature: 1-byte length form");
    assert_eq!(b.len(), 221);
    let d = Spork::decode(&mut Decoder::new(&b)).unwrap();
    assert_eq!(d.signature, sig200);
}
