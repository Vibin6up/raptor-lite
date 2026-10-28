//! Framing unit tests: magic per network, checksum mismatch, truncation,
//! command-field handling, byte-identical round-trips.

use rl_p2p::{Command, Frame, FrameError};
use rl_primitives::network::{Chain, Params};

fn ping_frame(magic: [u8; 4]) -> Frame {
    let nonce: u64 = 0x1122_3344_5566_7788;
    let cmd = match Command::new("ping") {
        Ok(c) => c,
        Err(e) => panic!("ping command: {e:?}"),
    };
    match Frame::new(magic, cmd, nonce.to_le_bytes().to_vec()) {
        Ok(f) => f,
        Err(e) => panic!("ping frame: {e:?}"),
    }
}

#[test]
fn mainnet_magic_round_trip() {
    let f = ping_frame(Params::MAINNET.magic);
    assert_eq!(f.encode().len(), 24 + 8); // header 24 + payload 8
    let dec = Frame::decode(&f.encode()).unwrap();
    assert_eq!(dec.magic, Params::MAINNET.magic);
    assert_eq!(dec.command.as_str(), "ping");
    assert_eq!(dec.payload, f.payload);
    assert_eq!(dec.encode(), f.encode());
}

#[test]
fn regtest_magic_round_trip() {
    let f = ping_frame(Params::REGTEST.magic);
    let dec = Frame::decode(&f.encode()).unwrap();
    assert_eq!(dec.magic, Params::REGTEST.magic);
    assert_eq!(dec.encode(), f.encode());
}

#[test]
fn magics_differ_per_network() {
    assert_ne!(Params::MAINNET.magic, Params::REGTEST.magic);
    for c in Chain::ALL {
        let p = Params::for_chain(c);
        // Magic must not be all-zero (a real network marker).
        assert_ne!(p.magic, [0, 0, 0, 0]);
    }
}

#[test]
fn checksum_mismatch_rejected() {
    let f = ping_frame(Params::MAINNET.magic);
    let mut enc = f.encode();
    enc[20] ^= 0xFF; // flip a checksum byte
    assert_eq!(Frame::decode(&enc), Err(FrameError::ChecksumMismatch));
}

#[test]
fn truncated_header_rejected() {
    let f = ping_frame(Params::MAINNET.magic);
    let enc = f.encode();
    for cut in [0usize, 4, 12, 16, 20, 23] {
        assert_eq!(
            Frame::decode(&enc[..cut]),
            Err(FrameError::Truncated {
                have: cut,
                needed: 24
            }),
            "cut at {cut}"
        );
    }
}

#[test]
fn truncated_payload_rejected() {
    let f = ping_frame(Params::MAINNET.magic);
    let enc = f.encode();
    for cut in [24usize, 25, 28, 31] {
        assert_eq!(
            Frame::decode(&enc[..cut]),
            Err(FrameError::Truncated {
                have: cut,
                needed: 32
            }),
            "cut at {cut}"
        );
    }
}

#[test]
fn trailing_bytes_rejected() {
    let f = ping_frame(Params::MAINNET.magic);
    let mut enc = f.encode();
    enc.push(0x00);
    assert_eq!(Frame::decode(&enc), Err(FrameError::TrailingBytes { n: 1 }));
}

#[test]
fn empty_payload_frame_round_trips() {
    let f = Frame::new(
        Params::REGTEST.magic,
        Command::new("verack").unwrap(),
        Vec::new(),
    )
    .unwrap();
    let enc = f.encode();
    assert_eq!(enc.len(), 24);
    let dec = Frame::decode(&enc).unwrap();
    assert_eq!(dec.command.as_str(), "verack");
    assert!(dec.payload.is_empty());
}

#[test]
fn unknown_command_round_trips_losslessly() {
    let name: [u8; 12] = *b"somenewcmd\0\0";
    let raw_payload = vec![0xFF, 0x00, 0x80, 0xDE, 0xAD, 0xBE, 0xEF, 0x42];
    let f = Frame::new(
        Params::MAINNET.magic,
        Command::from_raw(name),
        raw_payload.clone(),
    )
    .unwrap();
    let dec = Frame::decode(&f.encode()).unwrap();
    assert_eq!(dec.command.as_str(), "somenewcmd");
    assert_eq!(dec.payload, raw_payload);
    assert_eq!(dec.encode(), f.encode());
}

#[test]
fn command_longer_than_12_rejected() {
    assert_eq!(
        Command::new("averylongcommand"),
        Err(FrameError::CommandTooLong { n: 16, max: 12 })
    );
    // 12 chars exactly — the maximum that fits the fixed command field.
    assert!(Command::new("getblockhash").is_ok());
}

#[test]
fn non_utf8_command_is_empty_string() {
    let raw = [0xFFu8, 0xFE, 0xFD, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(Command::from_raw(raw).as_str(), "");
}
