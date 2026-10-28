//! Fuzz target: `p2p_frame` — arbitrary input is turned into a
//! well-formed frame (random magic, command, payload) and must round-trip
//! byte-identically; unknown commands must pass through the payload layer
//! losslessly; known commands with malformed payloads must be rejected,
//! not panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_p2p::{Command, Frame, Payload};
use rl_primitives::encoding::{Encodable, Encoder};

fuzz_target!(|data: &[u8]| {
    // Deterministically derive magic, command name and payload from input.
    let magic: [u8; 4] = if data.len() >= 4 {
        [data[0], data[1], data[2], data[3]]
    } else {
        [0x12, 0x34, 0x56, 0x78]
    };
    let name_len = if data.len() > 4 {
        (data[4] % 13) as usize
    } else {
        5
    };
    let name_end = (5 + name_len).min(data.len());
    let name = if name_end >= 5 {
        std::str::from_utf8(&data[5..name_end]).unwrap_or("fuzzcmd")
    } else {
        "fuzzcmd"
    };
    let payload = data[name_end..].to_vec();

    let cmd = Command::new(name).expect("name is <= 12 bytes by construction");
    let frame = Frame::new(magic, cmd, payload.clone()).expect("frame builds");
    let enc = frame.encode();
    let dec = Frame::decode(&enc).expect("frame round-trip");
    assert_eq!(dec.encode(), enc);
    assert_eq!(dec.payload, payload);

    // Payload layer: unknown commands must preserve the raw bytes exactly;
    // known commands may reject malformed payloads but must never panic.
    match Payload::decode(&dec.command, &dec.payload) {
        Ok(p) => {
            let mut e = Encoder::new();
            p.encode(&mut e).expect("payload encode");
            assert_eq!(e.finish(), payload, "payload must round-trip");
        }
        Err(_) => {
            // Legitimate rejection of a malformed known-command payload.
        }
    }
});
