//! Unknown-command pass-through (spec 10 §3.10): decode(raw) -> encode()
//! must equal raw byte-identically for commands raptor-lite does not
//! implement.

use rl_p2p::{Command, Frame, Payload};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::network::Params;

#[test]
fn unknown_command_payload_pass_through() {
    let raw = vec![0xFF, 0x00, 0x80, 0xDE, 0xAD, 0xBE, 0xEF, 0x42];
    let cmd = Command::new("somenewcmd").unwrap();
    let p = Payload::decode(&cmd, &raw).unwrap();
    match &p {
        Payload::Unknown { raw: kept } => assert_eq!(kept, &raw),
        other => panic!("expected Unknown, got {other:?}"),
    }
    let out = p.to_vec().unwrap();
    assert_eq!(out, raw);
}

#[test]
fn llmq_dkg_command_passes_through() {
    // Real Raptoreum LLMQ/DKG command raptor-lite does not implement.
    let raw = (0..200).map(|i| (i * 7) as u8).collect::<Vec<_>>();
    let cmd = Command::new("dsq").unwrap();
    let p = Payload::decode(&cmd, &raw).unwrap();
    assert!(matches!(p, Payload::Unknown { .. }));
    assert_eq!(p.to_vec().unwrap(), raw);
}

#[test]
fn empty_command_field_is_unknown() {
    let cmd = Command::from_raw([0u8; 12]);
    let p = Payload::decode(&cmd, &[1, 2, 3]).unwrap();
    assert!(matches!(p, Payload::Unknown { .. }));
}

#[test]
fn frame_level_unknown_round_trip() {
    let raw = b"the quick brown fox jumps over the lazy dog".to_vec();
    let f = Frame::new(
        Params::MAINNET.magic,
        Command::new("brandnewcmd").unwrap(),
        raw.clone(),
    )
    .unwrap();
    let enc = f.encode();
    let dec = Frame::decode(&enc).unwrap();
    let p = dec.decode_payload().unwrap();
    assert!(matches!(p, Payload::Unknown { .. }));
    assert_eq!(p.to_vec().unwrap(), raw);
    assert_eq!(dec.encode(), enc);
}

#[test]
fn known_command_still_decodes() {
    // Sanity: implemented commands go through their real codecs, not Unknown.
    let nonce: u64 = 42;
    let cmd = Command::new("ping").unwrap();
    let p = Payload::decode(&cmd, &nonce.to_le_bytes()).unwrap();
    assert!(matches!(p, Payload::Ping(42)));
}

#[test]
fn reencode_via_encoder_matches_raw() {
    let raw = vec![0u8, 1u8, 2u8, 255u8];
    let cmd = Command::new("xyzzy").unwrap();
    let p = Payload::decode(&cmd, &raw).unwrap();
    let mut e = Encoder::new();
    p.encode(&mut e).unwrap();
    assert_eq!(e.finish(), raw);
}
