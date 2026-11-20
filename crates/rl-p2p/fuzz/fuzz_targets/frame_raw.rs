//! Fuzz target: `frame_raw` — `Frame::decode` / `take_frame` on RAW
//! bytes with wrong lengths and checksums (finding 017 item 3). The
//! `p2p_frame` target feeds a frame the encoder made itself; this one
//! feeds the stream form — what a peer actually sends.
//!
//! Invariants: both entry points are total — a typed error, `None`
//! (incomplete stream) or a frame, never a panic; and a decoded frame
//! re-encodes to a form that decodes back to the same frame.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_p2p::framing::Frame;
use rl_p2p::peer::transport::take_frame;

fuzz_target!(|data: &[u8]| {
    // The one-shot decoder: typed error or a frame.
    if let Ok(f) = Frame::decode(data) {
        // A decoded frame re-encodes and decodes back to itself.
        let wire = f.encode();
        let again = Frame::decode(&wire).expect("the re-encoded frame must decode");
        assert_eq!(again, f, "frame round-trip");
    }
    // The streaming form: incomplete input is `None`, never a panic; a
    // complete frame leaves only the trailing bytes behind, which the
    // next call consumes or holds. A hostile header (declared length
    // beyond the payload cap) is a TYPED rejection — the invariant is
    // no panic, so `Err` is a valid outcome here too.
    let mut buf = data.to_vec();
    match take_frame(&mut buf) {
        Ok(Some(_payload)) => {
            // The tail: consumed, held (incomplete), or rejected.
            let _ = take_frame(&mut buf);
        }
        Ok(None) => {} // incomplete: held for more bytes
        Err(_) => {} // typed rejection of a hostile header
    }
});
